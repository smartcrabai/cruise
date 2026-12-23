use std::path::Path;
use std::sync::Arc;

use super::{
    ApplicationEvent, ApplicationRuntime, CancellationToken, CruiseError, OperationClaim,
    OptionChoice, OptionResult, PendingKind, PromptResponse, Result, RunInputs, RunSetup,
    RuntimeOptionHandler, SessionManager, SessionState, option_choice_payload,
};
use crate::quint_workflow::{
    APPROVED_VAR, Agent, Cause, Decision, Files, Finished, Image, MAX_ROUNDS, Pause, Run, Stage,
    Tools, change_review, error, summary, unrecorded_list,
};
use crate::session::{SessionPhase, WorkspaceMode};

pub(super) const APPROVE: &str = "quint-approve";
const REJECT: &str = "quint-reject";
const REVISE: &str = "quint-revise";
const CONTINUE: &str = "quint-continue";
const FIX_CODE: &str = "quint-fix-code";
const FIX_MODEL: &str = "quint-fix-model";

fn run_mut(session: &mut SessionState) -> Result<&mut Run> {
    session
        .quint_run
        .as_mut()
        .ok_or_else(|| error("Missing Quint review state"))
}

fn save(manager: &SessionManager, claim: &OperationClaim, session: &SessionState) -> Result<()> {
    if !claim
        .runtime
        .persist_if_active(claim, || manager.save(session))?
    {
        return Err(CruiseError::Interrupted);
    }
    Ok(())
}

fn set_stage(
    manager: &SessionManager,
    claim: &OperationClaim,
    session: &mut SessionState,
    next: Stage,
) -> Result<()> {
    if let Run::On { stage, .. } = run_mut(session)? {
        *stage = next;
    }
    save(manager, claim, session)
}

/// Apply one modeled action and save it before anything else happens.
fn advance(
    manager: &SessionManager,
    claim: &OperationClaim,
    session: &mut SessionState,
    action: impl FnOnce(&mut Run) -> Result<()>,
) -> Result<()> {
    action(run_mut(session)?)?;
    save(manager, claim, session)
}

pub(super) fn in_recovery(session: &SessionState) -> bool {
    session.quint_run.as_ref().is_some_and(Run::in_recovery)
}

fn workspace(session: &SessionState) -> &Path {
    session
        .worktree_path
        .as_deref()
        .unwrap_or(&session.base_dir)
}

/// The mismatch list of a session stopped by a final check whose saved mismatch list it does not record yet.
/// Older Cruise versions failed such sessions instead of recovering them.
fn unrecorded(manager: &SessionManager, session: &SessionState) -> Option<String> {
    // A person chose a main workflow step to run again, so the check starts over after it.
    if session.current_step.is_some() && !session.current_step_is_node_id {
        return None;
    }
    let run = session.quint_run.as_ref()?;
    unrecorded_list(run, &files(manager, session).ok()?, workspace(session))
}

pub(super) fn can_fix_model(manager: &SessionManager, session: &SessionState) -> bool {
    match session.phase {
        SessionPhase::Running => session.quint_run.as_ref().is_some_and(Run::can_fix_model),
        SessionPhase::Failed(_) | SessionPhase::Suspended => {
            session.quint_run.as_ref().is_some_and(Run::can_fix_model)
                || unrecorded(manager, session).is_some()
        }
        _ => false,
    }
}

/// Record "fix the model" on a stopped session; its next run drafts the change.
pub(super) fn fix_saved_model(manager: &SessionManager, session: &mut SessionState) -> Result<()> {
    if !matches!(
        session.phase,
        SessionPhase::Failed(_) | SessionPhase::Suspended
    ) {
        return Err(error(format!(
            "session is in '{}' phase and has no final-check mismatches to work on",
            session.phase.label()
        )));
    }
    let list = unrecorded(manager, session)
        .map(|list| files(manager, session)?.save_mismatches(&list))
        .transpose()?;
    let run = run_mut(session)?;
    if let Some(list) = list {
        run.mismatch_found(list)?;
    }
    run.validate()?;
    run.person_fixes_model()
}

