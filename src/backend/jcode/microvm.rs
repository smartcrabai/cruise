//! Host side of the experimental jcode execution boundary. The worker is an
//! internal command selected by the caller, never by workflow settings.
//!
//! The same private mode also runs a prompt without any tool of jcode's own,
//! for text that a guest wrote once no guest is left.

use super::StreamChunk;
use super::{
    JCODE_CHECK_UPDATES_ENV, JCODE_CONFIG_FILE, JCODE_DISABLED_TOOLS_ENV, JCODE_MODEL_ENV,
    JCODE_PROVIDER_ENV, JcodeRunnerConfig, MaterializedExternalCredential, NO_TELEMETRY_ENV,
    SessionHome, claim_session_home, copy_private_model_catalog_caches, credential_sync,
    ensure_private_alias_root, ensure_private_dir, finish_session_home,
    materialize_external_credential, permission_disabled_tools, routed_model_arg, set_private_file,
    sha256_hex, short_home_alias_root, source_app_config_dir,
};
use crate::error::{CruiseError, Result};
use crate::microvm::host_release::HostRelease;
use crate::microvm::records::RECORDS_ENV;
use crate::step_workspace::{EndAttempt, GuestPrompt};
use std::collections::{BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::SyncSender;
use std::{fs, io};

mod prompt;
mod tool_calls;
pub(super) use tool_calls::ToolCalls;

const BASE_TOOLS: &str = "bash,read,write,edit,apply_patch,agentgrep,batch,todo";
// v1.11.7 auth::router_transfer::env_file_names: fixed files and catalog profiles.
const BUILT_IN_PROVIDER_FILES: &[&str] = &[
    "302ai.env",
    "alibaba-coding-plan.env",
    "anthropic.env",
    "azure-openai.env",
    "baseten.env",
    "bedrock.env",
    "belvedir.env",
    "celeris.env",
    "cerebras.env",
    "chutes.env",
    "comtegra.env",
    "conifer.env",
    "cortecs.env",
    "cursor.env",
    "deepinfra.env",
    "deepseek.env",
    "fireworks.env",
    "firmware.env",
    "fpt.env",
    "gemini.env",
    "groq.env",
    "huggingface.env",
    "jcode-subscription.env",
    "kimi.env",
    "lmstudio.env",
    "meta-muse.env",
    "minimax.env",
    "mistral.env",
    "moonshotai.env",
    "muse-subscription.env",
    "nebius.env",
    "novita.env",
    "nvidia-nim.env",
    "ollama.env",
    "openai-compatible.env",
    "openai.env",
    "opencode-go.env",
    "opencode.env",
    "openrouter.env",
    "orcarouter.env",
    "perplexity.env",
    "scaleway.env",
    "stackit.env",
    "togetherai.env",
    "venice.env",
    "xai.env",
    "xiaomi-mimo.env",
    "yolo-auto.env",
    "zai.env",
];
const PROVIDER_IMPORTS_FILE: &str = ".cruise-provider-credentials.json";
const EXTERNAL_IMPORTS_FILE: &str = ".cruise-external-credentials.json";
const OAUTH_IMPORTS_FILE: &str = ".cruise-oauth-credentials.json";
const HOOKS: &[&str] = &[
    "JCODE_HOOK_PRE_TOOL",
    "JCODE_HOOK_PRE_TOOL_TRANSFORM",
    "JCODE_HOOK_POST_TOOL",
    "JCODE_HOOK_POST_TOOL_FEEDBACK",
    "JCODE_HOOK_SESSION_START",
    "JCODE_HOOK_SESSION_END",
    "JCODE_HOOK_TURN_START",
    "JCODE_HOOK_TURN_END",
];

/// Every tool of the pinned jcode that this mode ever offers, for a prompt that
/// may use none of them.
const NO_TOOLS: &[&str] = &[
    "bash",
    "read",
    "write",
    "edit",
    "apply_patch",
    "agentgrep",
    "batch",
    "todo",
];

pub(super) struct Guest {
    pub(super) release: HostRelease,
    /// The bridge invocation that jcode runs as its worker. Nothing secret may
    /// go into it: it is visible in the process table and in tool errors.
    pub(super) worker_command: String,
    pub(super) workdir: String,
    /// What the prompt says about the guest's workspace. Without it the model
    /// gets no tool of jcode's own.
    pub(super) base: Option<Base>,
    /// Ends the attempt's work in the guest.
    pub(super) end: Option<EndAttempt>,
}

pub(super) struct Base {
    pub(super) commit: String,
    pub(super) branch: String,
}

impl Guest {
    /// Run the tools in a launch's guest.
    pub(super) fn attached(prompt: GuestPrompt) -> Self {
        Self {
            release: prompt.release,
            worker_command: prompt.worker_command,
            workdir: prompt.workdir,
            base: Some(Base {
                commit: prompt.base_commit,
                branch: prompt.branch,
            }),
            end: Some(prompt.end),
        }
    }

    /// Run the model with only the request's own tools. The worker always
    /// fails, so even a workspace tool that jcode did not refuse could not act.
    pub(super) fn without_tools(release: HostRelease) -> Self {
        Self {
            release,
            worker_command: "false".into(),
            workdir: "/nonexistent".into(),
            base: None,
            end: None,
        }
    }

    fn denied_tools(&self, config: &JcodeRunnerConfig) -> &'static [&'static str] {
        if self.base.is_some() {
            permission_disabled_tools(config.permission)
        } else {
            NO_TOOLS
        }
    }

    /// Finish an attempt with `result`. The original prompt must not be sent
    /// again after one that may have changed the guest, or whose commands may
    /// still run there.
    pub(super) fn finish(
        &mut self,
        result: std::result::Result<StreamChunk, String>,
        tx: &SyncSender<StreamChunk>,
    ) -> std::result::Result<StreamChunk, String> {
        let Some(end) = self.end.take() else {
            return result;
        };
        let ended = end();
        let done = matches!(result, Ok(StreamChunk::Done(_)));
        if ended.is_err() || (!done && ended == Ok(true)) {
            let _ = tx.send(StreamChunk::RetryBarrier);
        }
        match (result, ended) {
            (result, Ok(_)) => result,
            (Ok(_), Err(error)) => Err(error),
            (Err(message), Err(error)) => Err(format!("{message}; {error}")),
        }
    }
}

