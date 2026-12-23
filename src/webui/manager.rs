//! Cookie-authenticated Manager pages and form actions.

use std::path::{Path, PathBuf};

use axum::extract::{
    Form, FromRequest as _, Multipart, Path as UrlPath, Request, rejection::FormRejection,
};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};

use crate::daemon::api::manager::{
    Action, dispatch_action, enriched_snapshot, startup_action_error,
};
use crate::error::Result;
use crate::manager::{self, Correction, GoalStatus, Task};
use crate::manager_coordinator::corrections::CorrectionRequest;
use crate::step::option::OptionResult;

use super::handlers::{Fields, Form as FormPairs};
use super::pages::{self, render, respond_page};
use super::partials::{by_id, targeted};
use super::templates::{RawHtml, escape_html};
use super::{UiState, WebState};

pub(super) fn routes() -> Router<WebState> {
    let router = Router::new()
        .route("/manager", get(list))
        .route("/manager/{repo}", get(detail))
        .route("/webui/manager/open", post(open))
        .route("/webui/manager/{repo}/sync", get(sync))
        .route("/webui/manager/{repo}/images/{id}", get(image))
        .route(
            "/webui/manager/{repo}/quint-preview/{revision}/{index}",
            get(quint_preview),
        );
    [
        "message",
        "retry-image-turn",
        "propose",
        "approve",
        "bind-quint",
        "preview-corrective",
        "approve-corrective",
        "pause",
        "resume",
        "resume-task",
        "retry",
        "answer",
        "answer-option",
    ]
    .into_iter()
    .fold(router, |router, name| {
        router.route(
            &format!("/webui/manager/{{repo}}/{name}"),
            post(action).layer(Extension(name)),
        )
    })
}

fn encode(repository: &Path) -> String {
    URL_SAFE_NO_PAD.encode(repository.to_string_lossy().as_bytes())
}

fn url(repository: &Path) -> String {
    format!("/manager/{}", encode(repository))
}

pub(super) fn goal_url(goal_id: &str) -> Option<String> {
    manager::readable_snapshots()
        .map_err(|error| eprintln!("webui: cannot resolve Manager child owner: {error}"))
        .ok()?
        .into_iter()
        .find(|record| record.goals.iter().any(|goal| goal.id == goal_id))
        .map(|record| url(&record.repository))
}

fn repository(key: &str) -> Result<Option<PathBuf>> {
    let Ok(decoded) = URL_SAFE_NO_PAD.decode(key) else {
        return Ok(None);
    };
    Ok(manager::readable_snapshots()?
        .into_iter()
        .map(|record| record.repository)
        .find(|path| path.to_str().is_some_and(|path| path.as_bytes() == decoded)))
}

async fn blocking(build: impl FnOnce() -> Result<Response> + Send + 'static) -> Response {
    match tokio::task::spawn_blocking(move || render(build)).await {
        Ok(response) => response,
        Err(error) => render(|| Err(crate::error::CruiseError::Other(error.to_string()))),
    }
}

async fn list(UiState(state): UiState, headers: HeaderMap) -> Response {
    blocking(move || list_page(&state, &headers, None)).await
}

fn list_page(state: &WebState, headers: &HeaderMap, error: Option<&str>) -> Result<Response> {
    let records: Vec<_> = manager::readable_snapshots()?
            .into_iter()
            .map(|record| {
                let counts: Vec<_> = [GoalStatus::Active, GoalStatus::Paused, GoalStatus::Blocked,
                    GoalStatus::Verifying, GoalStatus::AwaitingMerge, GoalStatus::Completed]
                    .into_iter()
                    .map(|status| json!({"status": status, "count": record.goals.iter().filter(|goal| goal.status == status).count()}))
                    .collect();
                json!({
                    "url": url(&record.repository), "repository": record.repository,
                    "counts": counts, "pending": record.proposal.is_some(),
                    "running": crate::manager_provider::active_turn(&record.repository).is_some(),
                })
            })
            .collect();
    let main = state
        .templates
        .render("manager-list", &json!({"records": records, "error": error}))?;
    respond_page(state, headers, main, None, Some("/manager"), String::new())
}

