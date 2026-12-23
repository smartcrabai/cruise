//! Fragment and action routes under `/webui`.

use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Multipart, Path, Query, Request};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use tower::ServiceExt as _;
use tower_http::services::ServeFile;

use crate::application::{
    CurrentStepUpdateDto, ExecStartRequest, Interactive, MergePrOutcome, NewSessionRequest,
    OperationKind, PlanRequest, PrMergeMethod, RunRequest, SessionSettingsRequest,
};
use crate::error::{CruiseError, Result};
use crate::session::WorkspaceMode;
use crate::step::option::OptionResult;

use super::partials;
use super::templates::RawHtml;
use super::view::{
    AttachmentListVm, AttachmentVm, DirectorySuggestionsVm, EditorVm, MergeCheckVm,
    MergePrDialogVm, PublishDialogVm, RepoOptionsVm, SessionSettingsVm, SettingsVm, ToastKind,
    ToastVm,
};
use super::{UiState, WebState};

const HX_PUSH_URL: HeaderName = HeaderName::from_static("hx-push-url");

/// Directory uploaded attachments are staged in before a session exists.
pub(crate) fn uploads_dir() -> PathBuf {
    std::env::temp_dir().join("cruise-webui-uploads")
}

// --- form/query helpers ----------------------------------------------------

/// Raw urlencoded pairs, which keep repeated fields such as `skippedSteps`.
#[derive(Debug, Default)]
pub(crate) struct Fields(Vec<(String, String)>);

impl Fields {
    pub(crate) fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    pub(crate) fn text(&self, name: &str) -> String {
        self.get(name).unwrap_or_default().to_string()
    }

    /// Non-empty value, trimmed.
    pub(crate) fn opt(&self, name: &str) -> Option<String> {
        self.get(name)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
    }

    pub(crate) fn flag(&self, name: &str) -> bool {
        self.get(name)
            .is_some_and(|value| value != "false" && value != "off" && !value.is_empty())
    }

    pub(crate) fn all(&self, name: &str) -> Vec<String> {
        self.0
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .collect()
    }
}

impl From<Vec<(String, String)>> for Fields {
    fn from(pairs: Vec<(String, String)>) -> Self {
        Self(pairs)
    }
}

pub(super) type Form = axum::extract::Form<Vec<(String, String)>>;
type Params = Query<Vec<(String, String)>>;

fn html(body: String) -> Response {
    Html(body).into_response()
}

fn push_url(mut response: Response, url: &str) -> Response {
    if let Ok(value) = HeaderValue::from_str(url) {
        response.headers_mut().insert(HX_PUSH_URL, value);
    }
    response
}

/// 400 whose body is only a toast partial, leaving the page untouched.
fn fail(state: &WebState, context: &str, error: &CruiseError) -> Response {
    let toast = partials::toast(state, &ToastVm::failed(context, error.to_string()));
    (StatusCode::BAD_REQUEST, Html(toast)).into_response()
}

fn run<F>(state: &WebState, context: &str, build: F) -> Response
where
    F: FnOnce() -> Result<Response>,
{
    match build() {
        Ok(response) => response,
        Err(error) => fail(state, context, &error),
    }
}

fn fragment<F>(state: &WebState, context: &str, build: F) -> Response
where
    F: FnOnce() -> Result<String>,
{
    run(state, context, || build().map(html))
}

// --- fragment routes -------------------------------------------------------

pub(crate) async fn sidebar(UiState(state): UiState, headers: HeaderMap) -> Response {
    let selected = super::pages::current_session_id(&headers);
    fragment(&state, "Sidebar", || {
        let vm = partials::sidebar_vm(&state, selected.as_deref())?;
        let rows = state.templates.render("sidebar-rows", &vm)?;
        Ok(format!(
            "{}{}",
            partials::by_id("session-list", &rows),
            partials::run_all_control_partial(&state, &vm)?
        ))
    })
}

pub(crate) async fn tab(
    UiState(state): UiState,
    Path((id, tab)): Path<(String, String)>,
) -> Response {
    let tab = super::pages::normalize_tab(Some(tab.as_str()));
    fragment(&state, "Tab", || {
        super::pages::tab_panel_html(&state, &id, tab)
    })
}

pub(crate) async fn session_log(UiState(state): UiState, Path(id): Path<String>) -> Response {
    fragment(&state, "Log", || partials::log_tab_html(&state, &id, None))
}

pub(crate) async fn session_sync(
    UiState(state): UiState,
    Path(id): Path<String>,
    Query(params): Params,
) -> Response {
    let client = Fields::from(params).text("v");
    match state.application.session_view_version(&id) {
        Err(_) => fragment(&state, "Sync", || {
            Ok(partials::by_id(
                "main",
                &super::pages::error_page_html(&state, "Session not found")?,
            ))
        }),
        Ok(version) if version == client => StatusCode::NO_CONTENT.into_response(),
        Ok(version) => fragment(&state, "Sync", || {
            partials::session_sync_partials(&state, &id, &version)
        }),
    }
}

pub(crate) async fn session_settings(UiState(state): UiState, Path(id): Path<String>) -> Response {
    fragment(&state, "Settings", || settings_html(&state, &id, true))
}

fn settings_html(state: &WebState, id: &str, open: bool) -> Result<String> {
    let session_state = state.application.reconcile_session(id)?;
    let session_flags = session_state.flags.clone();
    let session = super::dto::session_dto(&state.application, session_state, false);
    let defaults = state.application.new_session_config_defaults(
        std::path::Path::new(&session.base_dir),
        session.config_path.as_deref(),
        session.repo.as_deref(),
    );
    let (steps_vm, step_options) = match defaults {
        Ok(defaults) => {
            let all_steps = super::pages::step_tree_vm(
                &defaults.steps,
                &defaults.after_pr_steps,
                &session.skipped_steps,
            );
            let steps = crate::flags::skip_candidates(&defaults.steps, &session_flags);
            let after_pr = crate::flags::skip_candidates(&defaults.after_pr_steps, &session_flags);
            let mut tree = super::pages::step_tree_vm(&steps, &after_pr, &session.skipped_steps);
            tree.flags = super::pages::flag_toggle_rows(&defaults.flags, &session_flags);
            let options = all_steps
                .steps
                .iter()
                .map(|step| super::view::ConfigOptionVm {
                    value: step.id.clone(),
                    label: step.id.clone(),
                    selected: session.current_step.as_deref() == Some(step.id.as_str()),
                })
                .collect();
            (tree, options)
        }
        Err(_) => (
            super::view::StepTreeVm {
                steps: Vec::new(),
                empty: true,
                flags: Vec::new(),
            },
            Vec::new(),
        ),
    };
    let vm = SessionSettingsVm {
        id: id.to_string(),
        base_dir: session.base_dir.clone(),
        repo: session.repo.clone().unwrap_or_default(),
        config_select: RawHtml::new(super::pages::config_select_html(
            state,
            &session.base_dir,
            session.repo.as_deref(),
            session.config_path.as_deref(),
        )?),
        steps: RawHtml::new(state.templates.render("step-tree", &steps_vm)?),
        current_step: session.current_step.clone(),
        step_options,
        open,
    };
    state.templates.render("session-settings", &vm)
}