pub(super) fn prepare_prompt(
    config: &mut JcodeRunnerConfig,
    prompt: &str,
    guest: &Guest,
) -> Result<String> {
    // The record names a host session and home. Continuing it would bring host
    // tool output into this mode, and ignoring it could replay the prompt.
    if config.conversation.is_some() {
        return Err(CruiseError::InvalidStepConfig(
            "a workflow step's saved jcode conversation is not supported in MicroVM mode".into(),
        ));
    }
    if !config.mcp_servers.is_empty() {
        return Err(CruiseError::InvalidStepConfig(
            "workflow mcp_servers are not supported in MicroVM mode".into(),
        ));
    }
    if !guest.denied_tools(config).contains(&"bash") && !config.tool_policy.shell_rules.is_empty() {
        return Err(CruiseError::InvalidStepConfig(
            "shell rules are not supported when Bash is enabled in MicroVM mode".into(),
        ));
    }
    if !guest.release.path().is_absolute()
        || guest.worker_command.trim().is_empty()
        || !Path::new(&guest.workdir).is_absolute()
    {
        return Err(CruiseError::InvalidStepConfig(
            "MicroVM mode requires an absolute path to the pinned host binary, a nonempty worker command, and an absolute guest workdir".into(),
        ));
    }
    let release = guest.release.verify().map_err(CruiseError::Other)?;
    config.binary = Some(release.path().to_path_buf());
    let repo = config.cwd.as_deref().ok_or_else(|| {
        CruiseError::InvalidStepConfig(
            "MicroVM mode requires a repository working directory".into(),
        )
    })?;
    config.env.clear();
    config.subagent_model = None;
    config.subagent_provider = None;
    let Some(base) = &guest.base else {
        return Ok(prompt.to_owned());
    };
    prompt::guest_prompt(repo, &base.commit, &guest.workdir, &base.branch, prompt)
}

pub(super) struct StagedHostRelease(PathBuf);

