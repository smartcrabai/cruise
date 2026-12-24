//! Model-based test: replays traces of `tests/formal/quint_formal_first.qnt` against [`Run`].
//!
//! Every recovery step of a trace calls the method that `application/quint.rs` applies to the
//! saved run, and the run is then compared with the state of the specification. The slow work
//! around those methods (agent, checks, prompts, repository maintenance) is not replayed.

use quint_connect::{Driver, Result, State, Step, quint_run};
use serde::Deserialize;

use super::super::Image;
use super::{Decision, Pause, Preview, Run, Stage};

/// What the specification and a saved run have in common.
#[derive(Debug, Deserialize, PartialEq)]
#[serde(from = "SpecState")]
struct View {
    stage: String,
    /// The approved revision in use, 0 without one.
    approved: u32,
    /// The revision a person approved last, 0 before the first mismatch.
    last_approved: u32,
    list: u32,
    rounds: u32,
    unattended: u32,
    reason: String,
}

#[derive(Deserialize)]
struct SpecState {
    diagram: SpecDiagram,
    s: SpecRun,
}

#[derive(Deserialize)]
struct SpecDiagram {
    state: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpecRun {
    approved: u32,
    last_approved: u32,
    list: u32,
    rounds: u32,
    unattended: u32,
    reason: String,
}

impl From<SpecState> for View {
    fn from(SpecState { diagram, s }: SpecState) -> Self {
        let recovering = s.list > 0;
        Self {
            stage: match diagram.state.as_str() {
                // The application asks for a new draft when a preview cannot be made.
                "Resolve run flags" | "Draft Quint model" | "Preview blocked" => "draft",
                "Check Quint and render PNG" | "Await model decision" | "Decision suspended" => {
                    "candidate"
                }
                "Model approved" => "approved",
                "Rejected: stop" => "rejected",
                "Existing main workflow" => "main",
                "Main workflow step failed" => "main failed",
                "Main workflow complete" => "verified",
                "Mismatches listed" => "mismatched",
                "Fix implementation" | "Fix interrupted" => "fixing",
                "Paused: fix rounds used up" => "rounds used up",
                "Paused: changed model rejected" => "change rejected",
                "Resolve repository maintenance"
                | "Repository maintenance blocked"
                | "Verify Quint against final behavior"
                | "Final verification blocked" => "finalizing",
                _ => "unknown",
            }
            .into(),
            approved: s.approved,
            last_approved: if recovering { s.last_approved } else { 0 },
            list: s.list,
            rounds: s.rounds,
            unattended: s.unattended,
            reason: s.reason,
        }
    }
}

#[derive(Default)]
struct RunDriver {
    run: Option<Run>,
    /// The revision that the agent drafted last.
    revision: u32,
    lists: u32,
}

fn preview(revision: u32) -> Preview {
    Preview {
        model_sha256: revision.to_string(),
        image: Image {
            name: format!("quint/{revision}.png"),
            sha256: "png".into(),
        },
    }
}

fn revision(preview: &Preview) -> Result<u32> {
    let revision = preview.model_sha256.parse()?;
    anyhow::ensure!(*preview == self::preview(revision), "a mixed-up preview");
    Ok(revision)
}

fn apply(run: &mut Run, action: &str, list: u32) -> crate::error::Result<()> {
    match action {
        "mismatchFound" => run.mismatch_found(format!("list-{list}")),
        "aiFixesCode" => run.ai_fixes_code(),
        "aiProposesModel" => run.ai_proposes_model("the model forbids the retry"),
        "humanFixesModel" => run.person_fixes_model(),
        "humanContinues" => run.person_continues(),
        "humanRequestsCodeFix" => run.person_requests_code_fix(Some("in the client".into())),
        "implementationFixed" => run.implementation_fixed(),
        "useApproved" => run.begin_approved(),
        _ => Err(super::error(format!("unknown action {action}"))),
    }
}

impl RunDriver {
    fn run(&mut self) -> Result<&mut Run> {
        self.run
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("the trace did not start with replayInit"))
    }