/// Recovery and the final check need the code that the main workflow wrote. Recreating a
/// missing worktree would silently replace it with the base branch.
pub(super) fn ensure_written_code(session: &SessionState, mode: WorkspaceMode) -> Result<()> {
    if mode == WorkspaceMode::Worktree
        && session
            .quint_run
            .as_ref()
            .is_some_and(Run::needs_written_code)
        && let Some(path) = session.worktree_path.as_ref().filter(|path| !path.is_dir())
    {
        return Err(error(format!(
            "The worktree with this session's code is missing: {}. Restore it to continue the final Quint verification, or reset the session to start over",
            path.display()
        )));
    }
    Ok(())
}

fn choices(changed: bool) -> [OptionChoice; 3] {
    let (approve, reject) = if changed {
        (
            "Approve changed Quint model",
            "Reject the change and keep the code",
        )
    } else {
        ("Approve Quint model", "Reject and stop")
    };
    [
        OptionChoice::Selector {
            label: approve.into(),
            next: Some(APPROVE.into()),
        },
        OptionChoice::Selector {
            label: reject.into(),
            next: Some(REJECT.into()),
        },
        OptionChoice::TextInput {
            label: "Request changes".into(),
            next: Some(REVISE.into()),
        },
    ]
}

fn update_choices() -> [OptionChoice; 2] {
    [
        OptionChoice::Selector {
            label: "Approve updated Quint model".into(),
            next: Some(APPROVE.into()),
        },
        OptionChoice::Selector {
            label: "Reject and stop".into(),
            next: Some(REJECT.into()),
        },
    ]
}

fn files(manager: &SessionManager, state: &SessionState) -> Result<Files> {
    Files::new(
        &state.artifacts_path(&manager.sessions_dir()),
        state.execution_id.as_deref(),
    )
}

#[expect(clippy::too_many_lines, reason = "one durable approval state machine")]
pub(super) async fn begin_review(
    manager: &SessionManager,
    claim: &OperationClaim,
    setup: &mut RunSetup,
    inputs: &mut RunInputs,
    option: &RuntimeOptionHandler,
    on_start: &(dyn Fn(&str) -> Result<()> + Sync),
    on_log: &crate::step::command::StepLogCallback<'_>,
) -> Result<()> {
    let session = &mut setup.state;
    let Some(run @ Run::On { .. }) = &session.quint_run else {
        return Ok(());
    };
    run.validate()?;
    let files = files(manager, session)?;
    if setup.dag.state.completed
        && let Some(list) = unrecorded(manager, session)
    {
        let list = files.save_mismatches(&list)?;
        advance(manager, claim, session, |run| run.mismatch_found(list))?;
        on_log(
            "info",
            "Final Quint verification stopped on saved mismatches; continuing with recovery",
        );
    }
    let mut tools = None;
    loop {
        let stage = session
            .quint_run
            .as_ref()
            .and_then(Run::stage)
            .ok_or_else(|| error("Missing Quint review state"))?
            .clone();
        let recovery = session.quint_run.as_ref().and_then(Run::recovery).cloned();
        let model = match stage {
            Stage::MainFailed { .. } if setup.dag.state.completed => {
                return Err(error(
                    "A main workflow step failed; select the failed step to retry or reset the session",
                ));
            }
            Stage::MainFailed { preview } => files.approved(&preview)?,
            Stage::Verified { preview, .. } if !setup.dag.state.completed => {
                files.approved(&preview)?
            }
            Stage::Running { preview, .. }
            | Stage::Verified { preview, .. }
            | Stage::Mismatched { preview }
            | Stage::Fixing { preview, .. }
            | Stage::Paused { preview, .. } => {
                inputs
                    .vars
                    .set_named_file(APPROVED_VAR, files.approved(&preview)?);
                return Ok(());
            }
            Stage::Rejected { .. } => return Err(error(REJECTED)),
            Stage::Draft { feedback } => {
                if tools.is_none() {
                    tools = Some(Tools::load()?);
                }
                on_start("quint-draft")?;
                let agent = Agent {
                    workflow: &setup.compiled,
                    workspace: setup.workspace.path(),
                    token: &claim.token,
                    session: claim.session_id(),
                    retries: setup.rate_limit_retries,
                    on_log,
                };
                let model_sha256 = crate::retry::with_active_policy(
                    setup.retry_policy.clone(),
                    agent.draft(&inputs.vars, &files, feedback.as_deref(), recovery.as_ref()),
                )
                .await?;
                set_stage(manager, claim, session, Stage::Candidate { model_sha256 })?;
                continue;
            }
            Stage::Candidate { model_sha256 } => {
                if recovery.is_none()
                    && (session.current_step.is_some()
                        || setup.dag.state.completed
                        || setup.dag.state.current.is_some())
                {
                    return Err(error(
                        "A run cannot begin at an implementation step without Quint approval; reset the session",
                    ));
                }
                let tools = match &tools {
                    Some(tools) => tools,
                    None => tools.insert(Tools::load()?),
                };
                on_start("quint-preview")?;
                let review = recovery
                    .as_ref()
                    .map(|recovery| change_review(&files, recovery))
                    .transpose()?;
                let decision = match review_candidate(
                    &files,
                    tools,
                    &claim.token,
                    option,
                    &model_sha256,
                    review.as_deref(),
                    on_log,
                )
                .await
                {
                    Err(CruiseError::CommandError(message)) => {
                        set_stage(
                            manager,
                            claim,
                            session,
                            Stage::Draft {
                                feedback: Some(message.clone()),
                            },
                        )?;
                        return Err(error(message));
                    }
                    result => result?,
                };
                advance(manager, claim, session, |run| run.decide(decision))?;
                continue;
            }
            Stage::Approved { preview } => {
                if !files.rendered_candidate(&preview)? {
                    advance(manager, claim, session, |run| run.decide(Decision::Changed))?;
                    continue;
                }
                let Ok(model) = files.approved(&preview) else {
                    advance(manager, claim, session, |run| run.decide(Decision::Changed))?;
                    continue;
                };
                model
            }
        };
        advance(manager, claim, session, Run::begin_approved)?;
        inputs.vars.set_named_file(APPROVED_VAR, model);
        return Ok(());
    }
}