pub(crate) async fn editor(
    UiState(state): UiState,
    Path((id, kind)): Path<(String, String)>,
) -> Response {
    run(&state, "Editor", || {
        if kind == "publish" {
            let supports_trigger = state
                .application
                .reconcile_session(&id)
                .map_or(true, |session| {
                    crate::issue_publish::supports_trigger_cruise(&session)
                });
            let vm = PublishDialogVm {
                id: id.clone(),
                submit_url: format!("/webui/sessions/{id}/publish"),
                supports_trigger,
            };
            return Ok(html(state.templates.render("publish-dialog", &vm)?));
        }
        let (field, label, placeholder, submit_label, required) = match kind.as_str() {
            "tell" => (
                "instruction",
                "Tell the running session",
                "Enter an instruction...",
                "Send",
                true,
            ),
            "fix" => (
                "feedback",
                "Fix the plan",
                "Describe what to change in the plan...",
                "Submit fix",
                true,
            ),
            "ask" => (
                "question",
                "Ask about the plan",
                "Ask a question about the plan...",
                "Submit",
                true,
            ),
            other => {
                return Err(CruiseError::Other(format!("unknown editor '{other}'")));
            }
        };
        let vm = EditorVm {
            id: id.clone(),
            kind: kind.clone(),
            submit_url: format!("/webui/sessions/{id}/{kind}"),
            field: field.to_string(),
            label: label.to_string(),
            placeholder: placeholder.to_string(),
            submit_label: submit_label.to_string(),
            required,
        };
        Ok(html(state.templates.render("editor", &vm)?))
    })
}

pub(crate) async fn directories(UiState(state): UiState, Query(params): Params) -> Response {
    let params = Fields::from(params);
    // The picker input is named `baseDir` and includes itself in the request.
    let path = params
        .opt("path")
        .or_else(|| params.opt("baseDir"))
        .unwrap_or_default();
    // The input holds a partially typed path: list its parent directory and
    // keep the entries whose name starts with the typed leaf, as the React
    // `DirectoryPicker` did client-side.
    let (dir, prefix) = match path.rfind('/') {
        Some(index) => (&path[..=index], &path[index + 1..]),
        None => ("", path.as_str()),
    };
    fragment(&state, "Directories", || {
        let lowered = prefix.to_lowercase();
        let entries: Vec<_> = state
            .application
            .list_directory(dir)
            .into_iter()
            .filter(|entry| entry.name.to_lowercase().starts_with(&lowered))
            .collect();
        let vm = DirectorySuggestionsVm {
            empty: entries.is_empty(),
            entries,
        };
        state.templates.render("directory-suggestions", &vm)
    })
}

pub(crate) async fn directory_trust(UiState(state): UiState, Query(params): Params) -> Response {
    let params = Fields::from(params);
    fragment(&state, "Trust", || {
        if params.text("sourceMode") == "repo" {
            return Ok(String::new());
        }
        super::pages::directory_trust_card_html(&state, &params.text("baseDir"))
    })
}

pub(crate) async fn session_trust(UiState(state): UiState, Path(id): Path<String>) -> Response {
    fragment(&state, "Trust", || {
        partials::session_trust_band_html(&state, &id)
    })
}

/// Pressing the notice's button is the explicit consent `cruise trust` is.
pub(crate) async fn trust_directory(
    UiState(state): UiState,
    axum::extract::Form(pairs): Form,
) -> Response {
    let fields = Fields::from(pairs);
    run(&state, "Trust", || {
        let path = std::path::PathBuf::from(fields.text("path"));
        if !path.is_absolute() {
            return Err(CruiseError::Other(
                "trust requires an absolute directory path".to_string(),
            ));
        }
        crate::trust::add(&path)?;
        Ok(html(String::new()))
    })
}

pub(crate) async fn configs(UiState(state): UiState, Query(params): Params) -> Response {
    let params = Fields::from(params);
    fragment(&state, "Configs", || {
        super::pages::config_select_html(
            &state,
            &params.text("baseDir"),
            params.opt("repo").as_deref(),
            params.get("configPath"),
        )
    })
}

pub(crate) async fn new_steps(UiState(state): UiState, Query(params): Params) -> Response {
    let params = Fields::from(params);
    fragment(&state, "Steps", || {
        let repo = if params.get("sourceMode").is_some_and(|mode| mode != "repo") {
            None
        } else {
            params.opt("repo")
        };
        let config_path = super::dto::normalize_config_path(params.opt("configPath"));
        let (mut steps, force_exec) = super::pages::new_session_step_tree_html(
            &state,
            &params.text("baseDir"),
            config_path.as_deref(),
            repo.as_deref(),
            None,
            &crate::flags::FlagValues::new(),
        )?;
        let actions = super::pages::new_session_actions_html(
            &state,
            params.text("sourceMode") != "repo",
            force_exec,
        )?;
        steps.push_str(&partials::replace("new-session-actions", &actions));
        Ok(steps)
    })
}

pub(crate) async fn new_steps_for_flags(
    UiState(state): UiState,
    Query(params): Params,
) -> Response {
    let params = Fields::from(params);
    let flags = flag_values(&params).unwrap_or_default();
    let skipped = skipped_steps(&params);
    fragment(&state, "Steps", || {
        let repo = if params.get("sourceMode").is_some_and(|mode| mode != "repo") {
            None
        } else {
            params.opt("repo")
        };
        super::pages::step_tree_html(
            &state,
            &params.text("baseDir"),
            params.get("configPath"),
            repo.as_deref(),
            Some(&skipped),
            &flags,
        )
    })
}

pub(crate) async fn repos(UiState(state): UiState) -> Response {
    let repos = state
        .application
        .list_repositories()
        .await
        .unwrap_or_default();
    fragment(&state, "Repositories", || {
        state
            .templates
            .render("repo-options", &RepoOptionsVm { repos })
    })
}