    fn act(&mut self, action: &str) -> Result {
        let list = self.lists + 1;
        apply(self.run()?, action, list)?;
        if action == "mismatchFound" {
            self.lists = list;
        }
        Ok(())
    }

    fn refuse(&mut self, action: &str) -> Result {
        let list = self.lists + 1;
        let run = self.run()?;
        let before = run.clone();
        anyhow::ensure!(
            apply(run, action, list).is_err(),
            "{action} was not refused"
        );
        anyhow::ensure!(*run == before, "refusing {action} changed the run");
        Ok(())
    }

    fn decide(&mut self, decision: Decision) -> Result {
        Ok(self.run()?.decide(decision)?)
    }

    /// Stages that `application/quint.rs` writes itself.
    fn set_stage(&mut self, next: impl FnOnce(&Stage) -> Option<Stage>) -> Result {
        let Run::On { stage, .. } = self.run()? else {
            anyhow::bail!("the run is off");
        };
        *stage = next(stage).ok_or_else(|| anyhow::anyhow!("unexpected stage {stage:?}"))?;
        Ok(())
    }

    /// A restart loads the saved run again.
    fn restart(&mut self) -> Result {
        let run = self.run()?;
        let restored: Run = serde_json::from_str(&serde_json::to_string(run)?)?;
        anyhow::ensure!(restored == *run, "a restart changed the run");
        *run = restored;
        Ok(())
    }
}

fn pick(step: &Step, name: &str) -> Result<String> {
    let value = step
        .nondet_picks
        .get(name)
        .ok_or_else(|| anyhow::anyhow!("missing pick {name}"))?;
    Ok(String::deserialize(value.clone())?)
}

fn running(stage: &Stage, finalizing: bool) -> Option<Stage> {
    match stage {
        Stage::Running { preview, .. } => Some(Stage::Running {
            preview: preview.clone(),
            finalizing,
        }),
        _ => None,
    }
}

impl Driver for RunDriver {
    type State = View;

    fn step(&mut self, step: &Step) -> Result {
        match step.action_taken.as_str() {
            "replayInit" => {
                *self = Self {
                    run: Some(Run::On {
                        stage: Stage::Draft { feedback: None },
                        recovery: None,
                    }),
                    ..Self::default()
                }
            }
            "beginFormal" | "checkedAndRendered" | "noCoverageRecord" => {}
            action @ ("draft" | "retryPreview") => {
                self.revision += u32::from(action == "draft");
                let model_sha256 = self.revision.to_string();
                self.set_stage(|stage| {
                    matches!(stage, Stage::Draft { .. })
                        .then_some(Stage::Candidate { model_sha256 })
                })?;
            }
            "previewFailed" => self.set_stage(|stage| {
                matches!(stage, Stage::Candidate { .. }).then(|| Stage::Draft {
                    feedback: Some("typecheck failed".into()),
                })
            })?,
            "requestChanged" => self.decide(Decision::Changed)?,
            "approveModel" => self.decide(Decision::Approve(preview(self.revision)))?,
            "rejectFirst" | "rejectChange" => {
                self.decide(Decision::Reject(preview(self.revision)))?;
            }
            "reviseModel" => self.decide(Decision::Revise(Some("smaller".into())))?,
            "beginImplementation" | "verifyReapproved" | "rerunMain" => self.act("useApproved")?,
            "mainStepFailed" => self.set_stage(|stage| match stage {
                Stage::Running { preview, .. } => Some(Stage::MainFailed {
                    preview: preview.clone(),
                }),
                _ => None,
            })?,
            "completeFormal" => self.set_stage(|stage| running(stage, true))?,
            "checkAndRecord" => {
                let receipt = serde_json::from_value(serde_json::json!({
                    "workspace_sha256": "", "report_sha256": "", "tests": 1
                }))?;
                self.set_stage(|stage| match stage {
                    Stage::Running {
                        preview,
                        finalizing: true,
                    } => Some(Stage::Verified {
                        preview: preview.clone(),
                        receipt,
                    }),
                    _ => None,
                })?;
            }
            action @ ("mismatchFound"
            | "aiFixesCode"
            | "aiProposesModel"
            | "implementationFixed"
            | "humanFixesModel"
            | "humanContinues"
            | "humanRequestsCodeFix") => self.act(action)?,
            "refused" => self.refuse(&pick(step, "attempt")?)?,
            "suspend" | "maintenanceFailed" | "finalCheckFailed" | "fixInterrupted" | "resume"
            | "retryMaintenance" | "retryFinalCheck" | "resumeFix" => self.restart()?,
            action => anyhow::bail!("unknown action {action}"),
        }
        let run = self.run()?;
        run.validate()?;
        anyhow::ensure!(
            run.can_fix_model() == apply(&mut run.clone(), "humanFixesModel", 0).is_ok(),
            "“Fix the model” is offered exactly when it works"
        );
        Ok(())
    }
}