const REJECTED: &str = "Quint model rejected; implementation and pull-request creation stopped";

async fn review_candidate(
    files: &Files,
    tools: &Tools,
    token: &CancellationToken,
    option: &RuntimeOptionHandler,
    expected: &str,
    change: Option<&str>,
    log: &crate::step::command::StepLogCallback<'_>,
) -> Result<Decision> {
    let preview = files.preview(tools, token).await?;
    if preview.model_sha256 != expected {
        return Ok(Decision::Changed);
    }
    log(
        "info",
        &format!(
            "Quint PNG ready: model SHA-256 {}, PNG SHA-256 {}",
            preview.model_sha256, preview.image.sha256
        ),
    );
    let response = option
        .select_with_image(
            &choices(change.is_some()),
            Some(change.unwrap_or("Review the Quint state transitions before implementation.")),
            Some(token),
            Some(preview.image.clone()),
        )
        .await?;
    if !files.rendered_candidate(&preview)? {
        return Ok(Decision::Changed);
    }
    match response.next_step.as_deref() {
        Some(APPROVE) => {
            files.approve(&preview)?;
            log(
                "info",
                &format!("Approved Quint model {}", preview.model_sha256),
            );
            Ok(Decision::Approve(preview))
        }
        Some(REVISE) => {
            log(
                "info",
                "Quint model revision requested; implementation remains blocked",
            );
            Ok(Decision::Revise(response.text_input))
        }
        Some(REJECT) => Ok(Decision::Reject(preview)),
        _ => Err(error("Invalid Quint review decision")),
    }
}

type Action = Box<dyn FnOnce(&mut Run) -> Result<()> + Send>;

