//! Host-owned Git commands that ignore repository hooks, filters, and user config.

use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::error::{CruiseError, Result};

#[cfg(windows)]
pub(crate) const DISABLED_HOOKS_CONFIG: &str = "core.hooksPath=NUL";
#[cfg(not(windows))]
pub(crate) const DISABLED_HOOKS_CONFIG: &str = "core.hooksPath=/dev/null";

#[cfg(windows)]
pub(crate) const DISABLED_GLOBAL_CONFIG: &str = "NUL";
#[cfg(not(windows))]
pub(crate) const DISABLED_GLOBAL_CONFIG: &str = "/dev/null";

pub(crate) struct TemporaryIndex {
    directory: PathBuf,
    pub(crate) path: PathBuf,
}

impl Drop for TemporaryIndex {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn git_error(message: &str) -> CruiseError {
    CruiseError::Other(format!("trusted Git snapshot failed: {message}"))
}

/// Resolve the artifacts directory of the session owning `plan_path`.
pub(crate) fn session_artifacts_root(plan_path: &Path) -> Result<PathBuf> {
    let invalid = || {
        CruiseError::Other(
            "session plan path must identify a regular plan.md under the Cruise sessions directory"
                .to_string(),
        )
    };
    let session_dir = plan_path.parent().ok_or_else(invalid)?;
    let expected_sessions = crate::paths::data_dir()?.join("sessions");
    let valid_plan = plan_path.file_name().is_some_and(|name| name == "plan.md");
    let valid_session = session_dir.parent() == Some(expected_sessions.as_path())
        && session_dir
            .file_name()
            .is_some_and(|name| name != "." && name != "..");
    let plan_is_file =
        std::fs::symlink_metadata(plan_path).is_ok_and(|metadata| metadata.file_type().is_file());
    if !valid_plan || !valid_session || !plan_is_file {
        return Err(invalid());
    }
    Ok(session_dir.join(crate::artifacts::ARTIFACTS_DIR))
}

/// Reject repository filter config, which `git add` and `git stash create` would execute.
pub(crate) fn ensure_no_repository_filters(cwd: &Path) -> Result<()> {
    ensure_no_config_matching(
        cwd,
        r"^filter\.",
        "repository Git filter configuration is not allowed for trusted snapshots",
    )
}

/// Reject repository `hook.*` config, which Git runs in addition to hook files.
pub(crate) fn ensure_no_repository_hook_config(cwd: &Path) -> Result<()> {
    ensure_no_config_matching(
        cwd,
        r"^hook\.",
        "repository Git hook configuration is not allowed for trusted imports",
    )
}

fn ensure_no_config_matching(cwd: &Path, pattern: &str, message: &str) -> Result<()> {
    let args = ["config", "--name-only", "--get-regexp", pattern];
    let output = git_command(cwd, &args, None)?;
    if !output.stdout.is_empty() {
        return Err(git_error(message));
    }
    if output.status.success() || output.status.code() == Some(1) {
        return Ok(());
    }
    Err(git_failure(&args, &output))
}

/// Copy the repository index so snapshots never rewrite the real one.
pub(crate) fn temporary_index_copy(cwd: &Path) -> Result<TemporaryIndex> {
    let output = git_output(cwd, &["rev-parse", "--git-path", "index"])?;
    let index_path = parse_git_path(cwd, &output.stdout)?;
    let metadata = fs::symlink_metadata(&index_path)
        .map_err(|error| git_error(&format!("cannot inspect repository index: {error}")))?;
    if !metadata.file_type().is_file() {
        return Err(git_error("repository index is not a regular file"));
    }

    let directory = create_private_tempdir()?;
    let temporary = TemporaryIndex {
        path: directory.join("index"),
        directory,
    };
    fs::copy(&index_path, &temporary.path)
        .map_err(|error| git_error(&format!("cannot copy repository index: {error}")))?;
    Ok(temporary)
}

/// The tree object id of one commit (`<revision>^{tree}`).
pub(crate) fn rev_parse_tree(cwd: &Path, revision: &str) -> Result<String> {
    let output = git_output(
        cwd,
        &["rev-parse", "--verify", &format!("{revision}^{{tree}}")],
    )?;
    parse_oid("git rev-parse", &output.stdout)
}

/// Tree of the whole working tree (tracked, untracked, and staged) without touching the index.
pub(crate) fn worktree_tree(cwd: &Path) -> Result<String> {
    ensure_no_repository_filters(cwd)?;
    let index = temporary_index_copy(cwd)?;
    git_output_with_index(cwd, &["add", "--all"], Some(&index.path))?;
    let output = git_output_with_index(cwd, &["write-tree"], Some(&index.path))?;
    parse_oid("git write-tree", &output.stdout)
}

/// Paths changed relative to `base` in the working tree, plus untracked files.
pub(crate) fn changed_paths(cwd: &Path, base: &str) -> Result<std::collections::BTreeSet<String>> {
    let mut paths = std::collections::BTreeSet::new();
    for args in [
        &["diff", "--name-only", "-z", "--no-renames", base, "--"][..],
        &["ls-files", "--others", "--exclude-standard", "-z"],
    ] {
        paths.extend(nul_paths(&git_output(cwd, args)?.stdout));
    }
    Ok(paths)
}

/// Paths that differ between two trees or commits.
pub(crate) fn diff_paths(cwd: &Path, before: &str, after: &str) -> Result<Vec<String>> {
    let output = git_output(
        cwd,
        &["diff", "--name-only", "-z", "--no-renames", before, after],
    )?;
    Ok(nul_paths(&output.stdout))
}

/// Unified difference between two files in `dir`, without the file header.
pub(crate) fn text_diff(dir: &Path, before: &str, after: &str) -> Result<String> {
    let args = [
        "diff",
        "--no-index",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--",
        before,
        after,
    ];
    let output = git_command(dir, &args, None)?;
    // Git reports "files differ" as exit 1.
    if !matches!(output.status.code(), Some(0 | 1)) {
        return Err(git_failure(&args, &output));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text
        .find("\n@@")
        .map_or_else(String::new, |start| text[start + 1..].to_owned()))
}

fn nul_paths(stdout: &[u8]) -> Vec<String> {
    stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect()
}

pub(crate) fn parse_git_path(cwd: &Path, stdout: &[u8]) -> Result<PathBuf> {
    let value = stdout.strip_suffix(b"\n").unwrap_or(stdout);
    let value = value.strip_suffix(b"\r").unwrap_or(value);
    if value.is_empty() || value.contains(&b'\n') {
        return Err(git_error("Git returned a malformed index path"));
    }
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStringExt as _;
        PathBuf::from(std::ffi::OsString::from_vec(value.to_vec()))
    };
    #[cfg(not(unix))]
    let path = PathBuf::from(
        std::str::from_utf8(value).map_err(|_| git_error("Git returned a malformed index path"))?,
    );
    Ok(if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    })
}