pub(crate) async fn settings_modal(UiState(state): UiState) -> Response {
    fragment(&state, "Settings", || {
        let config = state.application.app_config()?;
        let effective = state.application.effective_app_config()?;
        state.templates.render(
            "settings-modal",
            &SettingsVm {
                run_all_parallelism: config.run_all_parallelism,
                effective_run_all_parallelism: effective.run_all_parallelism,
                run_all_auto_requeue_max_attempts: config.run_all_auto_requeue_max_attempts,
                error: None,
            },
        )
    })
}

pub(crate) async fn attachment_preview(Query(params): Params, request: Request) -> Response {
    let params = Fields::from(params);
    let Some(raw) = params.opt("path") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(path) = std::fs::canonicalize(&raw) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let root = std::fs::canonicalize(uploads_dir()).unwrap_or_else(|_| uploads_dir());
    if !path.starts_with(&root) {
        return StatusCode::FORBIDDEN.into_response();
    }
    match ServeFile::new(path).oneshot(request).await {
        Ok(response) => response.map(Body::new),
        Err(error) => {
            eprintln!("webui: attachment preview failed: {error}");
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

// --- action routes ---------------------------------------------------------

/// Steps the user unchecked.
///
/// The step tree posts one hidden `stepIds` per row and one `runSteps` value
/// per still-enabled row, because an unchecked checkbox submits nothing.
fn skipped_steps(fields: &Fields) -> Vec<String> {
    let ids = fields.all("stepIds");
    if ids.is_empty() {
        return fields.all("skippedSteps");
    }
    let enabled: std::collections::HashSet<String> = fields.all("runSteps").into_iter().collect();
    ids.into_iter().filter(|id| !enabled.contains(id)).collect()
}

/// `flag.NAME` fields submitted by the step tree. Empty values do not add map entries.
fn flag_values(fields: &Fields) -> Option<crate::flags::FlagValues> {
    let mut found = false;
    let mut values = crate::flags::FlagValues::new();
    for (key, value) in &fields.0 {
        let Some(name) = key.strip_prefix("flag.") else {
            continue;
        };
        found = true;
        match value.as_str() {
            "on" => {
                values.insert(name.to_string(), true);
            }
            "off" => {
                values.insert(name.to_string(), false);
            }
            _ => {}
        }
    }
    found.then_some(values)
}

fn plan_request(fields: &Fields) -> PlanRequest {
    PlanRequest {
        grill: fields.flag("grill"),
        no_interactive_planning: fields.flag("noInteractivePlanning"),
        interactive: Interactive::new(true),
        ..PlanRequest::default()
    }
}

/// Requested workspace mode, or `None` when the form omitted the field so the
/// session keeps the mode it was created with.
fn workspace_mode(value: Option<&str>) -> Option<WorkspaceMode> {
    value.map(|value| match value {
        "CurrentBranch" => WorkspaceMode::CurrentBranch,
        _ => WorkspaceMode::Worktree,
    })
}

fn new_session_request(fields: &Fields) -> NewSessionRequest {
    let source_mode = fields.text("sourceMode");
    let repo = if source_mode == "repo" {
        fields.opt("repo")
    } else {
        None
    };
    let base_dir = if repo.is_some() {
        PathBuf::new()
    } else {
        super::dto::expanded_path(std::path::Path::new(&fields.text("baseDir")))
    };
    let config_path =
        super::dto::normalize_config_path(fields.opt("configPath")).map(PathBuf::from);
    let attachments = fields
        .all("attachments")
        .iter()
        .map(|path| super::dto::expanded_path(std::path::Path::new(path)))
        .collect();
    NewSessionRequest {
        input: fields.text("input"),
        base_dir,
        config_path,
        config_yaml: None,
        repo,
        pr_number: (source_mode == "repo")
            .then(|| fields.text("pr_number").trim().parse::<u64>().ok())
            .flatten(),
        workspace_mode: workspace_mode(fields.get("workspaceMode")).unwrap_or_default(),
        allow_dirty_working_tree: false,
        attachments,
        skipped_steps: skipped_steps(fields),
        flags: flag_values(fields).unwrap_or_default(),
        context: None,
        ..NewSessionRequest::default()
    }
}

fn discard_uploads(request: &NewSessionRequest) {
    let root = uploads_dir();
    for path in &request.attachments {
        if path.starts_with(&root) {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub(crate) async fn create_session(
    UiState(state): UiState,
    axum::extract::Form(pairs): Form,
) -> Response {
    create_session_inner(&state, &Fields::from(pairs), true).await
}

pub(crate) async fn create_draft_session(
    UiState(state): UiState,
    axum::extract::Form(pairs): Form,
) -> Response {
    create_session_inner(&state, &Fields::from(pairs), false).await
}

async fn create_session_inner(state: &WebState, fields: &Fields, plan: bool) -> Response {
    if fields.text("sourceMode") == "repo" {
        let value = fields.text("pr_number");
        let value = value.trim();
        if !value.is_empty() && !value.parse::<u64>().is_ok_and(|number| number > 0) {
            return run(state, "Create session", || {
                Err(crate::error::CruiseError::Other(
                    "Pull request number must be a positive integer".to_string(),
                ))
            });
        }
    }
    if plan && fields.text("sourceMode") != "repo" && force_exec_selected(state, fields) {
        return start_exec_response(state, fields);
    }
    let request = new_session_request(fields);
    let application = state.application.clone();
    let blocking_request = request.clone();
    let session =
        tokio::task::spawn_blocking(move || application.create_session(blocking_request)).await;
    run(state, "Create session", || {
        let skip_planning = fields.flag("skipPlanning");
        let session = session.map_err(|error| CruiseError::Other(error.to_string()))??;
        discard_uploads(&request);
        let _ = state.application.clear_draft();
        let id = session.id.clone();
        if plan && session.pr_target.is_none() {
            let application = state.application.clone();
            let (sink, _log) = state.hub.sinks();
            if skip_planning {
                let id = id.clone();
                super::ops::spawn(async move { application.use_input_as_plan(&id, &*sink) });
            } else {
                let plan_request = plan_request(fields);
                let id = id.clone();
                super::ops::spawn(
                    async move { application.generate(&id, plan_request, sink).await },
                );
            }
        }
        let assumed = (plan && session.pr_target.is_none()).then_some(OperationKind::Generate);
        let main = super::pages::session_detail_html(state, &id, "info")?;
        let mut body = main;
        body.push_str(&partials::sidebar_list_partial(state, Some(&id))?);
        if assumed.is_some() {
            body.push_str(&partials::replace(
                &format!("session-header-{id}"),
                &partials::header_html(state, &id, assumed)?,
            ));
        }
        Ok(push_url(html(body), &format!("/sessions/{id}")))
    })
}

fn force_exec_selected(state: &WebState, fields: &Fields) -> bool {
    let config_path = super::dto::normalize_config_path(fields.opt("configPath"));
    state
        .application
        .new_session_config_defaults(
            FsPath::new(&fields.text("baseDir")),
            config_path.as_deref(),
            None,
        )
        .is_ok_and(|defaults| defaults.force_exec)
}

pub(crate) async fn create_exec_session(
    UiState(state): UiState,
    axum::extract::Form(pairs): Form,
) -> Response {
    start_exec_response(&state, &Fields::from(pairs))
}

fn start_exec_response(state: &WebState, fields: &Fields) -> Response {
    run(state, "Exec", || {
        if fields.text("sourceMode") == "repo" {
            return Err(CruiseError::Other(
                "Exec runs in a local working directory; choose the Directory source".to_string(),
            ));
        }
        if !fields.all("attachments").is_empty() {
            return Err(CruiseError::Other(
                "Exec does not accept image attachments; use Create draft to plan with images"
                    .to_string(),
            ));
        }
        let config_path = super::dto::normalize_config_path(fields.opt("configPath"));
        let request = ExecStartRequest::for_directory(
            FsPath::new(&fields.text("baseDir")),
            config_path.as_deref(),
            &fields.text("input"),
            flag_values(fields).unwrap_or_default(),
            skipped_steps(fields),
        )?;
        let (sink, log_sink) = state.hub.sinks();
        let id = state
            .application
            .start_exec(request, sink, Some(log_sink))?;
        let _ = state.application.clear_draft();
        let mut body = match super::pages::session_detail_html(state, &id, "log") {
            Ok(main) => main,
            Err(error) => {
                if state.application.read_session(&id).is_ok() {
                    return Err(error);
                }
                let mut main = super::pages::empty_state_html(state)?;
                main.push_str(&partials::sidebar_list_partial(state, None)?);
                return Ok(html(main));
            }
        };
        body.push_str(&partials::sidebar_list_partial(state, Some(&id))?);
        Ok(push_url(html(body), &format!("/sessions/{id}?tab=log")))
    })
}

pub(crate) async fn save_draft(
    UiState(state): UiState,
    axum::extract::Form(pairs): Form,
) -> Response {
    let fields = Fields::from(pairs);
    run(&state, "Save draft", || {
        let draft = crate::new_session_draft::NewSessionDraft {
            input: fields.text("input"),
            requested_config_path: fields.opt("configPath"),
            working_dir: fields.text("baseDir"),
            repo: fields.opt("repo"),
            skipped_steps: skipped_steps(&fields),
            updated_at: String::new(),
        };
        state.application.save_draft(&draft)?;
        Ok(html(partials::by_id("draft-status", "Draft saved")))
    })
}

pub(crate) async fn upload_attachments(
    UiState(state): UiState,
    mut multipart: Multipart,
) -> Response {
    let mut items: Vec<AttachmentVm> = Vec::new();
    let dir = uploads_dir();
    if let Err(error) = std::fs::create_dir_all(&dir) {
        return fail(
            &state,
            "Attachments",
            &CruiseError::Other(format!("cannot create upload directory: {error}")),
        );
    }
    while let Ok(Some(field)) = multipart.next_field().await {
        let field_name = field.name().map(ToString::to_string);
        let Some(name) = field.file_name().map(sanitize_file_name) else {
            // Text part: a hidden `attachments` input carrying an already
            // uploaded path. The list is swapped wholesale, so it has to be
            // re-emitted or the earlier uploads are dropped and orphaned.
            if field_name.as_deref() == Some("attachments")
                && let Ok(path) = field.text().await
                && !path.trim().is_empty()
            {
                items.push(attachment_vm(path));
            }
            continue;
        };
        if !crate::attachments::is_image_path(std::path::Path::new(&name)) {
            return fail(
                &state,
                "Attachments",
                &CruiseError::Other(format!("{name} is not a supported image")),
            );
        }
        let Ok(bytes) = field.bytes().await else {
            continue;
        };
        let target = dir.join(format!("{}-{name}", uuid::Uuid::new_v4()));
        if let Err(error) = std::fs::write(&target, &bytes) {
            return fail(
                &state,
                "Attachments",
                &CruiseError::Other(format!("cannot save {name}: {error}")),
            );
        }
        items.push(attachment_vm(target.to_string_lossy().into_owned()));
    }
    fragment(&state, "Attachments", || {
        state.templates.render(
            "attachment-list",
            &AttachmentListVm {
                empty: items.is_empty(),
                items,
            },
        )
    })
}

fn sanitize_file_name(name: &str) -> String {
    std::path::Path::new(name).file_name().map_or_else(
        || "upload".to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn attachment_vm(path: String) -> AttachmentVm {
    AttachmentVm {
        preview_url: format!("/webui/attachments/preview?path={}", encode_query(&path)),
        name: sanitize_file_name(&path),
        path,
    }
}

fn encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(char::from(HEX[usize::from(byte >> 4)]));
                out.push(char::from(HEX[usize::from(byte & 0x0f)]));
            }
        }
    }
    out
}

pub(crate) async fn approve(UiState(state): UiState, Path(id): Path<String>) -> Response {
    run(&state, "Approve", || {
        state.application.approve(&id)?;
        Ok(html(partials::header_and_row(&state, &id, None)?))
    })
}

pub(crate) async fn use_input_as_plan(UiState(state): UiState, Path(id): Path<String>) -> Response {
    run(&state, "Use input as plan", || {
        let application = state.application.clone();
        let (sink, _log) = state.hub.sinks();
        let spawn_id = id.clone();
        super::ops::spawn(async move { application.use_input_as_plan(&spawn_id, &*sink) });
        Ok(html(partials::header_and_row(
            &state,
            &id,
            Some(OperationKind::Generate),
        )?))
    })
}

pub(crate) async fn generate(
    UiState(state): UiState,
    Path(id): Path<String>,
    axum::extract::Form(pairs): Form,
) -> Response {
    let fields = Fields::from(pairs);
    run(&state, "Generate plan", || {
        let application = state.application.clone();
        let (sink, _log) = state.hub.sinks();
        let request = plan_request(&fields);
        let spawn_id = id.clone();
        super::ops::spawn(async move { application.generate(&spawn_id, request, sink).await });
        Ok(html(partials::header_and_row(
            &state,
            &id,
            Some(OperationKind::Generate),
        )?))
    })
}

pub(crate) async fn fix(
    UiState(state): UiState,
    Path(id): Path<String>,
    axum::extract::Form(pairs): Form,
) -> Response {
    let fields = Fields::from(pairs);
    run(&state, "Fix plan", || {
        let feedback = fields
            .opt("feedback")
            .ok_or_else(|| CruiseError::Other("feedback must not be empty".to_string()))?;
        let application = state.application.clone();
        let (sink, _log) = state.hub.sinks();
        let spawn_id = id.clone();
        super::ops::spawn(async move { application.fix(&spawn_id, feedback, None, sink).await });
        let mut body = partials::header_and_row(&state, &id, Some(OperationKind::Fix))?;
        body.push_str(&partials::clear(&format!("editor-{id}")));
        Ok(html(body))
    })
}

pub(crate) async fn tell(
    UiState(state): UiState,
    Path(id): Path<String>,
    axum::extract::Form(pairs): Form,
) -> Response {
    let fields = Fields::from(pairs);
    run(&state, "Tell", || {
        let instruction = fields.text("instruction");
        state
            .application
            .tell(&id, instruction, crate::instruction_inbox::Origin::WebUi)?;
        let mut body = partials::header_and_row(&state, &id, None)?;
        body.push_str(&partials::clear(&format!("editor-{id}")));
        Ok(html(body))
    })
}

pub(crate) async fn ask(
    UiState(state): UiState,
    Path(id): Path<String>,
    axum::extract::Form(pairs): Form,
) -> Response {
    let fields = Fields::from(pairs);
    run(&state, "Ask", || {
        let question = fields
            .opt("question")
            .ok_or_else(|| CruiseError::Other("question must not be empty".to_string()))?;
        let application = state.application.clone();
        let (sink, _log) = state.hub.sinks();
        let spawn_id = id.clone();
        super::ops::spawn(async move { application.ask(&spawn_id, question, None, sink).await });
        let mut body = partials::header_and_row(&state, &id, Some(OperationKind::Ask))?;
        body.push_str(&partials::clear(&format!("editor-{id}")));
        Ok(html(body))
    })
}

pub(crate) async fn verify(UiState(state): UiState, Path(id): Path<String>) -> Response {
    run(&state, "Verify", || {
        let application = state.application.clone();
        let (sink, _log) = state.hub.sinks();
        let spawn_id = id.clone();
        super::ops::spawn(async move { application.verify(&spawn_id, None, sink).await });
        Ok(html(partials::header_and_row(
            &state,
            &id,
            Some(OperationKind::Verify),
        )?))
    })
}

pub(crate) async fn run_session(
    UiState(state): UiState,
    Path(id): Path<String>,
    axum::extract::Form(pairs): Form,
) -> Response {
    let fields = Fields::from(pairs);
    start_run(&state, "Run", &id, &fields)
}

/// Fix the Quint model instead of the code. A running session switches by itself; a
/// stopped one is resumed, because the choice asks for the change now.
pub(crate) async fn fix_model(UiState(state): UiState, Path(id): Path<String>) -> Response {
    match state.application.fix_model(&id) {
        Ok(false) => start_run(&state, "Fix the model", &id, &Fields::from(Vec::new())),
        result => run(&state, "Fix the model", || {
            result?;
            Ok(html(partials::header_and_row(&state, &id, None)?))
        }),
    }
}

fn start_run(state: &WebState, label: &str, id: &str, fields: &Fields) -> Response {
    run(state, label, || {
        let application = state.application.clone();
        let (sink, log_sink) = state.hub.sinks();
        let request = RunRequest {
            workspace_mode: workspace_mode(fields.get("workspaceMode")),
            max_retries: None,
            ..RunRequest::default()
        };
        let spawn_id = id.to_owned();
        super::ops::spawn(async move {
            application
                .run_with_log_sink(&spawn_id, request, sink, Some(log_sink))
                .await
        });
        let mut body = partials::header_and_row(state, id, Some(OperationKind::Run))?;
        body.push_str(&partials::by_id(
            &format!("tab-panel-{id}"),
            &partials::log_tab_html(state, id, Some(OperationKind::Run))?,
        ));
        Ok(push_url(html(body), &format!("/sessions/{id}?tab=log")))
    })
}

pub(crate) async fn create_pr(UiState(state): UiState, Path(id): Path<String>) -> Response {
    run(&state, "Create PR", || {
        let application = state.application.clone();
        let (sink, log_sink) = state.hub.sinks();
        let spawn_id = id.clone();
        super::ops::spawn(async move {
            let terminal = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let seen = terminal.clone();
            let event_sink = sink.clone();
            let tracking_sink: std::sync::Arc<dyn crate::application::ApplicationEventSink> =
                std::sync::Arc::new(move |event: crate::application::ApplicationEvent| {
                    if matches!(
                        event,
                        crate::application::ApplicationEvent::RunFailed { .. }
                            | crate::application::ApplicationEvent::RunCancelled { .. }
                    ) {
                        seen.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    event_sink.send(event)
                });
            let result = application
                .create_pr(&spawn_id, None, tracking_sink, Some(log_sink))
                .await;
            if let Err(error) = &result
                && !terminal.load(std::sync::atomic::Ordering::SeqCst)
            {
                let _ = sink.send(crate::application::ApplicationEvent::RunFailed {
                    session_id: spawn_id,
                    error: error.to_string(),
                });
            }
            result
        });
        let mut body = partials::header_and_row(&state, &id, Some(OperationKind::CreatePr))?;
        body.push_str(&partials::by_id(
            &format!("tab-panel-{id}"),
            &partials::log_tab_html(&state, &id, Some(OperationKind::CreatePr))?,
        ));
        Ok(push_url(html(body), &format!("/sessions/{id}?tab=log")))
    })
}

pub(crate) async fn cancel(UiState(state): UiState, Path(id): Path<String>) -> Response {
    run(&state, "Cancel", || {
        let _ = state.application.cancel_session(&id);
        Ok(html(partials::header_and_row(&state, &id, None)?))
    })
}

pub(crate) async fn reset(UiState(state): UiState, Path(id): Path<String>) -> Response {
    run(&state, "Reset", || {
        state.application.reset_to_planned(&id)?;
        let mut body = partials::header_and_row(&state, &id, None)?;
        body.push_str(&partials::by_id(
            &format!("tab-panel-{id}"),
            &super::pages::tab_panel_html(&state, &id, "info")?,
        ));
        Ok(html(body))
    })
}

pub(crate) async fn stage_local(UiState(state): UiState, Path(id): Path<String>) -> Response {
    local_merge_response(&state, &id, crate::application::LocalMergeMode::Stage)
}

pub(crate) async fn merge_locally(UiState(state): UiState, Path(id): Path<String>) -> Response {
    local_merge_response(
        &state,
        &id,
        crate::application::LocalMergeMode::MergeAndCleanup,
    )
}

fn local_merge_response(
    state: &WebState,
    id: &str,
    mode: crate::application::LocalMergeMode,
) -> Response {
    use crate::application::LocalMergeOutcome;
    run(state, "Local merge", || {
        match state.application.local_merge(id, mode)? {
            LocalMergeOutcome::Merged => {
                let mut body = partials::toast(
                    state,
                    &ToastVm::new(ToastKind::Completed, "Merged locally", None),
                );
                body.push_str(&partials::by_id(
                    "main",
                    &super::pages::empty_state_html(state)?,
                ));
                body.push_str(&partials::sidebar_list_partial(state, None)?);
                Ok(push_url(html(body), "/"))
            }
            LocalMergeOutcome::Staged => {
                let mut body = partials::header_and_row(state, id, None)?;
                body.push_str(&partials::toast(
                    state,
                    &ToastVm::new(ToastKind::Completed, "Local merge staged", None),
                ));
                Ok(html(body))
            }
            LocalMergeOutcome::MergedCleanupFailed { error } => {
                let mut body = partials::header_and_row(state, id, None)?;
                body.push_str(&partials::toast(
                    state,
                    &ToastVm::new(
                        ToastKind::Failed,
                        "Merged locally, but cleanup failed",
                        Some(error.clone()),
                    ),
                ));
                Ok(html(body))
            }
        }
    })
}

fn settings_request(fields: &Fields) -> SessionSettingsRequest {
    let current_step_update = match fields.get("currentStep") {
        None | Some("__unchanged__") => CurrentStepUpdateDto::Unchanged,
        Some("__clear__") => CurrentStepUpdateDto::Clear,
        Some(name) => CurrentStepUpdateDto::Set(name.to_string()),
    };
    SessionSettingsRequest {
        // An empty value is the "Auto" sentinel and must reach the session
        // edit layer: dropping it reads as "no selection submitted", which
        // re-pins a builtin session to the builtin config.
        config_path: super::dto::normalize_config_path(
            fields.get("configPath").map(ToString::to_string),
        ),
        skipped_steps: skipped_steps(fields),
        current_step_update,
        flags: flag_values(fields),
    }
}

pub(crate) async fn update_settings(
    UiState(state): UiState,
    Path(id): Path<String>,
    axum::extract::Form(pairs): Form,
) -> Response {
    let fields = Fields::from(pairs);
    run(&state, "Save settings", || {
        state
            .application
            .update_settings(&id, settings_request(&fields))?;
        let mut body = partials::header_and_row(&state, &id, None)?;
        body.push_str(&partials::by_id(&format!("settings-{id}"), ""));
        Ok(html(body))
    })
}

pub(crate) async fn regenerate_settings(
    UiState(state): UiState,
    Path(id): Path<String>,
    axum::extract::Form(pairs): Form,
) -> Response {
    let fields = Fields::from(pairs);
    run(&state, "Save and regenerate", || {
        state
            .application
            .update_settings(&id, settings_request(&fields))?;
        let application = state.application.clone();
        let (sink, _log) = state.hub.sinks();
        let spawn_id = id.clone();
        super::ops::spawn(async move {
            application
                .replan(
                    &spawn_id,
                    PlanRequest {
                        interactive: Interactive::new(true),
                        ..PlanRequest::default()
                    },
                    sink,
                )
                .await
        });
        let mut body = partials::header_and_row(&state, &id, Some(OperationKind::Replan))?;
        body.push_str(&partials::by_id(&format!("settings-{id}"), ""));
        Ok(html(body))
    })
}

pub(crate) async fn ask_answer(
    UiState(state): UiState,
    Path(id): Path<String>,
    axum::extract::Form(pairs): Form,
) -> Response {
    let fields = Fields::from(pairs);
    run(&state, "Answer", || {
        let request_id = fields.text("requestId");
        state
            .application
            .respond_to_ask(&id, &request_id, fields.text("answer"))?;
        let mut body = partials::clear(&format!("ask-panel-{id}"));
        body.push_str(&partials::header_and_row(&state, &id, None)?);
        Ok(html(body))
    })
}

pub(crate) async fn option_answer(
    UiState(state): UiState,
    Path(id): Path<String>,
    axum::extract::Form(pairs): Form,
) -> Response {
    let fields = Fields::from(pairs);
    run(&state, "Option", || {
        let request_id = fields.text("requestId");
        state.application.respond_to_option(
            &id,
            &request_id,
            OptionResult {
                next_step: fields.opt("nextStep"),
                text_input: fields.opt("textInput"),
            },
        )?;
        Ok(html(partials::targeted(
            &format!("#dialog-{request_id}"),
            "delete",
            "",
        )))
    })
}

pub(crate) async fn publish(
    UiState(state): UiState,
    Path(id): Path<String>,
    axum::extract::Form(pairs): Form,
) -> Response {
    let fields = Fields::from(pairs);
    run(&state, "Publish issue", || {
        let issue = state
            .application
            .publish(&id, fields.flag("triggerCruise"))?;
        let mut body = partials::targeted(&format!("#dialog-publish-{id}"), "delete", "");
        body.push_str(&partials::toast(
            &state,
            &super::view::ToastVm::new(
                super::view::ToastKind::Completed,
                "Issue published",
                Some(issue.url.clone()),
            ),
        ));
        // Publishing deletes the session, so the detail pane has to go with
        // it; the publish form swaps nothing, hence the explicit partial.
        body.push_str(&partials::by_id(
            "main",
            &super::pages::empty_state_html(&state)?,
        ));
        body.push_str(&partials::sidebar_list_partial(&state, None)?);
        Ok(push_url(html(body), "/"))
    })
}

pub(crate) async fn merge_pr_preview(UiState(state): UiState, Path(id): Path<String>) -> Response {
    run(&state, "Merge PR", || {
        let status = state.application.inspect_pr_for_merge(&id)?;
        let vm = MergePrDialogVm {
            submit_url: format!("/webui/sessions/{id}/merge-pr"),
            id,
            can_merge: status.state == "OPEN",
            state: status.state,
            mergeable: status.mergeable,
            review_decision: status.review_decision,
            no_checks: status.checks.is_empty(),
            checks: status
                .checks
                .into_iter()
                .map(|check| MergeCheckVm {
                    name: check.name,
                    status: check.status,
                })
                .collect(),
        };
        Ok(html(state.templates.render("merge-pr-dialog", &vm)?))
    })
}

pub(crate) async fn merge_pr(
    UiState(state): UiState,
    Path(id): Path<String>,
    axum::extract::Form(pairs): Form,
) -> Response {
    let fields = Fields::from(pairs);
    run(&state, "Merge PR", || {
        let method = match fields.get("method") {
            Some("merge") => PrMergeMethod::Merge,
            Some("squash") => PrMergeMethod::Squash,
            Some("rebase") => PrMergeMethod::Rebase,
            _ => {
                return Err(CruiseError::Other(
                    "merge method must be merge, squash or rebase".to_string(),
                ));
            }
        };
        let outcome = state.application.merge_pr(&id, method)?;
        let mut body = partials::targeted(&format!("#dialog-merge-pr-{id}"), "delete", "");
        match outcome {
            MergePrOutcome::Cleaned => {
                body.push_str(&partials::toast(
                    &state,
                    &ToastVm::new(ToastKind::Completed, "PR merged", None),
                ));
                body.push_str(&partials::by_id(
                    "main",
                    &super::pages::empty_state_html(&state)?,
                ));
                body.push_str(&partials::sidebar_list_partial(&state, None)?);
                Ok(push_url(html(body), "/"))
            }
            MergePrOutcome::Pending => {
                body.push_str(&partials::toast(
                    &state,
                    &ToastVm::new(
                        ToastKind::Completed,
                        "Merge requested",
                        Some(
                            "PR is still open (for example in a merge queue); session kept"
                                .to_string(),
                        ),
                    ),
                ));
                body.push_str(&partials::header_and_row(&state, &id, None)?);
                Ok(html(body))
            }
        }
    })
}

pub(crate) async fn discard(UiState(state): UiState, Path(id): Path<String>) -> Response {
    run(&state, "Discard", || {
        state.application.discard_session(&id)?;
        remove_session_response(&state)
    })
}

pub(crate) async fn delete(UiState(state): UiState, Path(id): Path<String>) -> Response {
    run(&state, "Delete", || {
        state.application.delete_session(&id)?;
        remove_session_response(&state)
    })
}

fn remove_session_response(state: &WebState) -> Result<Response> {
    let mut body = super::pages::empty_state_html(state)?;
    body.push_str(&partials::sidebar_list_partial(state, None)?);
    Ok(push_url(html(body), "/"))
}

pub(crate) async fn start_run_all(
    UiState(state): UiState,
    axum::extract::Form(pairs): Form,
) -> Response {
    let fields = Fields::from(pairs);
    run(&state, "Run All", || {
        if state.application.runtime().batch_active() {
            return Err(CruiseError::Other("Run All is already active".to_string()));
        }
        let titles = state
            .application
            .run_all_candidates()
            .unwrap_or_default()
            .into_iter()
            .map(|session| (session.id.clone(), session.input_or_title().to_string()))
            .collect();
        state.run_all.start(titles);
        let sink: Arc<dyn crate::application::ApplicationEventSink> =
            Arc::new(super::events::RunAllSink {
                hub: Arc::clone(&state.hub),
                state: Arc::clone(&state.run_all),
            });
        let log_sink: Arc<dyn crate::application::LogSink> =
            Arc::new(super::events::RunAllLogSink {
                hub: Arc::clone(&state.hub),
                state: Arc::clone(&state.run_all),
            });
        let application = state.application.clone();
        let requested = fields
            .opt("parallelism")
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value >= 1);
        let config_application = application.clone();
        let provider = move || -> Result<usize> {
            requested.map_or_else(
                || {
                    Ok(config_application
                        .runtime_config()?
                        .with_env_overrides()?
                        .run_all_parallelism)
                },
                Ok,
            )
        };
        let failure_sink = Arc::clone(&sink);
        tokio::spawn(async move {
            if let Err(error) = application
                .run_all_with_parallelism_provider(provider, None, sink, Some(log_sink))
                .await
                && !matches!(error, CruiseError::Interrupted)
            {
                let _ = failure_sink.send(crate::application::ApplicationEvent::BatchFailed {
                    error: error.to_string(),
                });
            }
        });
        let vm = super::pages::run_all_vm(&state);
        let mut body = state.templates.render("run-all", &vm)?;
        body.push_str(&partials::sidebar_list_partial(&state, None)?);
        Ok(push_url(html(body), "/run-all"))
    })
}

pub(crate) async fn cancel_run_all(UiState(state): UiState) -> Response {
    run(&state, "Cancel Run All", || {
        let _ = state.application.cancel_run_all();
        let vm = super::pages::run_all_vm(&state);
        Ok(html(partials::by_id(
            "run-all-progress",
            &state.templates.render("run-all-progress", &vm)?,
        )))
    })
}

pub(crate) async fn clean(UiState(state): UiState) -> Response {
    let application = state.application.clone();
    let report = tokio::task::spawn_blocking(move || application.clean()).await;
    run(&state, "Clean", || {
        let report = report
            .map_err(|error| CruiseError::Other(error.to_string()))?
            .map_err(|error| CruiseError::Other(error.to_string()))?;
        let mut body = partials::by_id(
            "clean-message",
            &super::templates::escape_html(&format!(
                "{} deleted (no-PR: {}, skipped: {})",
                report.deleted, report.no_pr_deleted, report.skipped
            )),
        );
        body.push_str(&partials::sidebar_list_partial(&state, None)?);
        Ok(html(body))
    })
}

pub(crate) async fn save_settings(
    UiState(state): UiState,
    axum::extract::Form(pairs): Form,
) -> Response {
    let fields = Fields::from(pairs);
    run(&state, "Settings", || {
        let parallelism = fields
            .opt("runAllParallelism")
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value >= 1)
            .ok_or_else(|| CruiseError::Other("Must be at least 1".to_string()))?;
        let auto_requeue = fields
            .opt("runAllAutoRequeueMaxAttempts")
            .and_then(|value| value.parse::<u32>().ok())
            .ok_or_else(|| CruiseError::Other("Must be a non-negative integer".to_string()))?;
        let mut config = state.application.app_config()?;
        config.run_all_parallelism = parallelism;
        config.run_all_auto_requeue_max_attempts = auto_requeue;
        state.application.save_app_config(&config)?;
        Ok(html(partials::by_id("dialogs", "")))
    })
}

#[cfg(test)]
mod tests {
    use super::{Fields, encode_query};

    #[tokio::test]
    async fn settings_reads_effective_parallelism_but_saves_raw_configuration() {
        use crate::app_config::AppConfig;
        use crate::application::CruiseApplication;
        use crate::session::SessionManager;
        use crate::test_support::{EnvGuard, lock_process};
        use crate::webui::{UiState, WebState, assets::Assets};
        use axum::extract::Form;

        // Follow the WebUI router harness: isolate XDG configuration and hold the
        // process-wide environment lock for the lifetime of the guards.
        let _lock = lock_process();
        let dir = tempfile::tempdir().unwrap_or_else(|error| panic!("tempdir: {error}"));
        let _xdg = EnvGuard::set("XDG_CONFIG_HOME", dir.path().as_os_str());
        let config_path =
            AppConfig::config_path().unwrap_or_else(|error| panic!("config path: {error}"));
        std::fs::create_dir_all(
            config_path
                .parent()
                .unwrap_or_else(|| panic!("config parent")),
        )
        .unwrap_or_else(|error| panic!("config dir: {error}"));
        std::fs::write(
            &config_path,
            r#"{"runAllParallelism":2,"model":"stored-model"}"#,
        )
        .unwrap_or_else(|error| panic!("write config: {error}"));
        let _parallelism = EnvGuard::set("CRUISE_RUN_ALL_PARALLELISM", "4");
        let _model = EnvGuard::set("CRUISE_MODEL", "environment-model");
        let root = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/webui"));
        let assets = Assets {
            templates_dir: root.join("templates"),
            static_dir: root.join("static"),
            dev_mode: true,
        };
        let application = CruiseApplication::new(SessionManager::new(dir.path().to_path_buf()));
        let state = WebState::new(application, &assets)
            .unwrap_or_else(|error| panic!("web state: {error}"));

        let response = super::settings_modal(UiState(state.clone())).await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap_or_else(|error| panic!("body: {error}"));
        let body =
            String::from_utf8(body.to_vec()).unwrap_or_else(|error| panic!("UTF-8: {error}"));
        assert!(body.contains("value=\"2\""), "{body}");
        assert!(body.contains("Effective Run All parallelism: 4"), "{body}");

        let response = super::save_settings(
            UiState(state.clone()),
            Form(vec![
                ("runAllParallelism".into(), "2".into()),
                ("runAllAutoRequeueMaxAttempts".into(), "0".into()),
            ]),
        )
        .await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert_eq!(
            state
                .application
                .app_config()
                .unwrap_or_else(|error| panic!("{error}"))
                .run_all_parallelism,
            2
        );
        assert_eq!(
            state
                .application
                .effective_app_config()
                .unwrap_or_else(|error| panic!("{error}"))
                .run_all_parallelism,
            4
        );

        let response = super::save_settings(
            UiState(state.clone()),
            Form(vec![
                ("runAllParallelism".into(), "3".into()),
                ("runAllAutoRequeueMaxAttempts".into(), "0".into()),
            ]),
        )
        .await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let raw: serde_json::Value = serde_json::from_slice(
            &std::fs::read(&config_path).unwrap_or_else(|error| panic!("read config: {error}")),
        )
        .unwrap_or_else(|error| panic!("parse config: {error}"));
        assert_eq!(raw["runAllParallelism"], 3);
        assert_eq!(raw["model"], "stored-model");

        let response = super::settings_modal(UiState(state)).await;
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap_or_else(|error| panic!("body: {error}"));
        let body =
            String::from_utf8(body.to_vec()).unwrap_or_else(|error| panic!("UTF-8: {error}"));
        assert!(body.contains("value=\"3\""), "{body}");
        assert!(body.contains("Effective Run All parallelism: 4"), "{body}");
    }

    #[test]
    fn new_session_request_maps_pr_number() {
        let fields = Fields::from(vec![
            ("sourceMode".into(), "repo".into()),
            ("repo".into(), "acme/cruise".into()),
            ("pr_number".into(), "12".into()),
        ]);
        let request = serde_json::to_value(super::new_session_request(&fields))
            .unwrap_or_else(|error| panic!("{error}"));
        let request = request.get("Ok").unwrap_or(&request);
        assert_eq!(
            request.get("prNumber"),
            Some(&serde_json::json!(12)),
            "{request}"
        );
    }

    #[test]
    fn fields_reads_flags_and_repeated_values() {
        let fields = Fields::from(vec![
            ("skippedSteps".to_string(), "a".to_string()),
            ("skippedSteps".to_string(), "b".to_string()),
            ("grill".to_string(), "on".to_string()),
            ("repo".to_string(), "  ".to_string()),
        ]);
        assert_eq!(fields.all("skippedSteps"), vec!["a", "b"]);
        assert!(fields.flag("grill"));
        assert!(!fields.flag("missing"));
        assert_eq!(fields.opt("repo"), None);
    }

    #[test]
    fn web_ui_flag_requests_preserve_partial_values_and_omissions() {
        let fields = Fields::from(vec![
            ("flag.e2e".to_string(), "on".to_string()),
            ("flag.formal_methods".to_string(), "off".to_string()),
            ("flag.refactor".to_string(), String::new()),
        ]);
        let request = super::new_session_request(&fields);
        assert_eq!(request.flags.get("e2e"), Some(&true));
        assert_eq!(request.flags.get("formal_methods"), Some(&false));
        assert!(!request.flags.contains_key("refactor"));
        assert!(!request.flags.contains_key("tdd"));

        let partial_settings = super::settings_request(&fields);
        assert_eq!(
            partial_settings
                .flags
                .as_ref()
                .and_then(|flags| flags.get("e2e")),
            Some(&true)
        );
        assert_eq!(
            partial_settings
                .flags
                .as_ref()
                .map(std::collections::BTreeMap::len),
            Some(2)
        );

        let no_flags = super::new_session_request(&Fields::default());
        assert!(no_flags.flags.is_empty());

        let omitted_settings = super::settings_request(&Fields::default());
        assert!(omitted_settings.flags.is_none());
    }

    #[test]
    fn encode_query_percent_encodes_path_separators() {
        assert_eq!(encode_query("/tmp/a b.png"), "%2Ftmp%2Fa%20b.png");
    }

    #[test]
    fn flag_rerender_fields_distinguish_explicit_skips_from_all_checked() {
        let fields = Fields::from(vec![
            ("stepIds".to_string(), "always".to_string()),
            ("stepIds".to_string(), "browser".to_string()),
            ("runSteps".to_string(), "browser".to_string()),
            ("flag.e2e".to_string(), "on".to_string()),
        ]);
        assert_eq!(super::skipped_steps(&fields), ["always"]);
        assert_eq!(
            super::flag_values(&fields).and_then(|flags| flags.get("e2e").copied()),
            Some(true)
        );

        let all_checked = Fields::from(vec![
            ("stepIds".to_string(), "always".to_string()),
            ("stepIds".to_string(), "browser".to_string()),
            ("runSteps".to_string(), "always".to_string()),
            ("runSteps".to_string(), "browser".to_string()),
        ]);
        assert!(all_checked.get("stepIds").is_some());
        assert_eq!(super::skipped_steps(&all_checked), Vec::<String>::new());
        assert!(Fields::default().get("stepIds").is_none());
    }
}