async fn open(
    UiState(state): UiState,
    headers: HeaderMap,
    form: std::result::Result<FormPairs, FormRejection>,
) -> Response {
    blocking(move || {
        let invalid = |message: &str| {
            if pages::is_fragment_request(&headers) {
                Ok(inline_error(
                    StatusCode::BAD_REQUEST,
                    "manager-open-error",
                    message,
                ))
            } else {
                Ok((
                    StatusCode::BAD_REQUEST,
                    list_page(&state, &headers, Some(message))?,
                )
                    .into_response())
            }
        };
        let fields = match form {
            Ok(Form(pairs)) => Fields::from(pairs),
            Err(error) => return invalid(&error.body_text()),
        };
        let Some(path) = fields.get("path").filter(|path| !path.is_empty()) else {
            return invalid("Missing form field: path");
        };
        match manager::snapshot(Path::new(path)) {
            Ok(snapshot) => {
                if repository(&encode(&snapshot.repository))?.is_none() {
                    return invalid("No Manager record exists for this repository.");
                }
                if let Err(error) = manager::checkout_for(&snapshot.repository) {
                    return invalid(&error.to_string());
                }
                let destination = url(&snapshot.repository);
                if pages::is_fragment_request(&headers) {
                    Ok(([("HX-Redirect", destination)], "").into_response())
                } else {
                    Ok(Redirect::to(&destination).into_response())
                }
            }
            Err(error) => invalid(&error.to_string()),
        }
    })
    .await
}

async fn detail(
    UiState(state): UiState,
    UrlPath(key): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    blocking(move || {
        let Some(repository) = repository(&key)? else {
            let main = pages::error_page_html(&state, "Page not found")?;
            return Ok((
                StatusCode::NOT_FOUND,
                respond_page(&state, &headers, main, None, None, String::new())?,
            )
                .into_response());
        };
        let cwd = manager::checkout_for(&repository)?;
        let region = region_html(&state, &key, &cwd)?;
        let main = state.templates.render(
            "manager-page",
            &json!({
                "key": key, "repository": repository, "region": RawHtml::new(region),
            }),
        )?;
        respond_page(
            &state,
            &headers,
            main,
            None,
            Some(&format!("/manager/{key}")),
            String::new(),
        )
    })
    .await
}

fn region_html(state: &WebState, key: &str, cwd: &Path) -> Result<String> {
    let mut snapshot = enriched_snapshot(state, cwd)?;
    snapshot["running"] = json!(snapshot["repository"].as_str().is_some_and(|repository| {
        crate::manager_provider::active_turn(Path::new(repository)).is_some()
    }));
    // Keep the exact revision when it crosses the TSX number boundary.
    if let Some(revision) = snapshot["proposal"]["revision"].as_u64() {
        snapshot["proposal"]["revision"] = json!(revision.to_string());
        let bindings: Vec<_> = snapshot["proposal"]["contract"]["task_quint"]
            .as_object()
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(index, (task, binding))| {
                json!({
                    "task": task,
                    "binding": binding,
                    "url": format!("/webui/manager/{key}/quint-preview/{revision}/{index}"),
                })
            })
            .collect();
        snapshot["quint_bindings"] = json!(bindings);
    }
    let mut review = snapshot["proposal"]["objective"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if let Some(tasks) = snapshot["proposal"]["contract"]["task_images"].as_object() {
        use std::fmt::Write as _;
        for (task, images) in tasks {
            if let Some(images) = images.as_array() {
                for image in images {
                    let _ = write!(
                        review,
                        "\n{task}: {} ({})",
                        image["id"].as_str().unwrap_or_default(),
                        image["sha256"].as_str().unwrap_or_default()
                    );
                }
            }
        }
    }
    snapshot["approval_objective"] = json!(review);
    if let Some(turns) = snapshot["transcript"].as_array_mut() {
        for turn in turns {
            if turn["images"].is_null() {
                turn["images"] = json!([]);
            }
            turn["can_retry_image"] =
                json!(turn["image_started"] == false && turn["status"] == "interrupted");
        }
    }
    if let Some(goals) = snapshot["goals"].as_array_mut() {
        for goal in goals {
            goal_controls(goal)?;
            let preview = &mut goal["execution"]["corrective_preview"];
            if let Some(revision) = preview["revision"].as_u64() {
                preview["revision"] = json!(revision.to_string());
            }
        }
    }
    let props = Value::Object(
        [
            ("key".into(), Value::String(key.into())),
            ("snapshot".into(), snapshot),
        ]
        .into_iter()
        .collect(),
    );
    state.templates.render("manager-region", &props)
}