impl StagedHostRelease {
    pub(super) fn new(
        release: &HostRelease,
        storage_root: &Path,
    ) -> std::result::Result<(Self, PathBuf), String> {
        // This validated root is outside the repository. The release is a
        // sibling of the private SDK home, not part of its retained state.
        let stage = storage_root.join(format!("host-{}", uuid::Uuid::new_v4().simple()));
        let stage_error = |error| format!("cannot stage MicroVM host jcode release: {error}");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&stage)
            .map_err(stage_error)?;
        let staged = Self(stage);
        let binary = release.copy_into(&staged.0)?.path().to_path_buf();
        Ok((staged, binary))
    }

    /// The bridge's records for this attempt, removed with the release.
    pub(super) fn records(&self) -> PathBuf {
        self.0.join("bridge-records.jsonl")
    }
}

/// A finished turn succeeds only if the bridge saw every workspace tool the SDK
/// reported, and the guest confirmed that all of their processes stopped.
pub(super) fn check_tool_calls(
    config: &JcodeRunnerConfig,
    guest: &Guest,
    calls: &ToolCalls,
    records: &Path,
) -> std::result::Result<(), String> {
    let records = crate::microvm::records::read(records)
        .map_err(|error| format!("could not read the MicroVM bridge records: {error}"))?;
    calls.check(&records, guest.denied_tools(config))
}

/// See [`ToolCalls::observe`].
pub(super) fn observe_tool_call(
    config: &JcodeRunnerConfig,
    guest: &Guest,
    calls: &mut ToolCalls,
    event: &jcode_sdk::ApiEvent,
) -> std::result::Result<(), String> {
    calls.observe(event, guest.denied_tools(config))
}

impl Drop for StagedHostRelease {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!(
                "cruise: warning: could not remove staged MicroVM host jcode release: {error}"
            );
        }
    }
}

pub(super) fn storage_root(
    source_home: &Path,
    source_cwd: &Path,
) -> std::result::Result<PathBuf, String> {
    storage_root_at(source_home, source_cwd, &short_home_alias_root())
}

fn storage_root_at(
    source_home: &Path,
    source_cwd: &Path,
    root: &Path,
) -> std::result::Result<PathBuf, String> {
    let identity = canonicalize_missing(source_home).map_err(|error| error.to_string())?;
    let candidate = root.join(format!(
        "vm-{}",
        &sha256_hex(identity.as_os_str().as_encoded_bytes())[..12]
    ));
    let top = git_toplevel(source_cwd, &["rev-parse", "--show-toplevel"])?;
    if canonicalize_missing(&candidate)
        .map_err(|error| error.to_string())?
        .starts_with(top)
    {
        return Err("MicroVM storage must be outside the source Git repository".into());
    }
    ensure_private_alias_root(root).map_err(|error| error.to_string())?;
    Ok(candidate)
}

fn git_toplevel(cwd: &Path, args: &[&str]) -> std::result::Result<PathBuf, String> {
    let output = crate::trusted_git::git_output(cwd, args).map_err(|error| error.to_string())?;
    let path = Path::new(OsStr::from_bytes(
        output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout),
    ));
    fs::canonicalize(cwd.join(path)).map_err(|error| error.to_string())
}

fn canonicalize_missing(path: &Path) -> io::Result<PathBuf> {
    match fs::canonicalize(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let Some((parent, tail)) = path.parent().zip(path.components().next_back()) else {
                return Err(error);
            };
            let mut resolved = canonicalize_missing(if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            })?;
            match tail {
                Component::Normal(name) => resolved.push(name),
                Component::ParentDir => {
                    resolved.pop();
                }
                _ => return Err(error),
            }
            match fs::canonicalize(&resolved) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(resolved),
                result => result,
            }
        }
        result => result,
    }
}