/// The parts of a run that the final check and its recovery share.
struct Finalizing<'a, 'b> {
    manager: &'a SessionManager,
    claim: &'a OperationClaim,
    option: &'a RuntimeOptionHandler,
    on_start: &'a (dyn Fn(&str) -> Result<()> + Sync),
    on_log: &'a crate::step::command::StepLogCallback<'b>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "the run's claim, state, and callbacks"
)]
pub(super) async fn finish_review(
    manager: &SessionManager,
    claim: &OperationClaim,
    setup: &mut RunSetup,
    inputs: &mut RunInputs,
    failed: usize,
    option: &RuntimeOptionHandler,
    on_start: &(dyn Fn(&str) -> Result<()> + Sync),
    on_log: &crate::step::command::StepLogCallback<'_>,
) -> Result<()> {
    let Some(Run::On { stage, .. }) = &setup.state.quint_run else {
        return Ok(());
    };
    if failed > 0 {
        if !setup.state.exec
            && let Stage::Running { preview, .. } = stage
        {
            let stage = Stage::MainFailed {
                preview: preview.clone(),
            };
            set_stage(manager, claim, &mut setup.state, stage)?;
        }
        return Err(error(format!(
            "Quint final verification blocked by {failed} failed main workflow step(s)"
        )));
    }
    if let Stage::Running {
        preview,
        finalizing,
    } = stage
    {
        if !finalizing {
            files(manager, &setup.state)?.archive_report()?;
        }
        let stage = Stage::Running {
            preview: preview.clone(),
            finalizing: true,
        };
        set_stage(manager, claim, &mut setup.state, stage)?;
    } else if matches!(stage, Stage::Verified { .. }) {
        return Ok(());
    } else if !in_recovery(&setup.state) {
        return Err(error("Quint approval missing before final verification"));
    }
    let run = Finalizing {
        manager,
        claim,
        option,
        on_start,
        on_log,
    };
    loop {
        let verified = run.step(setup, inputs).await;
        let finished = matches!(verified, Ok(Some(_)));
        // Whatever the step produced is saved; a person's choice decides what follows. A
        // cancelled run cannot save here, but keeps the choice in the state it stops with.
        if claim.runtime.take_model_fix(claim, finished) {
            on_log(
                "info",
                "A person chose to fix the Quint model; the written code is kept",
            );
            // The step may already have ended in a changed model.
            if run_mut(&mut setup.state)?.can_fix_model() {
                advance(manager, claim, &mut setup.state, Run::person_fixes_model)?;
            }
            continue;
        }
        if let Some(stage) = verified? {
            set_stage(manager, claim, &mut setup.state, stage)?;
            on_log(
                "info",
                "Approved Quint model passed final verification; receipts saved",
            );
            return Ok(());
        }
    }
}

impl Finalizing<'_, '_> {
    /// Do the work of the saved stage and save what it leads to. Returns the verified stage
    /// unsaved, so that a person's choice made meanwhile still comes first.
    async fn step(&self, setup: &mut RunSetup, inputs: &mut RunInputs) -> Result<Option<Stage>> {
        let run = run_mut(&mut setup.state)?;
        run.validate()?;
        let stage = run
            .stage()
            .cloned()
            .ok_or_else(|| error("Missing Quint review state"))?;
        let recovery = run.recovery().cloned();
        let token = self
            .claim
            .runtime
            .recovery_token(self.claim, run.can_fix_model());
        let files = files(self.manager, &setup.state)?;
        let agent = Agent {
            workflow: &setup.compiled,
            workspace: setup.workspace.path(),
            token: &token,
            session: self.claim.session_id(),
            retries: setup.rate_limit_retries,
            on_log: self.on_log,
        };
        let policy = setup.retry_policy.clone();
        let next: Action = match (stage, recovery) {
            (Stage::Draft { .. } | Stage::Candidate { .. } | Stage::Approved { .. }, Some(_)) => {
                begin_review(
                    self.manager,
                    self.claim,
                    setup,
                    inputs,
                    self.option,
                    self.on_start,
                    self.on_log,
                )
                .await?;
                return Ok(None);
            }
            (Stage::Running { preview, .. }, _) => {
                self.maintain_models(&agent, setup, &token).await?;
                (self.on_start)("quint-final")?;
                let finished =
                    crate::retry::with_active_policy(policy, agent.finish(&files, &preview))
                        .await?;
                match finished {
                    Finished::Verified(receipt) => {
                        return Ok(Some(Stage::Verified { preview, receipt }));
                    }
                    Finished::Mismatched(list) => {
                        (self.on_log)(
                            "info",
                            "Final Quint verification found mismatches; the list is saved in final-agent.json and nothing is published",
                        );
                        Box::new(|run| run.mismatch_found(list))
                    }
                }
            }
            (Stage::Mismatched { .. }, Some(recovery)) => {
                (self.on_start)("quint-judge")?;
                let round = recovery.rounds + 1;
                let cause = crate::retry::with_active_policy(
                    policy,
                    agent.judge(&inputs.vars, &files, &recovery),
                )
                .await?;
                let (action, next): (_, Action) = match cause {
                    Cause::Code => (
                        "fixing the code. A person can choose “Fix the model” at any time",
                        Box::new(Run::ai_fixes_code),
                    ),
                    Cause::Model(reason) => (
                        "the AI judged the approved model wrong and proposes a change for review",
                        Box::new(move |run| run.ai_proposes_model(&reason)),
                    ),
                };
                (self.on_log)(
                    "info",
                    &format!("Quint fix round {round} of {MAX_ROUNDS}: {action}"),
                );
                next
            }
            (Stage::Fixing { notes, .. }, Some(recovery)) => {
                (self.on_start)("quint-fix")?;
                crate::retry::with_active_policy(
                    policy,
                    agent.fix_code(&inputs.vars, &files, &recovery, notes.as_deref()),
                )
                .await?;
                Box::new(Run::implementation_fixed)
            }
            (Stage::Paused { pause, .. }, Some(recovery)) => {
                let list = summary(&files, &recovery)?;
                Box::new(self.paused(pause, &list, &token).await?)
            }
            _ => return Err(error("Quint approval missing before final verification")),
        };
        advance(self.manager, self.claim, &mut setup.state, next)?;
        Ok(None)
    }