fn goal_controls(value: &mut Value) -> Result<()> {
    let goal: manager::Goal = serde::Deserialize::deserialize(&*value)?;
    let execution = &goal.execution;
    let blocked = goal.status == GoalStatus::Blocked;
    let active = goal.status == GoalStatus::Active;
    let can_retry_verification =
        crate::manager_publication::validate_verification_retry(&goal).is_ok();
    value["execution"]["can_retry_verification"] = json!(can_retry_verification);
    value["execution"]["can_preview_corrective"] =
        json!(crate::manager_publication::corrective_tip(&goal).is_ok());
    value["execution"]["effective_base"] = json!(
        execution
            .retarget
            .as_ref()
            .filter(|run| run.applied)
            .map(|_| goal.effective_base())
    );
    // A paused Goal always offers the same action.
    value["execution"]["can_resume_goal"] = json!(
        blocked
            && (crate::manager_coordinator::interruption::blocked_child(&goal).is_some()
                || crate::manager_coordinator::blocked_by_trust(&goal))
    );
    if let Some(preview) = &execution.corrective_preview {
        let (title, summary) = corrective_summary(preview);
        value["execution"]["corrective_preview"]["title"] = json!(title);
        value["execution"]["corrective_preview"]["summary"] = json!(summary);
        let can_approve = match &preview.correction {
            Correction::Task(_) => crate::manager_publication::corrective_tip(&goal).is_ok(),
            Correction::Retarget(reviewed) => {
                reviewed.conflict.is_none()
                    && reviewed.merge_tree.is_some()
                    && crate::manager_publication::can_retry_title_rejection(&goal)
            }
            _ => true,
        };
        value["execution"]["can_approve_corrective"] = json!(can_approve);
    }
    if let Some(attempts) = value["execution"]["attempts"].as_array_mut() {
        for (attempt, data) in execution.attempts.iter().zip(attempts) {
            let current = !goal.task_resolved(&attempt.task_id)
                && !execution.attempts.iter().any(|other| {
                    other.task_id == attempt.task_id
                        && (other.attempt > attempt.attempt
                            || other.integrated
                            || other.integration_intent.is_some())
                });
            let phase = data["child_state"]["phase"].as_str();
            let interrupted = matches!(phase, Some("Failed" | "Suspended"));
            let ready = current && !attempt.resume_pending;
            // A correction that was approved but not started needs a new approval, not a resume.
            let can_resume = ready
                && active
                && interrupted
                && !attempt.resume_starting
                && attempt.correction_pending.is_none();
            let can_retry = ready
                && ((active
                    && !attempt.resume_starting
                    && interrupted
                    && attempt.result_sha.is_none()
                    && attempt.finalization_intent.is_none())
                    || (blocked
                        && phase == Some("Completed")
                        && goal.reason.as_deref().is_some_and(|reason| {
                            reason.starts_with(&format!(
                                "Child {} integration requires attention:",
                                attempt.session_id
                            ))
                        })));
            data["can_resume"] = json!(can_resume);
            data["can_retry"] = json!(can_retry);
        }
    }
    Ok(())
}

/// Title and body of a corrective preview for the review panel: only reviewed data.
fn corrective_summary(preview: &manager::CorrectivePreview) -> (String, String) {
    match &preview.correction {
        Correction::Task(task) => (task.id.clone(), task.instructions.clone()),
        Correction::Amendment(edits) => {
            let ids: Vec<&str> = edits.iter().map(|edit| edit.target.label().1).collect();
            let passages: Vec<String> = edits
                .iter()
                .map(|edit| {
                    let (kind, id) = edit.target.label();
                    format!("{kind} {id}\n- {}\n+ {}", edit.replace, edit.with)
                })
                .collect();
            (ids.join(", "), passages.join("\n\n"))
        }
        Correction::Resume(correction) => (
            format!(
                "{} #{} @ {}",
                correction.task_id, correction.attempt, correction.step
            ),
            correction.instructions.clone(),
        ),
        Correction::Evidence(request) => {
            let blobs: Vec<String> = request
                .blobs
                .iter()
                .map(|blob| format!("{} {}", blob.path, blob.blob))
                .collect();
            (
                format!("{} #{}", request.task_id, request.attempt),
                format!(
                    "{} -> {}\n{}",
                    request.criteria.join(", "),
                    request.checks.join(", "),
                    blobs.join("\n")
                ),
            )
        }
        Correction::Retarget(reviewed) => (
            format!("{} · {}", reviewed.repository, reviewed.target_ref),
            format!(
                "Goal: {}\nGoal tip: {}\nProposal revision: {}\nContract revision: {}\n{} → {}\n\n{}\nVerification SHA-256: {}\n\nCommits:\n{}\n\nChanged files:\n{}\n\nMerge conflicts: {}",
                preview.goal_id,
                preview.integrated_tip,
                reviewed.proposal_revision,
                preview.contract_revision,
                reviewed.old_base,
                reviewed.new_base,
                reviewed.publication_rejection,
                reviewed.publication_digest,
                reviewed.commits,
                reviewed.files,
                reviewed.conflict.as_deref().unwrap_or("none")
            ),
        ),
    }
}

