//! Publishes the result a `MicroVM` run imported.
//!
//! The guest wrote every byte of that result, so nothing here checks it out,
//! runs it, or lets Git run anything for it: no hook, filter, diff driver or
//! signing program. The session's worktree stays at the base commit and is only
//! the directory that Git and the forge CLI start in. The text of the pull
//! request comes from a model without any tool, because its prompt holds the
//! guest's changes.

use super::{
    CommitOutcome, PUBLICATION_ENV, PrAttemptOutcome, commit_message_with_coauthor, create_pr,
    generate_pr_metadata_via_executor,
};
use crate::cancellation::CancellationToken;
use crate::error::{CruiseError, Result};
use crate::microvm::host_release::HostRelease;
use crate::microvm::messages::strip_controls;
use crate::microvm::pack;
use crate::session::SessionState;
use crate::step_workspace::ToolPlacement;
use crate::trusted_git::{
    DISABLED_HOOKS_CONFIG, GUEST_LIMITS, git_output, limited_output, parse_oid, rev_parse_tree,
    valid_oid,
};
use crate::variable::VariableStore;
use crate::workflow::CompiledWorkflow;
use crate::worktree::WorktreeContext;
use std::fmt::Write as _;
use std::path::Path;

const PROMPT_TEMPLATE: &str = include_str!("../../prompts/create-pr-imported.md");
/// The most of the plan and of the changes that the model gets to read.
const MAX_PLAN_BYTES: usize = 64 * 1024;
const MAX_CHANGES_BYTES: usize = 256 * 1024;
/// A larger patch is not read at all; the model then gets the list of files.
const MAX_PATCH_BYTES: usize = 64 * 1024 * 1024;
const MAX_TITLE_CHARS: usize = 200;
const MAX_FALLBACK_TITLE_CHARS: usize = 80;

/// What a publication needs besides the result itself.
pub(super) struct Publication<'a> {
    pub(super) ctx: &'a WorktreeContext,
    pub(super) compiled: &'a CompiledWorkflow,
    pub(super) vars: &'a VariableStore,
    pub(super) session: &'a SessionState,
    pub(super) rate_limit_retries: usize,
    pub(super) cancel_token: Option<&'a CancellationToken>,
    pub(super) on_step_log: Option<&'a crate::step::command::StepLogCallback<'a>>,
}

/// The imported commit, which has the run's base as its only parent.
pub(super) struct ImportedResult {
    reference: String,
    base: String,
    commit: String,
    tree: String,
    paths: Vec<String>,
}

