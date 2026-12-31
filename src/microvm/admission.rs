//! Refusals that stop a `runner: microvm` run before anything starts (DESIGN §6).
//!
//! Each refusal names one feature the `MicroVM` runner cannot execute and says
//! why. The check is pure over the shape of a run, so the matrix is testable
//! without AWS, a workflow file or a session.

use crate::session::WorkspaceMode;
use crate::workflow::CompiledWorkflow;

/// The step backend a workflow selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Jcode,
    Devin,
    Command,
}

/// The facts about one run that decide whether the `MicroVM` runner can take it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// Each flag is an independent fact that one refusal reads; an enum would hide
// which combinations the matrix covers.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent refusal fact; grouping them would hide the matrix"
)]
pub struct RunShape {
    pub backend: Backend,
    pub workspace: WorkspaceMode,
    pub exec: bool,
    /// The workflow has after-pr steps, or opens a pull request.
    pub after_pr: bool,
    pub feature_evidence: bool,
    pub workflow_env: bool,
    pub mcp_servers: bool,
    pub prompt_steps: bool,
    pub host_file_conditions: bool,
    /// The workflow has an `option` step, which waits for a host user's choice.
    pub interactive_steps: bool,
    /// Quint review is on: it verifies the host's tree and may run a
    /// write-capable fix agent there.
    pub quint_review: bool,
}

/// One refused feature with the reason shown to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub feature: &'static str,
    pub reason: &'static str,
}

/// Every refusal that applies, in the order of DESIGN §6. Empty means the
/// shape can run in a `MicroVM`.
#[must_use]
pub fn refusals(shape: &RunShape) -> Vec<Refusal> {
    let mut refused = Vec::new();
    let mut refuse = |feature, reason| refused.push(Refusal { feature, reason });
    match shape.backend {
        Backend::Jcode => {}
        Backend::Devin => refuse(
            "devin backend",
            "the Devin backend runs its model outside this host's control, so it cannot run in a MicroVM",
        ),
        Backend::Command => refuse(
            "command backend",
            "the command backend runs its command on this host, not in a MicroVM",
        ),
    }
    if shape.workspace == WorkspaceMode::CurrentBranch {
        refuse(
            "current-branch mode",
            "a MicroVM run works on a copy of the base commit, not on the current branch",
        );
    }
    if shape.exec {
        refuse(
            "exec mode",
            "exec resumes a local worktree, which a MicroVM run does not have",
        );
    }
    if shape.after_pr {
        refuse(
            "after-pr steps and pull requests",
            "after-pr steps need the local worktree and CI waits that a MicroVM run cannot keep alive",
        );
    }
    if shape.quint_review {
        refuse(
            "quint review",
            "quint review verifies the host's worktree and may run a write-capable fix agent there, which a MicroVM run does not use",
        );
    }
    if shape.feature_evidence {
        refuse(
            "feature evidence",
            "feature evidence drives the local worktree, which a MicroVM run does not have",
        );
    }
    if shape.workflow_env {
        refuse(
            "workflow env",
            "a workflow's env reaches the host's command environment, which a MicroVM run does not use",
        );
    }
    if shape.mcp_servers {
        refuse(
            "workflow mcp_servers",
            "MCP servers run on the host, and a MicroVM run cannot reach them",
        );
    }
    if shape.prompt_steps {
        refuse(
            "prompt steps",
            "prompt steps run the model on the host, and its tools would need the VM's session; only command steps run in a MicroVM",
        );
    }
    if shape.host_file_conditions {
        refuse(
            "when.exists",
            "when.exists reads the host's files, which a MicroVM run does not have",
        );
    }
    if shape.interactive_steps {
        refuse(
            "option steps",
            "option steps wait for a choice from a user on this host, which a MicroVM run cannot ask for",
        );
    }
    refused
}

/// Derive the shape of a compiled workflow run. `feature_evidence` comes from
/// the run's resolved flags.
#[must_use]
pub fn shape_of(
    compiled: &CompiledWorkflow,
    workspace: WorkspaceMode,
    exec: bool,
    feature_evidence: bool,
    quint_review: bool,
) -> RunShape {
    let backend = if !compiled.command.is_empty() {
        Backend::Command
    } else if compiled.sdk.as_deref() == Some("devin") {
        Backend::Devin
    } else {
        Backend::Jcode
    };
    let mut found = StepScan::default();
    for config in compiled.steps.values() {
        found.scan(config);
    }
    RunShape {
        backend,
        workspace,
        exec,
        // `create_pr` is not a refusal: the host opens the PR from the imported
        // ref after collection (DESIGN §2). Waiting steps are.
        after_pr: !compiled.after_pr.is_empty() || found.pull_request_steps,
        feature_evidence,
        workflow_env: !compiled.env.is_empty(),
        mcp_servers: !compiled.mcp_servers.is_empty(),
        prompt_steps: found.prompt_steps,
        host_file_conditions: found.host_file_conditions,
        interactive_steps: found.interactive_steps,
        quint_review,
    }
}

/// What the step tree of a workflow contains, found by one walk.
#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent fact found by the walk"
)]
struct StepScan {
    prompt_steps: bool,
    host_file_conditions: bool,
    interactive_steps: bool,
    pull_request_steps: bool,
}

impl StepScan {
    fn scan(&mut self, config: &crate::config::StepConfig) {
        if config
            .when
            .as_ref()
            .is_some_and(|when| when.exists.is_some())
        {
            self.host_file_conditions = true;
        }
        let Ok(kind) = crate::step::StepKind::try_from(config.clone()) else {
            return;
        };
        match kind {
            crate::step::StepKind::Prompt(_) => self.prompt_steps = true,
            crate::step::StepKind::Parallel(children) => {
                for child in children.values() {
                    self.scan(child);
                }
            }
            crate::step::StepKind::Option(_) => self.interactive_steps = true,
            crate::step::StepKind::GitHubReview(_) | crate::step::StepKind::SquashMerge => {
                self.pull_request_steps = true;
            }
            crate::step::StepKind::Command(_) => {}
        }
    }
}