pub(crate) fn create_private_tempdir() -> Result<PathBuf> {
    for _ in 0..16 {
        let directory = std::env::temp_dir().join(format!(
            "cruise-git-index-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        match builder.create(&directory) {
            Ok(()) => return Ok(directory),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(git_error(&format!(
                    "cannot create private temporary index directory: {error}"
                )));
            }
        }
    }
    Err(git_error(
        "cannot create a unique private temporary index directory",
    ))
}

pub(crate) fn git_output(cwd: &Path, args: &[&str]) -> Result<Output> {
    git_output_with_index(cwd, args, None)
}

pub(crate) fn git_output_with_index(
    cwd: &Path,
    args: &[&str],
    index_file: Option<&Path>,
) -> Result<Output> {
    let output = git_command(cwd, args, index_file)?;
    if !output.status.success() {
        return Err(git_failure(args, &output));
    }
    Ok(output)
}

fn git_command(cwd: &Path, args: &[&str], index_file: Option<&Path>) -> Result<Output> {
    git_command_with_input(cwd, args, index_file, None)
}

/// Run a trusted Git command with `input` piped to its standard input.
pub(crate) fn git_output_with_input(cwd: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
    let output = git_command_with_input(cwd, args, None, Some(input))?;
    if !output.status.success() {
        return Err(git_failure(args, &output));
    }
    Ok(output)
}

