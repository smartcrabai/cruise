//! Directory trust gate.
//!
//! AI tools (jcode, devin, claude) read settings from the directory they start
//! in. A directory holding such a file starts no workflow or backend child
//! process until the user ran `cruise trust` on it or on a parent directory.
//! Trust is given once: content changes never ask again. A record names a directory by
//! its resolved path and its filesystem identity, so another directory moved
//! onto a trusted path is not trusted.
//!
//! Cruise's own git/forge plumbing is not gated. The formal model is
//! `tests/formal/trust.qnt`.

use std::fmt::Write as _;
use std::fs;
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CruiseError, Result};

/// AI-tool settings files looked for in every directory from the git root down
/// to the working directory. Only their presence matters.
pub(crate) const AI_SETTINGS_FILES: &[&str] = &[
    ".mcp.json",
    ".jcode/mcp.json",
    ".claude/mcp.json",
    ".cursor/mcp.json",
    ".claude.json",
    ".github/mcp.json",
    ".windsurf/mcp_config.json",
    ".codex/config.toml",
    ".devin/config.json",
    ".devin/config.local.json",
    ".devin/mcp_config.json",
    ".devin/mcp_config.local.json",
    ".devin/hooks.json",
    ".devin/hooks.v1.json",
    ".claude/settings.json",
    ".claude/settings.local.json",
    ".cursor/hooks.json",
    ".windsurf/hooks.json",
    ".jcode/config.toml",
];

const RECORD_FILE: &str = "trust.json";
const LOCK_FILE: &str = "trust.lock";

/// Why a directory may not start anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Untrusted {
    /// The directory `cruise trust` should be given.
    pub path: PathBuf,
    /// AI settings files found, relative to the git root.
    pub files: Vec<String>,
    /// Set when the trust record itself cannot be used.
    #[serde(
        rename = "recordError",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub record_error: Option<String>,
    /// Session kept for `cruise run` when the caller does not know it yet.
    #[serde(rename = "sessionId", default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

impl std::fmt::Display for Untrusted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message(crate::i18n::process_locale()))
    }
}

/// Precedes the path on the `how` line in every language.
const TRUST_COMMAND: &str = "cruise trust ";

/// Whether a stored message reports an untrusted directory, whatever language
/// wrote it: one line ends a label with a colon and gives the trust command.
pub(crate) fn reports_untrusted(message: &str) -> bool {
    message.lines().any(|line| {
        line.split_once(TRUST_COMMAND)
            .is_some_and(|(label, _)| label.ends_with(": ") || label.ends_with('\u{ff1a}'))
    })
}

pub(crate) fn text(key: &str) -> String {
    text_in(crate::i18n::process_locale(), key)
}

pub(crate) fn text_in(locale: crate::i18n::Locale, key: &str) -> String {
    crate::i18n::t(locale, &format!("cli.trust.{key}"))
}

impl Untrusted {
    fn message(&self, locale: crate::i18n::Locale) -> String {
        let text = |key| text_in(locale, key);
        let mut message = text("blocked");
        let _ = write!(
            message,
            "\n{}",
            text("files").replace("{files}", &self.files.join(", "))
        );
        if let Some(error) = &self.record_error {
            let _ = write!(
                message,
                "\n{}",
                text("record_error").replace("{error}", error)
            );
        }
        let _ = write!(
            message,
            "\n{}",
            text("how").replace("{path}", &shell_word(&self.path))
        );
        if let Some(id) = &self.session_id {
            let _ = write!(message, "\n{}", text("resume").replace("{id}", id));
        }
        message
    }

    /// The command that trusts this directory.
    pub(crate) fn command(&self) -> String {
        format!("{TRUST_COMMAND}{}", shell_word(&self.path))
    }
}