fn region_partial(state: &WebState, key: &str, cwd: &Path) -> Result<String> {
    Ok(targeted(
        "#manager-region",
        "innerMorph",
        &region_html(state, key, cwd)?,
    ))
}

async fn sync(UiState(state): UiState, UrlPath(key): UrlPath<String>) -> Response {
    blocking(move || {
        let Some(repository) = repository(&key)? else {
            return Ok(StatusCode::NOT_FOUND.into_response());
        };
        let cwd = manager::checkout_for(&repository)?;
        Ok(Html(region_partial(&state, &key, &cwd)?).into_response())
    })
    .await
}

async fn image(
    UiState(_state): UiState,
    UrlPath((key, id)): UrlPath<(String, String)>,
) -> Response {
    blocking(move || {
        let Some(repository) = repository(&key)? else {
            return Ok(StatusCode::NOT_FOUND.into_response());
        };
        let snapshot = manager::snapshot_for_repository(repository)?;
        let Some(image) = snapshot
            .transcript
            .iter()
            .flat_map(|turn| &turn.images)
            .find(|image| image.id == id)
        else {
            return Ok(StatusCode::NOT_FOUND.into_response());
        };
        let Ok((mime, bytes)) = image.read(&snapshot.repository) else {
            return Ok(StatusCode::NOT_FOUND.into_response());
        };
        Ok((
            [
                (header::CONTENT_TYPE, mime),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            bytes,
        )
            .into_response())
    })
    .await
}

async fn quint_preview(
    UiState(state): UiState,
    UrlPath((key, revision, index)): UrlPath<(String, u64, usize)>,
) -> Response {
    blocking(move || {
        let Some(repository) = repository(&key)? else {
            return Ok(StatusCode::NOT_FOUND.into_response());
        };
        let cwd = manager::checkout_for(&repository)?;
        let snapshot = manager::snapshot(&cwd)?;
        let Some(binding) = snapshot
            .proposal
            .as_ref()
            .filter(|proposal| proposal.revision == revision)
            .and_then(|proposal| proposal.contract.as_ref())
            .and_then(|contract| contract.task_quint.values().nth(index))
        else {
            return Ok(StatusCode::NOT_FOUND.into_response());
        };
        let Ok((_, png)) = binding.read(state.application.managed_session_store(), &repository)
        else {
            return Ok(StatusCode::NOT_FOUND.into_response());
        };
        Ok((
            [
                (axum::http::header::CONTENT_TYPE, "image/png"),
                (axum::http::header::CACHE_CONTROL, "private, no-store"),
                (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            png,
        )
            .into_response())
    })
    .await
}

fn inline_error(status: StatusCode, id: &str, message: &str) -> Response {
    (
        status,
        Html(by_id(
            id,
            &format!("<p role=\"alert\">{}</p>", escape_html(message)),
        )),
    )
        .into_response()
}

fn action_error(status: StatusCode, message: &str) -> Response {
    inline_error(status, "manager-action-error", message)
}

async fn parse_message_upload(
    request: Request,
    state: &WebState,
) -> std::result::Result<Action, String> {
    let mut multipart = Multipart::from_request(request, state)
        .await
        .map_err(|e| e.body_text())?;
    let mut text = None;
    let mut images = Vec::new();
    let mut total = 0;
    while let Some(field) = multipart.next_field().await.map_err(|e| e.body_text())? {
        match field.name() {
            Some("text") if text.is_none() => {
                text = Some(field.text().await.map_err(|e| e.body_text())?);
            }
            Some("manager_images") => {
                let Some(name) = field
                    .file_name()
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
                else {
                    continue;
                };
                let bytes = field.bytes().await.map_err(|e| e.body_text())?;
                total += bytes.len();
                if total > manager::images::LIMIT || images.len() >= manager::images::MAX_FILES {
                    return Err("Manager accepts up to eight images and 1 MiB per message".into());
                }
                images.push(
                    manager::images::Upload::from_bytes(Path::new(&name), bytes)
                        .map_err(|e| e.to_string())?,
                );
            }
            _ => {}
        }
    }
    Ok(Action::Message {
        text: text.ok_or("Missing form field: text")?,
        images,
    })
}

async fn action(
    UiState(state): UiState,
    UrlPath(key): UrlPath<String>,
    Extension(name): Extension<&'static str>,
    request: Request,
) -> Response {
    let multipart = name == "message"
        && request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("multipart/form-data;"));
    let action = if multipart {
        parse_message_upload(request, &state).await
    } else {
        match FormPairs::from_request(request, &state).await {
            Ok(Form(pairs)) => parse_action(name, &Fields::from(pairs)),
            Err(error) => Err(error.body_text()),
        }
    };
    blocking(move || {
        if let Some((status, message)) = startup_action_error(&state) {
            return Ok(action_error(status, &message));
        }
        let Some(repository) = repository(&key)? else {
            return Ok(action_error(
                StatusCode::NOT_FOUND,
                "Unknown Manager repository",
            ));
        };
        let action = match action {
            Ok(action) => action,
            Err(message) => return Ok(action_error(StatusCode::BAD_REQUEST, &message)),
        };
        let cwd = match manager::checkout_for(&repository) {
            Ok(cwd) => cwd,
            Err(error) => return Ok(action_error(StatusCode::NOT_FOUND, &error.to_string())),
        };
        match dispatch_action(&state, &cwd, action) {
            Ok((status, _)) if status.is_success() => {
                let mut html = by_id("manager-action-error", "");
                html.push_str(&region_partial(&state, &key, &cwd)?);
                Ok((status, Html(html)).into_response())
            }
            Ok((status, value)) => Ok(action_error(
                status,
                value["error"].as_str().unwrap_or_default(),
            )),
            Err(error) => {
                let (mut status, message) = crate::daemon::api::error_details(&error);
                if let crate::error::CruiseError::Other(reason) = error {
                    status = if reason.starts_with("unknown Manager goal")
                        || reason.starts_with("unknown Manager task")
                    {
                        StatusCode::NOT_FOUND
                    } else if matches!(
                        reason.as_str(),
                        "stale or unknown Manager ask prompt"
                            | "stale or unknown Manager option prompt"
                    ) {
                        StatusCode::CONFLICT
                    } else if reason == "invalid corrective task or dependencies" {
                        StatusCode::BAD_REQUEST
                    } else {
                        status
                    };
                }
                Ok(action_error(status, &message))
            }
        }
    })
    .await
}

fn parse_action(name: &str, fields: &Fields) -> std::result::Result<Action, String> {
    let required = |name: &str| {
        fields
            .get(name)
            .ok_or_else(|| format!("Missing form field: {name}"))
    };
    let field = |name: &str| required(name).map(str::to_owned);
    let goal_id = || field("goal_id");
    let task_id = || field("task_id");
    let prompt_id = || field("prompt_id");
    let revision = || {
        required("revision")?
            .parse::<u64>()
            .map_err(|_| "Invalid revision".to_string())
    };
    let optional = |name: &str| {
        fields
            .get(name)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    Ok(match name {
        "message" => Action::Message {
            text: field("text")?,
            images: Vec::new(),
        },
        "retry-image-turn" => Action::RetryImageTurn {
            turn_id: field("turn_id")?,
        },
        "propose" => Action::Propose,
        "bind-quint" => Action::BindQuint {
            proposal_id: field("proposal_id")?,
            revision: revision()?,
            task_id: task_id()?,
            source_session: field("source_session")?,
        },
        "approve" => Action::Approve {
            proposal_id: field("proposal_id")?,
            revision: revision()?,
        },
        "preview-corrective" => Action::PreviewCorrective {
            goal_id: goal_id()?,
            expected_tip: field("expected_tip")?,
            request: CorrectionRequest::Task(Task {
                id: task_id()?,
                instructions: field("instructions")?,
                dependencies: Vec::new(),
            }),
        },
        "approve-corrective" => Action::ApproveCorrective {
            goal_id: goal_id()?,
            preview_id: field("preview_id")?,
            revision: revision()?,
        },
        "pause" => Action::Pause {
            goal_id: goal_id()?,
        },
        "resume" => Action::Resume {
            goal_id: goal_id()?,
        },
        "resume-task" => Action::ResumeTask {
            goal_id: goal_id()?,
            task_id: task_id()?,
        },
        "retry" => Action::Retry {
            goal_id: goal_id()?,
            task_id: optional("task_id"),
        },
        "answer" => Action::Answer {
            goal_id: goal_id()?,
            prompt_id: prompt_id()?,
            answer: field("answer")?,
        },
        "answer-option" => Action::AnswerOption {
            goal_id: goal_id()?,
            prompt_id: prompt_id()?,
            option: OptionResult {
                next_step: optional("nextStep"),
                text_input: fields.get("textInput").map(str::to_owned),
            },
        },
        _ => return Err("Unknown Manager action".into()),
    })
}