fn git_command_with_input(
    cwd: &Path,
    args: &[&str],
    index_file: Option<&Path>,
    input: Option<&[u8]>,
) -> Result<Output> {
    let mut command = trusted_command(cwd, args, index_file);
    let Some(input) = input else {
        return command
            .output()
            .map_err(|error| git_error(&format!("failed to run trusted Git command: {error}")));
    };
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| git_error(&format!("failed to run trusted Git command: {error}")))?;
    std::thread::scope(|scope| {
        if let Some(mut stdin) = child.stdin.take() {
            // A child that exits early closes the pipe; its exit status reports the failure.
            scope.spawn(move || {
                let _ = stdin.write_all(input);
            });
        }
        child
            .wait_with_output()
            .map_err(|error| git_error(&format!("failed to wait for Git command: {error}")))
    })
}

/// Git command with the trusted environment. Callers add stdio and any limits.
pub(crate) fn trusted_command(cwd: &Path, args: &[&str], index_file: Option<&Path>) -> Command {
    let mut command = Command::new("git");
    command
        .args([
            "--no-optional-locks",
            "-c",
            DISABLED_HOOKS_CONFIG,
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
        ])
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_COUNT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", DISABLED_GLOBAL_CONFIG)
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("LC_ALL", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DEFAULT_HASH");
    if let Some(index_file) = index_file {
        command.env("GIT_INDEX_FILE", index_file);
    }
    command
        .env("GIT_AUTHOR_NAME", "Cruise snapshot")
        .env("GIT_AUTHOR_EMAIL", "snapshot@cruise.invalid")
        .env("GIT_COMMITTER_NAME", "Cruise snapshot")
        .env("GIT_COMMITTER_EMAIL", "snapshot@cruise.invalid");
    command
}

/// Wall-clock and resource limits for Git children that read guest-supplied data.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    pub(crate) deadline: Duration,
    pub(crate) cpu_seconds: u64,
    #[cfg_attr(
        not(target_os = "linux"),
        expect(dead_code, reason = "only Linux enforces an address-space limit")
    )]
    pub(crate) address_space_bytes: u64,
}

/// Limits for every Git process that reads a guest pack or objects derived from one.
pub(crate) const GUEST_LIMITS: Limits = Limits {
    deadline: Duration::from_secs(300),
    cpu_seconds: 300,
    address_space_bytes: 4 << 30,
};

const POLL_INTERVAL: Duration = Duration::from_millis(5);
const MAX_STDERR_BYTES: u64 = 64 << 10;
const MAX_HEADER_BYTES: u64 = 256;