    /// Wait for a person. The pause is already saved, so leaving the prompt unanswered or
    /// restarting only asks again on resume.
    async fn paused(
        &self,
        pause: Pause,
        list: &str,
        token: &CancellationToken,
    ) -> Result<impl FnOnce(&mut Run) -> Result<()> + Send + use<>> {
        let selector = |label: &str, next: &str| OptionChoice::Selector {
            label: label.into(),
            next: Some(next.into()),
        };
        let (choices, prompt) = match pause {
            Pause::RoundsUsedUp => (
                [
                    selector("Continue for 3 more rounds", CONTINUE),
                    selector("Fix the model", FIX_MODEL),
                ],
                format!(
                    "Paused: fix rounds used up\n\nThe AI used all {MAX_ROUNDS} fix rounds and the final check still finds mismatches. Nothing is published. The code and this list are kept.\n\n{list}"
                ),
            ),
            Pause::ChangeRejected => (
                [
                    OptionChoice::TextInput {
                        label: "Fix the code instead: say what to change".into(),
                        next: Some(FIX_CODE.into()),
                    },
                    selector("Fix the model again", FIX_MODEL),
                ],
                format!(
                    "Paused: changed model rejected\n\nThe model approved before applies again. Nothing is published. The code and this list are kept.\n\n{list}"
                ),
            ),
        };
        let response = self
            .option
            .select(&choices, &prompt, Some(&prompt), Some(token), None)
            .await?;
        let offered = |choice: &OptionChoice| match choice {
            OptionChoice::Selector { next, .. } | OptionChoice::TextInput { next, .. } => {
                *next == response.next_step
            }
        };
        if !choices.iter().any(offered) {
            return Err(error("Invalid Quint recovery choice"));
        }
        let choice = response.next_step.unwrap_or_default();
        (self.on_log)(
            "info",
            match choice.as_str() {
                CONTINUE => "A person continued the Quint fixes for 3 more rounds",
                FIX_CODE => "A person asked to fix the code instead of the Quint model",
                _ => "A person chose to fix the Quint model; the written code is kept",
            },
        );
        Ok(move |run: &mut Run| match choice.as_str() {
            CONTINUE => run.person_continues(),
            FIX_CODE => run.person_requests_code_fix(response.text_input),
            _ => run.person_fixes_model(),
        })
    }