pub(super) fn prepare_home(
    source_home: PathBuf,
    storage_root: PathBuf,
    session_key: &str,
    config: &mut JcodeRunnerConfig,
) -> std::result::Result<(SessionHome, String), String> {
    let mut home = claim_session_home(
        source_home,
        storage_root,
        session_key,
        config.resume_session_id.as_deref(),
    )
    .map_err(|error| error.to_string())?;
    let prepared = (|| {
        let cwd = home.storage_home.join("cwd");
        if config.resume_session_id.is_some() && !home.resume_session_found {
            return Err("no saved MicroVM jcode session was found".into());
        }
        if home.fresh {
            ensure_private_dir(&cwd).map_err(|error| error.to_string())?;
            crate::trusted_git::git_output(&cwd, &["init", "--quiet", "--template="])
                .map_err(|error| error.to_string())?;
        }
        if !fs::symlink_metadata(&cwd)
            .map_err(|error| error.to_string())?
            .is_dir()
        {
            return Err("MicroVM jcode working directory is not a real directory".into());
        }
        let mut entries = fs::read_dir(&cwd).map_err(|error| error.to_string())?;
        let first = entries
            .next()
            .transpose()
            .map_err(|error| error.to_string())?;
        let extra = entries
            .try_fold(false, |_, entry| entry.map(|_| true))
            .map_err(|error| error.to_string())?;
        let invalid_repo = "MicroVM jcode working directory is not an empty Git repository";
        if extra
            || !first.is_some_and(|entry| {
                entry.file_name() == ".git" && entry.file_type().is_ok_and(|kind| kind.is_dir())
            })
        {
            return Err(invalid_repo.into());
        }
        if !home.fresh {
            let expected = fs::canonicalize(&cwd).map_err(|_| invalid_repo)?;
            let top = git_toplevel(&cwd, &["--git-dir=.git", "rev-parse", "--show-toplevel"])
                .map_err(|_| invalid_repo)?;
            if top != expected {
                return Err(invalid_repo.into());
            }
            if let Some(id) = config.resume_session_id.as_deref() {
                validate_saved_working_dir(&home.storage_home, id, &expected)?;
            }
            credential_sync::reclaim_rotated_credentials(&home.source_home, &home.storage_home)
                .map_err(|error| error.to_string())?;
        }
        let trusted_sources = stage_credentials(&home)?;
        fs::write(home.storage_home.join("mcp.json"), b"{\"mcpServers\":{}}\n")
            .map_err(|error| error.to_string())?;
        config.cwd = Some(cwd);
        // Do not rename a path recorded by jcode as the session's working_dir.
        home.expected_home = Some(home.storage_home.clone());
        Ok(trusted_sources)
    })();
    if prepared.is_err() && home.fresh {
        let _ = finish_session_home(&mut home, None, false);
    }
    prepared.map(|trusted_sources| (home, trusted_sources))
}

fn validate_saved_working_dir(
    home: &Path,
    id: &str,
    cwd: &Path,
) -> std::result::Result<(), String> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err("invalid MicroVM jcode session filename".into());
    }
    let sessions = home.join("sessions");
    let record = sessions.join(format!("{id}.json"));
    let invalid_record = "MicroVM saved jcode session has missing or invalid working_dir";
    if !fs::symlink_metadata(sessions).is_ok_and(|metadata| metadata.is_dir())
        || !fs::symlink_metadata(&record).is_ok_and(|metadata| metadata.is_file())
    {
        return Err(invalid_record.into());
    }
    let bytes = fs::read(record).map_err(|_| invalid_record)?;
    let record: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| invalid_record)?;
    if !working_dir_matches(record["working_dir"].as_str(), cwd) {
        return Err(invalid_record.into());
    }
    Ok(())
}

pub(super) fn working_dir_matches(reported: Option<&str>, cwd: &Path) -> bool {
    reported.map(Path::new).is_some_and(|path| {
        path.is_absolute()
            && path
                .canonicalize()
                .is_ok_and(|path| cwd.canonicalize().is_ok_and(|cwd| path == cwd))
    })
}