/// Set CPU and address-space limits in the child before it executes Git.
#[cfg(unix)]
fn apply_limits(command: &mut Command, limits: Limits) {
    use std::os::unix::process::CommandExt as _;
    let cpu = limits.cpu_seconds as libc::rlim_t;
    #[cfg(target_os = "linux")]
    let memory = limits.address_space_bytes as libc::rlim_t;
    // SAFETY: setrlimit is async-signal-safe and touches no shared Rust state.
    unsafe {
        command.pre_exec(move || {
            let cpu_limit = libc::rlimit {
                rlim_cur: cpu,
                rlim_max: cpu,
            };
            if libc::setrlimit(libc::RLIMIT_CPU, std::ptr::from_ref(&cpu_limit)) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // macOS does not enforce RLIMIT_AS, so only Linux sets the memory limit.
            #[cfg(target_os = "linux")]
            {
                let memory_limit = libc::rlimit {
                    rlim_cur: memory,
                    rlim_max: memory,
                };
                if libc::setrlimit(libc::RLIMIT_AS, std::ptr::from_ref(&memory_limit)) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn apply_limits(_command: &mut Command, _limits: Limits) {}

/// A child process with a wall-clock deadline. The watchdog kills it once the deadline passes,
/// which also ends any blocked pipe read. The child is reaped only under the same lock.
struct Supervised {
    child: Arc<Mutex<Option<Child>>>,
    timed_out: Arc<AtomicBool>,
    watchdog: Option<(mpsc::Sender<()>, JoinHandle<()>)>,
}

impl Supervised {
    fn start(child: Child, deadline: Duration) -> Self {
        let child = Arc::new(Mutex::new(Some(child)));
        let timed_out = Arc::new(AtomicBool::new(false));
        let (cancel, cancelled) = mpsc::channel::<()>();
        let watched = Arc::clone(&child);
        let flag = Arc::clone(&timed_out);
        let handle = thread::spawn(move || {
            if cancelled.recv_timeout(deadline) == Err(RecvTimeoutError::Timeout)
                && let Some(child) = lock(&watched).as_mut()
            {
                flag.store(true, Ordering::SeqCst);
                let _ = child.kill();
            }
        });
        Self {
            child,
            timed_out,
            watchdog: Some((cancel, handle)),
        }
    }

    fn timed_out(&self) -> bool {
        self.timed_out.load(Ordering::SeqCst)
    }

    /// Poll rather than block, so the watchdog can take the lock and kill the child at any time.
    fn wait(&self) -> Result<ExitStatus> {
        loop {
            let status = match lock(&self.child).as_mut() {
                Some(child) => child.try_wait(),
                None => return Err(git_error("trusted Git process was already released")),
            };
            match status {
                Ok(Some(status)) => return Ok(status),
                Ok(None) => thread::sleep(POLL_INTERVAL),
                Err(error) => {
                    return Err(git_error(&format!(
                        "failed to wait for Git command: {error}"
                    )));
                }
            }
        }
    }
}

impl Drop for Supervised {
    fn drop(&mut self) {
        if let Some((cancel, handle)) = self.watchdog.take() {
            drop(cancel);
            let _ = handle.join();
        }
        if let Some(mut child) = lock(&self.child).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn lock(child: &Mutex<Option<Child>>) -> MutexGuard<'_, Option<Child>> {
    child.lock().unwrap_or_else(PoisonError::into_inner)
}

fn spawn_failure(error: &std::io::Error) -> CruiseError {
    git_error(&format!("failed to run trusted Git command: {error}"))
}

/// Run a trusted Git command on guest-supplied data. Stdout is capped at `max_output` bytes and
/// the whole run is bounded by `limits`. Returns stdout on success.
pub(crate) fn limited_output(
    cwd: &Path,
    args: &[&str],
    input: &[u8],
    max_output: usize,
    limits: Limits,
) -> Result<Vec<u8>> {
    let mut command = trusted_command(cwd, args, None);
    apply_limits(&mut command, limits);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| spawn_failure(&error))?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let process = Supervised::start(child, limits.deadline);

    let (read, stderr_text) = thread::scope(|scope| {
        if let Some(mut stdin) = stdin {
            // A child that exits early closes the pipe; its exit status reports the failure.
            scope.spawn(move || {
                let _ = stdin.write_all(input);
            });
        }
        let stderr_reader = scope.spawn(move || {
            let mut text = Vec::new();
            if let Some(stderr) = stderr {
                let _ = stderr.take(MAX_STDERR_BYTES).read_to_end(&mut text);
            }
            text
        });
        let mut out = Vec::new();
        let read = match stdout {
            // One byte past the cap is enough to detect overflow without buffering more.
            Some(stdout) => stdout
                .take(max_output as u64 + 1)
                .read_to_end(&mut out)
                .map(|_| out),
            None => Ok(out),
        };
        let stderr_text = stderr_reader.join().unwrap_or_default();
        (read, stderr_text)
    });

    let status = process.wait()?;
    let describe = || format!("trusted Git command `{}`", args.join(" "));
    if process.timed_out() {
        return Err(git_error(&format!("{} exceeded its deadline", describe())));
    }
    let out = read.map_err(|error| git_error(&format!("{} failed: {error}", describe())))?;
    if out.len() > max_output {
        return Err(git_error(&format!(
            "{} exceeded its output limit",
            describe()
        )));
    }
    if !status.success() {
        return Err(git_error(&format!(
            "{} failed: {}",
            describe(),
            String::from_utf8_lossy(&stderr_text).trim()
        )));
    }
    Ok(out)
}

/// Whether an `ObjectReader` answers with headers only or with headers and content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ObjectMode {
    Header,
    Content,
}

/// A long-lived `git cat-file --batch(-check)` process for objects in a quarantine repository.
/// Object sizes are read before content, so a size cap applies before any bytes are buffered.
pub(crate) struct ObjectReader {
    mode: ObjectMode,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    process: Supervised,
}

impl ObjectReader {
    pub(crate) fn open(cwd: &Path, mode: ObjectMode, limits: Limits) -> Result<Self> {
        let flag = match mode {
            ObjectMode::Header => "--batch-check",
            ObjectMode::Content => "--batch",
        };
        let mut command = trusted_command(cwd, &["cat-file", flag], None);
        apply_limits(&mut command, limits);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().map_err(|error| spawn_failure(&error))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let process = Supervised::start(child, limits.deadline);
        let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
            return Err(git_error("cat-file pipes are missing"));
        };
        Ok(Self {
            mode,
            stdin,
            stdout: BufReader::new(stdout),
            process,
        })
    }

    /// Kind and size of `oid`. Only valid in header mode.
    pub(crate) fn header(&mut self, oid: &str) -> Result<(String, u64)> {
        if self.mode != ObjectMode::Header {
            return Err(git_error("object reader is not in header mode"));
        }
        self.request(oid)?;
        self.read_header(oid)
    }

    /// Kind and content of `oid`, refusing content above `max` before reading it. Content mode only.
    pub(crate) fn object(&mut self, oid: &str, max: u64) -> Result<(String, Vec<u8>)> {
        if self.mode != ObjectMode::Content {
            return Err(git_error("object reader is not in content mode"));
        }
        self.request(oid)?;
        let (kind, size) = self.read_header(oid)?;
        if size > max {
            return Err(git_error(&format!("object {oid} exceeds the size limit")));
        }
        let length = usize::try_from(size)
            .map_err(|_| git_error(&format!("object {oid} is too large to read")))?;
        let mut body = vec![0u8; length];
        self.stdout
            .read_exact(&mut body)
            .map_err(|error| self.failure(&format!("cannot read object {oid}: {error}")))?;
        let mut terminator = [0u8; 1];
        self.stdout
            .read_exact(&mut terminator)
            .map_err(|error| self.failure(&format!("cannot read object {oid}: {error}")))?;
        if terminator != *b"\n" {
            return Err(git_error(&format!(
                "cat-file output for {oid} is malformed"
            )));
        }
        Ok((kind, body))
    }

    fn request(&mut self, oid: &str) -> Result<()> {
        if !valid_oid(oid) {
            return Err(git_error("object id is malformed"));
        }
        writeln!(self.stdin, "{oid}")
            .and_then(|()| self.stdin.flush())
            .map_err(|error| self.failure(&format!("cannot query object {oid}: {error}")))
    }

    fn read_header(&mut self, oid: &str) -> Result<(String, u64)> {
        let mut line = Vec::new();
        (&mut self.stdout)
            .take(MAX_HEADER_BYTES)
            .read_until(b'\n', &mut line)
            .map_err(|error| self.failure(&format!("cannot read object {oid}: {error}")))?;
        if !line.ends_with(b"\n") {
            return Err(self.failure(&format!("cat-file header for {oid} is missing")));
        }
        let text = std::str::from_utf8(&line[..line.len() - 1])
            .map_err(|_| git_error("cat-file header is not UTF-8"))?;
        match text.split(' ').collect::<Vec<_>>().as_slice() {
            [_, state @ ("missing" | "ambiguous")] => Err(git_error(&format!(
                "object {oid} is {state} in the quarantine"
            ))),
            [_, kind, size] => size
                .parse::<u64>()
                .map(|size| ((*kind).to_string(), size))
                .map_err(|_| git_error("cat-file header size is malformed")),
            _ => Err(git_error("cat-file header is malformed")),
        }
    }

    fn failure(&self, message: &str) -> CruiseError {
        if self.process.timed_out() {
            git_error("trusted Git object reader exceeded its deadline")
        } else {
            git_error(message)
        }
    }
}

fn git_failure(args: &[&str], output: &Output) -> CruiseError {
    let stderr = String::from_utf8_lossy(&output.stderr);
    git_error(&format!(
        "trusted Git command `{}` failed: {}",
        args.join(" "),
        stderr.trim()
    ))
}

pub(crate) fn parse_oid(command: &str, stdout: &[u8]) -> Result<String> {
    let text = std::str::from_utf8(stdout)
        .map_err(|_| git_error(&format!("{command} returned a malformed object id")))?;
    let value = text.strip_suffix('\n').unwrap_or(text);
    let value = value.strip_suffix('\r').unwrap_or(value);
    if !valid_oid(value) {
        return Err(git_error(&format!(
            "{command} returned a malformed object id"
        )));
    }
    Ok(value.to_string())
}

pub(crate) fn valid_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
#[path = "trusted_git_tests.rs"]
#[expect(clippy::unwrap_used, reason = "isolated contract fixtures")]
mod tests;