impl ImportedResult {
    /// Read what the session's last run imported.
    pub(super) fn load(repo: &Path, session: &SessionState, reference: &str) -> Result<Self> {
        if !reference.starts_with(&format!("refs/microvm/{}/", session.id)) {
            return Err(CruiseError::Other(format!(
                "{reference} is not a microVM result of session {}",
                session.id
            )));
        }
        let (commit, base) = commit_and_parent(repo, reference)?;
        Ok(Self {
            reference: reference.to_owned(),
            tree: rev_parse_tree(repo, &commit)?,
            paths: pack::changed_paths(repo, &base, &commit)?,
            base,
            commit,
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// The import refused these already. This keeps the rule next to the push.
    pub(super) fn ensure_no_workflow_changes(&self) -> Result<()> {
        let paths = pack::workflow_paths(&self.paths);
        if paths.is_empty() {
            Ok(())
        } else {
            Err(workflow_changes_error(&paths))
        }
    }

    pub(super) async fn create_pr_attempt(
        &self,
        publication: &Publication<'_>,
    ) -> Result<PrAttemptOutcome> {
        let Publication {
            ctx,
            compiled,
            session,
            cancel_token,
            ..
        } = *publication;
        let (title, body) = self.describe(publication).await?;
        let interrupted = || cancel_token.is_some_and(CancellationToken::is_cancelled);
        if interrupted() {
            return Err(CruiseError::Interrupted);
        }
        let title = single_line(&title, MAX_TITLE_CHARS);
        let texts = crate::pr_template::render_pr_texts(
            compiled,
            session,
            &ctx.branch,
            &title,
            &strip_controls(&body),
        )?;
        // Without a title the forge CLI would describe the local branch, which
        // has none of the changes.
        let pr_title = if texts.title.is_empty() {
            fallback_title(session)
        } else {
            texts.title
        };
        let body = crate::issue_input::with_closing_reference(&texts.body, session.issue_number);
        let message =
            crate::pr_template::render_commit_message(compiled, session, &ctx.branch, &title)?
                .unwrap_or_else(|| pr_title.clone());
        let commit = self.publication_commit(&ctx.path, &commit_message_with_coauthor(&message))?;
        if interrupted() {
            return Err(CruiseError::Interrupted);
        }
        push_commit(&ctx.path, &commit, &ctx.branch, cancel_token).await?;
        let commit_outcome = CommitOutcome::Created;
        match create_pr(
            crate::forge::session_forge(session),
            &ctx.path,
            &ctx.branch,
            &pr_title,
            &body,
            session.worktree_base_branch.as_deref(),
            cancel_token,
        )
        .await
        {
            Ok(url) => Ok(PrAttemptOutcome::Created {
                url,
                commit_outcome,
            }),
            Err(CruiseError::Interrupted) => Err(CruiseError::Interrupted),
            Err(error) => Ok(PrAttemptOutcome::CreateFailed {
                error: error.to_string(),
                commit_outcome,
            }),
        }
    }

    /// The commit to push: the imported tree on the run's base, with the user's
    /// own identity and a real message. Kept under a reference, so that a retry
    /// after a failed request pushes the same commit again.
    fn publication_commit(&self, repo: &Path, message: &str) -> Result<String> {
        let reference = format!("{}.pr", self.reference);
        if let Ok((commit, base)) = commit_and_parent(repo, &reference)
            && base == self.base
            && rev_parse_tree(repo, &commit)? == self.tree
        {
            return Ok(commit);
        }
        let output = super::host_git_command()
            .current_dir(repo)
            .args([
                "commit-tree",
                "--no-gpg-sign",
                "-p",
                &self.base,
                "-m",
                message,
                &self.tree,
            ])
            .stdin(std::process::Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(CruiseError::Other(format!(
                "git commit-tree failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let commit = parse_oid("git commit-tree", &output.stdout)?;
        git_output(repo, &["update-ref", &reference, &commit])?;
        Ok(commit)
    }

    /// Title and body from the workflow's model, or empty texts when none can
    /// write them without tools.
    async fn describe(&self, publication: &Publication<'_>) -> Result<(String, String)> {
        let Publication {
            ctx,
            compiled,
            vars,
            session,
            rate_limit_retries,
            cancel_token,
            on_step_log,
        } = *publication;
        let without_description = |reason: &str| {
            if let Some(log) = on_step_log {
                log(
                    "warn",
                    &format!("the pull request gets the session's title: {reason}"),
                );
            }
            (String::new(), String::new())
        };
        let release = match release_for(compiled) {
            Ok(release) => release,
            Err(reason) => return Ok(without_description(&reason)),
        };
        let prompt = self.prompt(&ctx.path, &compiled.pr_language, vars)?;
        let executor = crate::executor::Executor::new(compiled.sdk.as_deref(), &compiled.command);
        let spinner = crate::spinner::Spinner::start("Generating PR description...");
        let described = generate_pr_metadata_via_executor(
            &executor,
            Some(&session.id),
            &ctx.path,
            &prompt,
            compiled.model.as_ref(),
            rate_limit_retries,
            &std::collections::HashMap::new(),
            &crate::config::McpServers::default(),
            &spinner,
            cancel_token,
            on_step_log,
            crate::backend::jcode::SandboxAccess {
                tools: ToolPlacement::Nowhere(release),
                ..Default::default()
            },
        )
        .await;
        match described {
            Ok(texts) => Ok(texts),
            Err(CruiseError::Interrupted) => Err(CruiseError::Interrupted),
            // jcode ends a turn that asks for a tool. The changes can talk the
            // model into that, and must not be able to block the publication.
            Err(error) => Ok(without_description(&error.to_string())),
        }
    }

    fn prompt(&self, repo: &Path, language: &str, vars: &VariableStore) -> Result<String> {
        let mut plan = vars
            .named_file(crate::session::PLAN_VAR)
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default();
        if crate::branch_diff::truncate_at_line(&mut plan, MAX_PLAN_BYTES) {
            plan.push_str("\n[The rest of the plan is left out]");
        }
        let mut prompt = VariableStore::new(String::new());
        prompt.set_named_value("pr.language", language.to_owned());
        prompt.set_named_value("plan.text", plan);
        prompt.set_named_value("changes", self.quoted_changes(repo)?);
        prompt.resolve(PROMPT_TEMPLATE)
    }

    /// The changes as quoted text, made from the two trees alone.
    fn quoted_changes(&self, repo: &Path) -> Result<String> {
        let diff = |format: &str| {
            limited_output(
                repo,
                &[
                    "diff-tree",
                    "-r",
                    format,
                    "--no-renames",
                    "--no-relative",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    &self.base,
                    &self.commit,
                ],
                b"",
                MAX_PATCH_BYTES,
                GUEST_LIMITS,
            )
        };
        let mut text = String::from_utf8_lossy(&diff("--stat=120")?).into_owned();
        text.push('\n');
        match diff("--patch") {
            Ok(patch) => text.push_str(&String::from_utf8_lossy(&patch)),
            Err(_) => text.push_str("[The patch is too large to show]\n"),
        }
        let mut text = strip_controls(&text).into_owned();
        if crate::branch_diff::truncate_at_line(&mut text, MAX_CHANGES_BYTES) {
            text.push_str("\n[The rest of the changes is left out]");
        }
        Ok(text.lines().fold(
            String::with_capacity(text.len() + text.len() / 16),
            |mut quoted, line| {
                let _ = writeln!(quoted, "> {line}");
                quoted
            },
        ))
    }
}

/// The host release that can describe the changes with the workflow's model, or
/// why there is none.
fn release_for(compiled: &CompiledWorkflow) -> std::result::Result<HostRelease, String> {
    if compiled.model.is_none() {
        return Err("the workflow sets no model".into());
    }
    if !crate::step_workspace::runs_on_jcode_only(&crate::config::StepConfig::default(), compiled) {
        return Err("only a model that runs through jcode can work without tools".into());
    }
    let release = HostRelease::locate().map_err(|error| error.to_string())?;
    release.verify()
}

/// The error for a result that must not be pushed.
pub(crate) fn workflow_changes_error(paths: &[String]) -> CruiseError {
    CruiseError::Other(format!(
        "the microVM run changed CI configuration, which could run with the repository's secrets once pushed, so nothing was published: {}",
        paths.join(", ")
    ))
}

/// The commit a reference names and its only parent.
fn commit_and_parent(repo: &Path, reference: &str) -> Result<(String, String)> {
    let output = git_output(
        repo,
        &[
            "rev-list",
            "--parents",
            "--max-count=1",
            "--end-of-options",
            reference,
        ],
    )?;
    let line = String::from_utf8_lossy(&output.stdout);
    let mut ids = line.split_whitespace();
    match (ids.next(), ids.next(), ids.next()) {
        (Some(commit), Some(parent), None) if valid_oid(commit) && valid_oid(parent) => {
            Ok((commit.to_owned(), parent.to_owned()))
        }
        _ => Err(CruiseError::Other(format!(
            "{reference} is not a commit with exactly one parent"
        ))),
    }
}

/// Push one commit to the session's branch by its id. The local branch is still
/// at the base, so it cannot be named here.
async fn push_commit(
    repo: &Path,
    commit: &str,
    branch: &str,
    cancel_token: Option<&CancellationToken>,
) -> Result<()> {
    let refspec = format!("{commit}:refs/heads/{branch}");
    let output = crate::step::command::run_process_output_cancelled_with_env(
        "git",
        &[
            "-c",
            DISABLED_HOOKS_CONFIG,
            "-c",
            "core.fsmonitor=false",
            "-c",
            "protocol.ext.allow=never",
            "push",
            "--no-verify",
            "--no-signed",
            "--no-follow-tags",
            "--recurse-submodules=no",
            "origin",
            &refspec,
        ],
        Some(repo),
        cancel_token,
        PUBLICATION_ENV,
    )
    .await?;
    if output.status.success() {
        return Ok(());
    }
    Err(CruiseError::Other(format!(
        "git push failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

/// The first line with text, without control characters.
fn single_line(text: &str, max_chars: usize) -> String {
    strip_controls(text)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .chars()
        .take(max_chars)
        .collect()
}

fn fallback_title(session: &SessionState) -> String {
    let title = session
        .title
        .as_deref()
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| session.input_or_title());
    let title = single_line(title, MAX_FALLBACK_TITLE_CHARS);
    if title.is_empty() {
        "Changes of a microVM run".into()
    } else {
        title
    }
}