fn stage_credentials(home: &SessionHome) -> std::result::Result<String, String> {
    // The SDK also inherits the unfiltered config. Stage outside the live home
    // and move only credentials and the provider subset into the runtime.
    let stage = home
        .storage_root
        .join(uuid::Uuid::new_v4().simple().to_string());
    let credentials = &home.storage_home;
    ensure_private_dir(&stage).map_err(|error| error.to_string())?;
    let result = (|| {
        let linked = jcode_sdk::inherit_credentials(&home.source_home, &stage)
            .map_err(|error| error.to_string())?;
        let raw_config = match fs::read_to_string(stage.join(JCODE_CONFIG_FILE)) {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error.to_string()),
        };
        let mut providers = toml::from_str::<toml::Table>(&raw_config).map_err(|_| {
            "invalid TOML in the source jcode config.toml for MicroVM mode".to_owned()
        })?;
        let trusted_paths = match providers
            .remove("auth")
            .and_then(|mut auth| auth.as_table_mut()?.remove("trusted_external_source_paths"))
        {
            Some(toml::Value::Array(paths)) => paths,
            _ => Vec::new(),
        };
        providers.retain(|key, _| matches!(key, "provider" | "providers"));
        // The SDK scans the platform directory regardless of JCODE_HOME.
        // Use the pinned runtime's effective app-config directory instead.
        let app_config = Path::new("config/jcode");
        reconcile_oauth_imports(credentials, &stage, &linked).map_err(|error| error.to_string())?;
        for path in linked.iter().filter(|path| {
            *path != Path::new(JCODE_CONFIG_FILE)
                && !path.starts_with(app_config)
                && !path.starts_with("external")
        }) {
            let dest = credentials.join(path);
            if let Some(parent) = dest.parent() {
                ensure_private_dir(parent).map_err(|error| error.to_string())?;
            }
            fs::rename(stage.join(path), dest).map_err(|error| error.to_string())?;
        }
        let config = credentials.join(JCODE_CONFIG_FILE);
        fs::write(&config, providers.to_string()).map_err(|error| error.to_string())?;
        set_private_file(&config).map_err(|error| error.to_string())?;
        reconcile_provider_credentials(home, &stage, &providers)
            .map_err(|error| error.to_string())?;
        copy_private_model_catalog_caches(&home.source_home, credentials)
            .map_err(|error| error.to_string())?;
        let external = reconcile_external_credentials(credentials, &stage, &linked)
            .map_err(|error| error.to_string())?;
        Ok(remap_external_trust(&trusted_paths, &external))
    })();
    let removed = fs::remove_dir_all(&stage).map_err(|error| error.to_string());
    result.and_then(|trust| removed.map(|()| trust))
}

fn read_imports<T: Ord + serde::de::DeserializeOwned>(manifest: &Path) -> io::Result<BTreeSet<T>> {
    match fs::read(manifest) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(error) => Err(error),
    }
}

fn publish_imports(
    home: &Path,
    stage: &Path,
    name: &str,
    imports: &impl serde::Serialize,
) -> io::Result<()> {
    let staged_manifest = stage.join(name);
    fs::write(&staged_manifest, serde_json::to_vec(imports)?)?;
    set_private_file(&staged_manifest)?;
    fs::rename(staged_manifest, home.join(name))
}