/// The error a refused run returns. It lists every refused feature, so one
/// edit can fix them all.
#[must_use]
pub fn refusal_message(refused: &[Refusal]) -> String {
    let lines: Vec<String> = refused
        .iter()
        .map(|refusal| format!("  - {}: {}", refusal.feature, refusal.reason))
        .collect();
    format!(
        "runner: microvm cannot run this workflow:\n{}\nChange the workflow or set `runner: local` in the app configuration.",
        lines.join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jcode_command_only() -> RunShape {
        RunShape {
            backend: Backend::Jcode,
            workspace: WorkspaceMode::Worktree,
            exec: false,
            after_pr: false,
            feature_evidence: false,
            workflow_env: false,
            mcp_servers: false,
            prompt_steps: false,
            host_file_conditions: false,
            interactive_steps: false,
            quint_review: false,
        }
    }

    fn features(shape: &RunShape) -> Vec<&'static str> {
        refusals(shape).into_iter().map(|r| r.feature).collect()
    }

    #[test]
    fn a_command_only_worktree_run_is_accepted() {
        assert_eq!(refusals(&jcode_command_only()), []);
    }

    #[test]
    fn each_refused_feature_is_named_with_its_reason() {
        let cases: Vec<(RunShape, &str)> = vec![
            (
                RunShape {
                    backend: Backend::Devin,
                    ..jcode_command_only()
                },
                "devin backend",
            ),
            (
                RunShape {
                    backend: Backend::Command,
                    ..jcode_command_only()
                },
                "command backend",
            ),
            (
                RunShape {
                    workspace: WorkspaceMode::CurrentBranch,
                    ..jcode_command_only()
                },
                "current-branch mode",
            ),
            (
                RunShape {
                    exec: true,
                    ..jcode_command_only()
                },
                "exec mode",
            ),
            (
                RunShape {
                    after_pr: true,
                    ..jcode_command_only()
                },
                "after-pr steps and pull requests",
            ),
            (
                RunShape {
                    feature_evidence: true,
                    ..jcode_command_only()
                },
                "feature evidence",
            ),
            (
                RunShape {
                    workflow_env: true,
                    ..jcode_command_only()
                },
                "workflow env",
            ),
            (
                RunShape {
                    mcp_servers: true,
                    ..jcode_command_only()
                },
                "workflow mcp_servers",
            ),
            (
                RunShape {
                    prompt_steps: true,
                    ..jcode_command_only()
                },
                "prompt steps",
            ),
            (
                RunShape {
                    host_file_conditions: true,
                    ..jcode_command_only()
                },
                "when.exists",
            ),
            (
                RunShape {
                    interactive_steps: true,
                    ..jcode_command_only()
                },
                "option steps",
            ),
        ];
        for (shape, feature) in cases {
            let refused = refusals(&shape);
            assert_eq!(refused.len(), 1, "{shape:?}");
            assert_eq!(refused[0].feature, feature);
            assert!(!refused[0].reason.is_empty(), "{feature} has no reason");
        }
    }

    #[test]
    fn every_refusal_is_reported_together() {
        let shape = RunShape {
            backend: Backend::Devin,
            exec: true,
            prompt_steps: true,
            ..jcode_command_only()
        };
        assert_eq!(
            features(&shape),
            ["devin backend", "exec mode", "prompt steps"]
        );
        let message = refusal_message(&refusals(&shape));
        assert!(
            message.contains("devin backend") && message.contains("exec mode"),
            "{message}"
        );
        assert!(message.contains("runner: local"), "{message}");
    }

    #[test]
    fn quint_review_is_refused_because_it_writes_to_the_host_tree() {
        let command_only = compiled_from("name: t\nsteps:\n  build:\n    command: cargo build\n");
        let shape = shape_of(&command_only, WorkspaceMode::Worktree, false, false, true);
        assert_eq!(features(&shape), ["quint review"]);
    }

    #[test]
    fn shape_reads_the_compiled_workflow() {
        let command_only = compiled_from("name: t\nsteps:\n  build:\n    command: cargo build\n");
        let shape = shape_of(&command_only, WorkspaceMode::Worktree, false, false, false);
        assert_eq!(shape.backend, Backend::Jcode);
        assert!(refusals(&shape).is_empty(), "{shape:?}");

        let prompt = compiled_from("name: t\nsteps:\n  plan:\n    prompt: hello\n");
        let shape = shape_of(&prompt, WorkspaceMode::Worktree, false, false, false);
        assert!(shape.prompt_steps);
        assert_eq!(features(&shape), ["prompt steps"]);

        let guarded = compiled_from(
            "name: t\nsteps:\n  build:\n    command: cargo build\n    when:\n      exists: Cargo.toml\n",
        );
        let shape = shape_of(&guarded, WorkspaceMode::Worktree, false, false, false);
        assert_eq!(features(&shape), ["when.exists"]);

        let with_env = compiled_from(
            "name: t\nenv:\n  TOKEN: x\nsteps:\n  build:\n    command: cargo build\n",
        );
        let shape = shape_of(&with_env, WorkspaceMode::Worktree, false, false, false);
        assert_eq!(features(&shape), ["workflow env"]);
    }

    fn compiled_from(yaml: &str) -> CompiledWorkflow {
        let config: crate::config::WorkflowConfig =
            serde_yaml::from_str(yaml).unwrap_or_else(|error| panic!("{error}"));
        crate::workflow::compile(config).unwrap_or_else(|error| panic!("{error}"))
    }
}