    /// Covered repository models must describe the code before the final check fingerprints it.
    async fn maintain_models(
        &self,
        agent: &Agent<'_>,
        setup: &RunSetup,
        token: &CancellationToken,
    ) -> Result<()> {
        let base = crate::branch_diff::session_base_commit(&setup.state)
            .unwrap_or_else(|_| "HEAD".to_owned());
        let option = self.option;
        let approve = move |image: Image| -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<bool>> + Send + '_>,
        > {
            Box::pin(async move {
                let response = option
                    .select_with_image(
                        &update_choices(),
                        Some("Approve the updated repository Quint model before publication."),
                        Some(token),
                        Some(image),
                    )
                    .await?;
                match response.next_step.as_deref() {
                    Some(APPROVE) => Ok(true),
                    Some(REJECT) => Ok(false),
                    _ => Err(error("Invalid Quint review decision")),
                }
            })
        };
        crate::retry::with_active_policy(
            setup.retry_policy.clone(),
            crate::quint_workflow::maintain(
                agent,
                &Tools::load()?,
                &setup.state.artifacts_path(&self.manager.sessions_dir()),
                &base,
                &approve,
                self.on_log,
            ),
        )
        .await
    }
}

impl RuntimeOptionHandler {
    pub(super) async fn select_with_image(
        &self,
        choices: &[OptionChoice],
        plan: Option<&str>,
        token: Option<&CancellationToken>,
        image: Option<Image>,
    ) -> Result<OptionResult> {
        if choices.is_empty() {
            return Ok(OptionResult {
                next_step: None,
                text_input: None,
            });
        }
        let prompt = plan.unwrap_or("Select an option");
        let question = image.is_some().then_some(prompt);
        self.select(choices, prompt, question, token, image).await
    }

    /// `question` is what a client that attaches later is shown.
    async fn select(
        &self,
        choices: &[OptionChoice],
        prompt: &str,
        question: Option<&str>,
        token: Option<&CancellationToken>,
        image: Option<Image>,
    ) -> Result<OptionResult> {
        let effective = token.cloned().unwrap_or_else(|| self.token.clone());
        let has_image = image.is_some();
        let (id, receiver) = self.runtime.register_prompt_with_image(
            &self.session_id,
            self.claim_identity,
            PendingKind::Option,
            question,
            Some(choices),
            image,
        )?;
        if let Err(error) = self.sink.send(ApplicationEvent::OptionRequired {
            session_id: self.session_id.clone(),
            request_id: id.clone(),
            prompt: prompt.into(),
            choices: choices.iter().map(option_choice_payload).collect(),
            has_image,
        }) {
            self.runtime
                .unregister_prompt(&id, &self.session_id, self.claim_identity);
            return Err(error);
        }
        let runtime = Arc::clone(&self.runtime);
        let session_id = self.session_id.clone();
        let claim_identity = self.claim_identity;
        let response = tokio::task::spawn_blocking(move || {
            runtime.wait_prompt(
                &session_id,
                &id,
                claim_identity,
                &receiver,
                Some(&effective),
            )
        })
        .await
        .map_err(|error| CruiseError::Other(format!("option prompt worker failed: {error}")))??;
        match response {
            PromptResponse::Option(result) => Ok(result),
            PromptResponse::Ask(_) => Err(error("received ask response for option prompt")),
        }
    }
}

impl ApplicationRuntime {
    pub(super) fn prompt_image(&self, session_id: &str, request_id: &str) -> Result<Vec<u8>> {
        let missing = || {
            CruiseError::IoError(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "No active image for this prompt",
            ))
        };
        let image = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(request_id)
            .filter(|request| request.session_id == session_id)
            .and_then(|request| request.image.clone())
            .ok_or_else(missing)?;
        let state = self.manager.load(session_id)?;
        let bytes = image.read(&state.artifacts_path(&self.manager.sessions_dir()))?;
        let claims = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let request = pending
            .get_mut(request_id)
            .filter(|request| request.session_id == session_id)
            .filter(|request| {
                claims.get(session_id).is_some_and(|claim| {
                    claim.identity == request.claim_identity && !claim.token.is_cancelled()
                })
            })
            .ok_or_else(missing)?;
        request.image_served = true;
        Ok(bytes)
    }
}