fn reconcile_oauth_imports(home: &Path, stage: &Path, linked: &[PathBuf]) -> io::Result<()> {
    use credential_sync::OAuthStore::{Anthropic, OpenAi};

    let previous: BTreeSet<String> = read_imports(&home.join(OAUTH_IMPORTS_FILE))?;
    let mut current = BTreeSet::new();
    for name in [
        Anthropic.file_name(),
        OpenAi.file_name(),
        "antigravity_oauth.json",
        "gemini_oauth.json",
        "google_oauth.json",
        "google_credentials.json",
    ] {
        if linked.iter().any(|path| path == Path::new(name)) {
            current.insert(name);
        } else if previous.contains(name) {
            // remove_file unlinks the entry itself, including dangling links.
            match fs::remove_file(home.join(name)) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    // Record ownership before publishing the current imports.
    publish_imports(home, stage, OAUTH_IMPORTS_FILE, &current)
}

fn reconcile_external_credentials(
    home: &Path,
    stage: &Path,
    linked: &[PathBuf],
) -> io::Result<Vec<MaterializedExternalCredential>> {
    let previous: BTreeSet<PathBuf> = read_imports(&home.join(EXTERNAL_IMPORTS_FILE))?;
    let current: BTreeSet<&PathBuf> = linked
        .iter()
        .filter(|path| path.starts_with("external"))
        .collect();
    for path in previous.iter().chain(current.iter().copied()) {
        if !path
            .as_os_str()
            .as_bytes()
            .strip_prefix(b"external/")
            .is_some_and(|suffix| {
                suffix
                    .split(|&byte| byte == b'/')
                    .all(|part| !matches!(part, b"" | b"." | b".."))
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid MicroVM external credential import path",
            ));
        }
    }

    let mut copies = Vec::new();
    for &path in &current {
        check_external_parents(home, path, true)?;
        match fs::symlink_metadata(home.join(path)) {
            Ok(metadata) if metadata.is_file() && previous.contains(path) => {}
            Ok(_) => return Err(io::Error::other("MicroVM external import path is occupied")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        copies.push(materialize_external_credential(&stage.join(path))?);
    }
    for path in previous.iter().filter(|path| !current.contains(*path)) {
        check_external_parents(home, path, false)?;
        let destination = home.join(path);
        match fs::symlink_metadata(&destination) {
            Ok(metadata) if metadata.is_file() => fs::remove_file(destination)?,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    // Record ownership before publishing so an interrupted import is reconcilable.
    publish_imports(home, stage, EXTERNAL_IMPORTS_FILE, &current)?;
    for (path, copy) in current.iter().zip(&mut copies) {
        let destination = home.join(path);
        fs::rename(stage.join(path), &destination)?;
        copy.copy_canonical_path = fs::canonicalize(destination)?;
    }
    Ok(copies)
}

fn check_external_parents(home: &Path, path: &Path, create: bool) -> io::Result<()> {
    let mut directory = home.to_path_buf();
    let mut parents = path.components();
    parents.next_back();
    for part in parents {
        directory.push(part);
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(io::Error::other(
                    "MicroVM external import parent is not a real directory",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !create {
                    return Ok(());
                }
                ensure_private_dir(&directory)?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn remap_external_trust(
    trusted_paths: &[toml::Value],
    copied: &[MaterializedExternalCredential],
) -> String {
    let mut grants = Vec::new();
    for entry in trusted_paths.iter().filter_map(toml::Value::as_str) {
        let Some((source_id, source_path)) = entry.trim().split_once('|') else {
            continue;
        };
        let source_id = source_id.trim();
        if source_id.is_empty() || source_id.contains([',', '\n', '\0']) {
            continue;
        }
        for credential in copied {
            if !credential
                .original_canonical_path
                .to_str()
                .is_some_and(|path| source_path.trim().eq_ignore_ascii_case(path))
            {
                continue;
            }
            let Some(path) = credential.copy_canonical_path.to_str() else {
                continue;
            };
            // The pinned runtime splits on commas and newlines and trims each entry.
            if path.contains([',', '\n']) || path.trim_end() != path {
                continue;
            }
            let grant = format!("{source_id}|{path}").to_ascii_lowercase();
            if !grants.contains(&grant) {
                grants.push(grant);
            }
        }
    }
    grants.join(",")
}

fn provider_credential_names(providers: &toml::Table) -> BTreeSet<&str> {
    let configured = providers
        .get("providers")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(toml::Table::values)
        .filter_map(|profile| profile.get("env_file").and_then(toml::Value::as_str))
        .map(str::trim)
        .filter(|name| is_provider_credential_name(name));
    BUILT_IN_PROVIDER_FILES
        .iter()
        .copied()
        .chain(configured)
        .collect()
}

fn is_provider_credential_name(name: &str) -> bool {
    !name.is_empty()
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte))
}

fn reconcile_provider_credentials(
    home: &SessionHome,
    stage: &Path,
    providers: &toml::Table,
) -> io::Result<()> {
    let source = if cfg!(target_os = "linux") && std::env::var_os(super::JCODE_HOME_ENV).is_none() {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.source_home.with_file_name(".config"))
            .join("jcode")
    } else {
        source_app_config_dir(&home.source_home)
    };
    let destination = home.storage_home.join("config/jcode");
    let previous: BTreeSet<String> = read_imports(&home.storage_home.join(PROVIDER_IMPORTS_FILE))?;
    if previous
        .iter()
        .any(|name| !is_provider_credential_name(name))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid MicroVM provider credential import name",
        ));
    }

    let incoming = stage.join("provider-imports");
    ensure_private_dir(&incoming)?;
    let mut imported: BTreeSet<&str> = BTreeSet::new();
    for name in provider_credential_names(providers) {
        let file = source.join(name);
        match fs::metadata(&file) {
            Ok(metadata) if metadata.is_file() => {
                let copy = incoming.join(name);
                fs::copy(file, &copy)?;
                set_private_file(&copy)?;
                imported.insert(name);
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    ensure_private_dir(&destination)?;
    for &name in &imported {
        match fs::symlink_metadata(destination.join(name)) {
            Ok(metadata) if metadata.is_file() && previous.contains(name) => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("MicroVM provider credential import destination is occupied: {name}"),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    for stale in previous
        .iter()
        .filter(|name| !imported.contains(name.as_str()))
    {
        match fs::remove_file(destination.join(stale)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    // Record ownership before publishing so interrupted copies are reconciled on resume.
    publish_imports(&home.storage_home, stage, PROVIDER_IMPORTS_FILE, &imported)?;
    for name in imported {
        fs::rename(incoming.join(name), destination.join(name))?;
    }
    Ok(())
}

pub(super) fn launch_environment(
    config: &JcodeRunnerConfig,
    home: &SessionHome,
    guest: &Guest,
    trusted_sources: &str,
    records: &Path,
) -> HashMap<OsString, OsString> {
    let denied_tools = guest.denied_tools(config);
    let tools = BASE_TOOLS
        .split(',')
        .chain(config.tools.iter().map(|tool| tool.name.as_str()))
        .filter(|tool| !denied_tools.contains(tool))
        .collect::<Vec<_>>()
        .join(",");
    let disabled = denied_tools.join(",");
    // The pinned runtime starts its worker through `sh -c`. Start the
    // trusted command in a clean environment and outside the host session cwd.
    let quoted = |text: &str| text.replace('\'', "'\\''");
    let worker_command = format!(
        "exec /usr/bin/env -i PATH=/usr/bin:/bin {RECORDS_ENV}='{}' /bin/sh -c 'cd / && exec {}'",
        quoted(&records.to_string_lossy()),
        quoted(&guest.worker_command)
    );
    let initial: [(&str, OsString); 7] = [
        (NO_TELEMETRY_ENV, "1".into()),
        (JCODE_CHECK_UPDATES_ENV, "0".into()),
        (JCODE_DISABLED_TOOLS_ENV, disabled.into()),
        (
            "JCODE_TRUSTED_EXTERNAL_AUTH_SOURCES",
            trusted_sources.into(),
        ),
        ("JCODE_TOOLS", tools.into()),
        ("JCODE_EXEC_WORKER", worker_command.into()),
        ("JCODE_EXEC_WORKDIR", guest.workdir.as_str().into()),
    ];
    let mut env: HashMap<OsString, OsString> = initial
        .into_iter()
        .chain(HOOKS.iter().map(|key| (*key, OsString::new())))
        .map(|(key, value)| (key.into(), value))
        .collect();
    env.insert("HOME".into(), home.storage_home.as_os_str().into());
    for (key, dir) in [
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_STATE_HOME", "state"),
    ] {
        env.insert(key.into(), home.storage_home.join(dir).into_os_string());
    }
    if let Some(provider) = &config.provider {
        env.insert(JCODE_PROVIDER_ENV.into(), provider.into());
    }
    if let Some(model) = &config.model {
        let model = routed_model_arg(config.provider.as_deref(), model).into_owned();
        env.insert(JCODE_MODEL_ENV.into(), model.into());
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_source_home_has_the_same_canonical_identity() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let repo = root.path().join("repo");
        fs::create_dir(&repo)?;
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&repo, &alias)?;
        let home = repo.join("missing-home");
        assert_eq!(
            canonicalize_missing(&home)?,
            canonicalize_missing(&alias.join("absent/../missing-home"))?
        );
        assert!(!home.exists() && !repo.join("absent").exists());
        Ok(())
    }

    #[test]
    fn storage_inside_git_top_level_is_rejected_before_creation() -> crate::error::Result<()> {
        let root = tempfile::tempdir()?;
        let repo = root.path().join("repo");
        let nested = repo.join("nested");
        fs::create_dir_all(&nested)?;
        crate::trusted_git::git_output(&repo, &["init", "--quiet", "--template="])?;
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&repo, &alias)?;
        let home = root.path().join("source-home");
        for (cwd, storage) in [
            (repo.clone(), repo.join("storage")),
            (alias.join("nested"), alias.join("storage")),
        ] {
            assert!(matches!(
                storage_root_at(&home, &cwd, &storage),
                Err(error) if error == "MicroVM storage must be outside the source Git repository"
            ));
            assert!(!storage.exists());
        }
        Ok(())
    }

    #[test]
    fn provider_imports_reject_invalid_basenames() {
        for name in [
            "",
            ".",
            "..",
            "../outside",
            "nested/file",
            "nested\\file",
            "a b",
            "é",
        ] {
            assert!(!is_provider_credential_name(name), "accepted {name:?}");
        }
        assert!(is_provider_credential_name("provider.credentials"));
        assert!(is_provider_credential_name(".provider.credentials"));
        assert!(is_provider_credential_name("provider-microvm-local.env"));
    }
}