/// Quote a path only when pasting it into a shell would split it.
fn shell_word(path: &Path) -> String {
    let text = path.display().to_string();
    if text
        .chars()
        .all(|c| c.is_alphanumeric() || "/\\:._-+@~".contains(c))
    {
        text
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

tokio::task_local! {
    static TRUST_WORKSPACE: bool;
}

/// Run one session operation with that session's `--trust-workspace` choice.
///
/// Spawned tasks and threads do not inherit it: a launch that loses it is
/// refused rather than allowed. The future is boxed: session operations are
/// large enough to overflow a worker stack when wrapped in place.
pub(crate) fn scoped<F: Future>(
    trust_workspace: bool,
    future: F,
) -> impl Future<Output = F::Output> {
    TRUST_WORKSPACE.scope(trust_workspace, Box::pin(future))
}

/// Whether the running session operation was given `--trust-workspace`.
pub(crate) fn trust_workspace() -> bool {
    TRUST_WORKSPACE.try_with(|value| *value).unwrap_or(false)
}

/// The gate. Call it before every workflow or backend process launch, with the
/// directory the process starts in (`None` inherits this process's).
///
/// # Errors
///
/// Returns [`CruiseError::Untrusted`] when the directory holds AI settings and
/// is not trusted.
pub(crate) fn check(dir: Option<&Path>) -> Result<()> {
    check_with(dir, trust_workspace())
}

/// [`check`] for callers that hold the `--trust-workspace` choice themselves.
///
/// # Errors
///
/// See [`check`].
pub(crate) fn check_with(dir: Option<&Path>, trust_workspace: bool) -> Result<()> {
    if trust_workspace {
        return Ok(());
    }
    // Unit tests start fixtures from this source checkout, which holds AI
    // settings of its own.
    #[cfg(test)]
    if is_source_checkout(dir) {
        return Ok(());
    }
    match inspect(dir)? {
        Some(untrusted) => Err(CruiseError::Untrusted(Box::new(untrusted))),
        None => Ok(()),
    }
}

#[cfg(test)]
fn is_source_checkout(dir: Option<&Path>) -> bool {
    let Some(dir) = dir
        .map_or_else(std::env::current_dir, |dir| Ok(dir.to_path_buf()))
        .and_then(|dir| dir.canonicalize())
        .ok()
    else {
        return false;
    };
    git_root(&dir).as_deref() == Some(&checkout_root())
}

/// The source checkout as a resolved path. `git_root` inherits the form
/// `canonicalize` returns (verbatim on Windows), so both sides compare as-is.
#[cfg(test)]
fn checkout_root() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    root.canonicalize().unwrap_or_else(|_| root.to_path_buf())
}

/// `None` when processes may start in `dir`.
///
/// # Errors
///
/// Returns an error when the directory cannot be resolved.
pub(crate) fn inspect(dir: Option<&Path>) -> Result<Option<Untrusted>> {
    let dir = match dir {
        Some(dir) => dir.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let cwd = match dir.canonicalize() {
        Ok(cwd) => cwd,
        // Nothing can start in a directory that is not there.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let root = git_root(&cwd);
    let files = ai_settings(&cwd, root.as_deref());
    if files.is_empty() {
        return Ok(None);
    }
    let top = root.as_deref().unwrap_or(&cwd);
    let main = root.as_deref().and_then(linked_main_checkout);
    let records = records_dir(top).and_then(|dir| load(&dir));
    let record_error = match records {
        Ok(records) => {
            if covers(&records, &cwd) || main.as_deref().is_some_and(|main| covers(&records, main))
            {
                return Ok(None);
            }
            None
        }
        Err(error) => Some(error),
    };
    Ok(Some(Untrusted {
        path: main.unwrap_or_else(|| top.to_path_buf()),
        files,
        record_error,
        session_id: None,
    }))
}

/// The nearest ancestor holding a `.git` entry.
pub(crate) fn git_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|ancestor| ancestor.join(".git").symlink_metadata().is_ok())
        .map(Path::to_path_buf)
}

/// AI settings between the git root (or just `cwd` outside a repository) and
/// `cwd`. Files directly in the home directory are the user's own settings.
pub(crate) fn ai_settings(cwd: &Path, root: Option<&Path>) -> Vec<String> {
    let home = home::home_dir().and_then(|home| home.canonicalize().ok());
    let top = root.unwrap_or(cwd);
    let mut found = Vec::new();
    for dir in cwd.ancestors() {
        if home.as_deref() != Some(dir) {
            for name in AI_SETTINGS_FILES {
                let path = dir.join(name);
                let present = match path.symlink_metadata() {
                    Ok(_) => true,
                    // Anything but a plain absence counts as present.
                    Err(error) => !matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ),
                };
                if present {
                    let shown = path.strip_prefix(top).unwrap_or(&path);
                    found.push(shown.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        if dir == top {
            break;
        }
    }
    found.sort();
    found
}

/// The main checkout of the linked worktree rooted at `root`, proven by the
/// back link git keeps in the main repository. Repository content alone cannot
/// create that back link.
fn linked_main_checkout(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    if !dot_git.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let pointer = fs::read_to_string(&dot_git).ok()?;
    let git_dir = pointer
        .strip_prefix("gitdir:")?
        .trim_end_matches(['\r', '\n'])
        .trim_start();
    let git_dir = root.join(git_dir).canonicalize().ok()?;
    let worktrees = git_dir.parent()?;
    let common = worktrees.parent()?;
    if worktrees.file_name()? != "worktrees" || common.file_name()? != ".git" {
        return None;
    }
    let back = fs::read_to_string(git_dir.join("gitdir")).ok()?;
    let back = git_dir.join(back.trim_end_matches(['\r', '\n']));
    if back.file_name()? != ".git" || back.parent()?.canonicalize().ok()? != root {
        return None;
    }
    common.parent().map(Path::to_path_buf)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    pub(crate) path: PathBuf,
    pub(crate) inode: u64,
    /// Creation time in nanoseconds since the epoch, when the filesystem has one.
    pub(crate) birth: Option<u64>,
    pub(crate) added_at: String,
}

impl Record {
    /// Whether the directory now at `path` is the one that was trusted.
    pub(crate) fn still_matches(&self) -> bool {
        identity(&self.path).is_ok_and(|(inode, birth)| {
            inode == self.inode && self.birth.is_none_or(|recorded| birth == Some(recorded))
        })
    }
}

fn covers(records: &[Record], dir: &Path) -> bool {
    dir.ancestors().any(|ancestor| {
        records
            .iter()
            .any(|record| record.path == ancestor && record.still_matches())
    })
}

#[cfg(unix)]
fn identity(path: &Path) -> std::io::Result<(u64, Option<u64>)> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = fs::metadata(path)?;
    Ok((metadata.ino(), birth(&metadata)))
}

#[cfg(windows)]
fn identity(path: &Path) -> std::io::Result<(u64, Option<u64>)> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle,
    };
    let file = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open for the duration of the call and `info` is writable.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok((index, birth(&file.metadata()?)))
}

fn birth(metadata: &fs::Metadata) -> Option<u64> {
    let created = metadata.created().ok()?;
    let since = created.duration_since(std::time::UNIX_EPOCH).ok()?;
    u64::try_from(since.as_nanos()).ok()
}

/// The directory holding the trust record, refused when a repository could
/// supply its contents. Only this process's environment resolves it; workflow
/// `env` never does.
fn records_dir(target: &Path) -> std::result::Result<PathBuf, String> {
    let dir = crate::paths::state_dir().map_err(|error| error.to_string())?;
    if !dir.is_absolute() {
        return Err(format!("{} is not an absolute path", dir.display()));
    }
    let mut existing = dir.as_path();
    let resolved = loop {
        if let Ok(resolved) = existing.canonicalize() {
            break resolved.join(dir.strip_prefix(existing).unwrap_or(Path::new("")));
        }
        match existing.parent() {
            Some(parent) => existing = parent,
            None => break dir.clone(),
        }
    };
    if resolved.starts_with(target) {
        return Err(format!(
            "{} is inside the directory it would trust",
            dir.display()
        ));
    }
    Ok(dir)
}

/// `Ok(None)` when absent; an error unless it is private and owned by this user.
fn private_entry(path: &Path, directory: bool) -> std::result::Result<Option<()>, String> {
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let kind = metadata.file_type();
    if directory && !kind.is_dir() || !directory && !kind.is_file() {
        return Err(format!(
            "{} is a symbolic link or has the wrong file type",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        // SAFETY: `geteuid` has no preconditions.
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(format!("{} is owned by another user", path.display()));
        }
        if metadata.mode() & 0o077 != 0 {
            return Err(format!(
                "{} has mode {:o}; it must be private ({})",
                path.display(),
                metadata.mode() & 0o777,
                if directory { "700" } else { "600" }
            ));
        }
    }
    Ok(Some(()))
}

fn load(dir: &Path) -> std::result::Result<Vec<Record>, String> {
    let file = dir.join(RECORD_FILE);
    if file
        .symlink_metadata()
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(Vec::new());
    }
    private_entry(dir, true)?;
    if private_entry(&file, false)?.is_none() {
        return Ok(Vec::new());
    }
    let bytes = fs::read(&file).map_err(|error| format!("{}: {error}", file.display()))?;
    serde_json::from_slice(&bytes)
        .map_err(|error| format!("{} is damaged: {error}", file.display()))
}

fn record_error(error: impl std::fmt::Display) -> CruiseError {
    CruiseError::Other(text("record_unusable").replace("{error}", &error.to_string()))
}

/// Read-modify-write the record under a lock. A record that cannot be read is
/// never overwritten.
fn update<T>(target: &Path, change: impl FnOnce(&mut Vec<Record>) -> T) -> Result<T> {
    let dir = records_dir(target).map_err(record_error)?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // Other state may have created the directory with the default mode.
        // With a record already in it, its mode is evidence and is left alone.
        if !dir.join(RECORD_FILE).exists() && !dir.symlink_metadata()?.is_symlink() {
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    private_entry(&dir, true).map_err(record_error)?;
    let lock_path = dir.join(LOCK_FILE);
    private_entry(&lock_path, false).map_err(record_error)?;
    let lock = private_options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)?;
    fs2::FileExt::lock_exclusive(&lock)?;
    let mut records = load(&dir).map_err(record_error)?;
    let before = records.clone();
    let result = change(&mut records);
    if records != before {
        let temporary = dir.join(format!("{RECORD_FILE}.{}", uuid::Uuid::new_v4().simple()));
        let written = (|| -> Result<()> {
            let mut file = private_options()
                .create_new(true)
                .write(true)
                .open(&temporary)?;
            file.write_all(&serde_json::to_vec_pretty(&records)?)?;
            file.sync_all()?;
            fs::rename(&temporary, dir.join(RECORD_FILE))?;
            Ok(())
        })();
        if written.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        written?;
    }
    Ok(result)
}

fn private_options() -> fs::OpenOptions {
    #[cfg_attr(not(unix), expect(unused_mut))]
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

fn resolve_directory(path: &Path) -> Result<PathBuf> {
    let resolved = path
        .canonicalize()
        .map_err(|error| CruiseError::Other(format!("{}: {error}", path.display())))?;
    if !resolved.is_dir() {
        return Err(CruiseError::Other(format!(
            "{} is not a directory",
            path.display()
        )));
    }
    Ok(resolved)
}

/// The directory `cruise trust` acts on without an argument.
pub(crate) fn default_target() -> Result<PathBuf> {
    let cwd = std::env::current_dir()?.canonicalize()?;
    Ok(git_root(&cwd).unwrap_or(cwd))
}

/// Trust one directory and everything below it.
///
/// # Errors
///
/// Returns an error when the directory cannot be resolved or the record cannot
/// be written.
pub(crate) fn add(path: &Path) -> Result<PathBuf> {
    let path = resolve_directory(path)?;
    let (inode, birth) = identity(&path)?;
    let record = Record {
        path: path.clone(),
        inode,
        birth,
        added_at: crate::session::current_iso8601(),
    };
    let target = git_root(&path).unwrap_or_else(|| path.clone());
    update(&target, |records| {
        records.retain(|existing| existing.path != record.path);
        records.push(record);
    })?;
    Ok(path)
}

/// Remove the record for one directory. Returns whether there was one.
///
/// # Errors
///
/// Returns an error when the record cannot be read or written.
pub(crate) fn remove(path: &Path) -> Result<(PathBuf, bool)> {
    // The directory may be gone already.
    let path = path.canonicalize().or_else(|_| std::path::absolute(path))?;
    let target = git_root(&path).unwrap_or_else(|| path.clone());
    let removed = update(&target, |records| {
        let before = records.len();
        records.retain(|record| record.path != path);
        before != records.len()
    })?;
    Ok((path, removed))
}

/// Every record, for `cruise trust --list` and `--show`.
///
/// # Errors
///
/// Returns an error when the record cannot be used.
pub(crate) fn records() -> Result<Vec<Record>> {
    let dir = crate::paths::state_dir()?;
    load(&dir).map_err(record_error)
}

#[cfg(test)]
#[path = "trust_tests.rs"]
mod tests;