impl State<RunDriver> for View {
    fn from_driver(driver: &RunDriver) -> Result<Self> {
        let Some(Run::On { stage, recovery }) = &driver.run else {
            anyhow::bail!("the run is off");
        };
        let (name, approved) = match stage {
            Stage::Draft { .. } => ("draft", None),
            Stage::Candidate { .. } => ("candidate", None),
            Stage::Rejected { .. } => ("rejected", None),
            Stage::Approved { preview } => ("approved", Some(preview)),
            Stage::Running {
                preview,
                finalizing: false,
            } => ("main", Some(preview)),
            Stage::Running { preview, .. } => ("finalizing", Some(preview)),
            Stage::MainFailed { preview } => ("main failed", Some(preview)),
            Stage::Verified { preview, .. } => ("verified", Some(preview)),
            Stage::Mismatched { preview } => ("mismatched", Some(preview)),
            Stage::Fixing { preview, .. } => ("fixing", Some(preview)),
            Stage::Paused {
                preview,
                pause: Pause::RoundsUsedUp,
            } => ("rounds used up", Some(preview)),
            Stage::Paused { preview, .. } => ("change rejected", Some(preview)),
        };
        if let Some(recovery) = recovery {
            anyhow::ensure!(
                recovery.list_sha256 == format!("list-{}", recovery.list),
                "the newest list is not the one in use"
            );
        }
        let recovery = recovery.as_deref();
        Ok(Self {
            stage: name.into(),
            approved: approved.map_or(Ok(0), revision)?,
            last_approved: recovery.map_or(Ok(0), |recovery| revision(&recovery.approved))?,
            list: recovery.map_or(0, |recovery| recovery.list),
            rounds: recovery.map_or(0, |recovery| recovery.rounds),
            unattended: recovery.map_or(0, |recovery| recovery.unattended),
            reason: match recovery.and_then(|recovery| recovery.reason.as_deref()) {
                None => String::new(),
                Some(reason) if reason.starts_with("The AI judged the approved model wrong") => {
                    "AI judged the model wrong".into()
                }
                Some("A person asked to fix the model.") => "a person asked".into(),
                Some(reason) => reason.to_owned(),
            },
        })
    }
}

// The seed is fixed so that CI is reproducible. Change it locally to explore other traces.
#[quint_run(
    spec = "tests/formal/quint_formal_first.qnt",
    init = "replayInit",
    step = "replayStep",
    max_samples = 300,
    max_steps = 40,
    seed = "57"
)]
#[ignore = "requires Quint; run `bash scripts/check_quint_formal_first.sh`"]
fn recovery_follows_the_formal_first_specification() -> impl Driver {
    RunDriver::default()
}
