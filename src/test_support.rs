use std::path::{Path, PathBuf};
use std::process::Command;

use crate::session::{SessionPhase, SessionState};
use crate::session_config::SessionConfigRef;

#[cfg(unix)]
pub mod fake_acp;

/// Shared command-backend fixtures for workflow authoring tests.
#[cfg(all(test, unix))]
#[expect(clippy::unwrap_used)]
pub mod workflow_authoring {
    use super::{EnvGuard, set_fake_home, write_executable_script};
    use crate::config::WorkflowConfig;
    use std::fs;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    /// Record prompts and return successive outputs, repeating the last.
    ///
    /// # Panics
    /// Panics on an empty output list or fixture setup failure.
    #[must_use]
    pub fn fake_backend(dir: &Path, outputs: &[&str]) -> WorkflowConfig {
        for (i, out) in outputs.iter().enumerate() {
            fs::write(dir.join(format!("out-{}.txt", i + 1)), out).unwrap();
        }
        fs::write(dir.join("out-last.txt"), outputs.last().unwrap()).unwrap();
        let d = dir.display();
        let script = format!(
            "#!/bin/sh\nd='{d}'\nn=$(ls \"$d\" | grep -c '^prompt-')\nn=$((n+1))\ncat > \"$d/prompt-$n.txt\"\nif [ -f \"$d/out-$n.txt\" ]; then cat \"$d/out-$n.txt\"; else cat \"$d/out-last.txt\"; fi\n"
        );
        let path = dir.join("backend.sh");
        write_executable_script(&path, &script);
        backend_config(&path)
    }

    /// Build a command backend using `script`.
    ///
    /// # Panics
    /// Panics if the configuration cannot be parsed.
    #[must_use]
    pub fn backend_config(script: &Path) -> WorkflowConfig {
        WorkflowConfig::from_yaml(&format!(
            "command: ['{}']\nsteps:\n  s:\n    command: echo\n",
            script.display()
        ))
        .unwrap()
    }

    /// Count recorded backend invocations.
    ///
    /// # Panics
    /// Panics if the recording directory cannot be read.
    #[must_use]
    pub fn turns(dir: &Path) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("prompt-")
            })
            .count()
    }

    /// Read a recorded prompt.
    ///
    /// # Panics
    /// Panics if the prompt cannot be read.
    #[must_use]
    pub fn prompt(dir: &Path, n: usize) -> String {
        fs::read_to_string(dir.join(format!("prompt-{n}.txt"))).unwrap()
    }

    /// Set up a command backend, home and working directory.
    /// Caller must hold the process lock and restore cwd before dropping `tmp`.
    ///
    /// # Panics
    /// Panics if fixture setup fails.
    #[must_use]
    pub fn run_env(tmp: &TempDir, outputs: &[&str]) -> (Vec<EnvGuard>, EnvGuard, PathBuf, PathBuf) {
        let home = tmp.path().join("home");
        let proj = tmp.path().join("proj");
        let rec = tmp.path().join("rec");
        for d in [&home, &proj, &rec] {
            fs::create_dir_all(d).unwrap();
        }
        let mut guards = set_fake_home(&home);
        drop(fake_backend(&rec, outputs));
        let cfg_path = tmp.path().join("backend.yaml");
        fs::write(
            &cfg_path,
            format!(
                "command: ['{}']\nsteps:\n  s:\n    command: echo\n",
                rec.join("backend.sh").display()
            ),
        )
        .unwrap();
        guards.push(EnvGuard::set("CRUISE_CONFIG", &cfg_path));
        let cwd = EnvGuard::set("PWD", &proj);
        std::env::set_current_dir(&proj).unwrap();
        (guards, cwd, proj, rec)
    }
}

pub static GLOBAL_PROCESS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// RAII guard that restores a single environment variable on drop.
/// Caller must hold `GLOBAL_PROCESS_LOCK` to ensure no concurrent env access.
/// For struct or tuple fields, store this guard before the lock: fields drop in declaration order.
pub struct EnvGuard {
    key: &'static str,
    prev: Option<String>,
}
impl EnvGuard {
    #[must_use]
    pub fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let prev = std::env::var(key).ok();
        // SAFETY: caller holds GLOBAL_PROCESS_LOCK, so no concurrent env access.
        unsafe { std::env::set_var(key, value) };
        Self { key, prev }
    }
    #[must_use]
    pub fn remove(key: &'static str) -> Self {
        let prev = std::env::var(key).ok();
        // SAFETY: caller holds GLOBAL_PROCESS_LOCK, so no concurrent env access.
        unsafe { std::env::remove_var(key) };
        Self { key, prev }
    }
}
impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: callers must hold GLOBAL_PROCESS_LOCK for the full lifetime of this guard.
        // This is a trusted-caller contract, not a compile-time guarantee.
        // By convention, declare the ProcessLock (from lock_process()) before EnvGuard in
        // the same scope; Rust's reverse-drop order then ensures the lock outlives the guard.
        unsafe {
            if let Some(ref v) = self.prev {
                std::env::set_var(self.key, v);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }
}

/// Clear every configuration override until the returned guards are dropped.
/// The caller must hold the process lock for the guards' entire lifetime.
#[must_use]
pub fn clear_config_override_envs() -> Vec<EnvGuard> {
    crate::config_env::all_override_names()
        .map(EnvGuard::remove)
        .collect()
}

#[cfg(test)]
#[test]
fn config_override_guards_clear_and_restore() {
    let _lock = lock_process();
    let key = crate::config_env::all_override_names()
        .next()
        .unwrap_or_else(|| panic!("there must be at least one override"));
    let _original = EnvGuard::set(key, "test-value");
    {
        let _guards = clear_config_override_envs();
        for name in crate::config_env::all_override_names() {
            assert!(std::env::var_os(name).is_none(), "{name} was not cleared");
        }
    }
    assert_eq!(std::env::var(key).as_deref(), Ok("test-value"));
}

pub struct ProcessLock {
    _guard: std::sync::MutexGuard<'static, ()>,
}

pub fn lock_process() -> ProcessLock {
    let guard = GLOBAL_PROCESS_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if std::env::current_dir().is_err() {
        #[cfg(unix)]
        let _ = std::env::set_current_dir("/");
        #[cfg(windows)]
        let _ = std::env::set_current_dir(
            std::env::var("SYSTEMDRIVE").unwrap_or_else(|_| "C:".into()) + "\\",
        );
    }
    ProcessLock { _guard: guard }
}
#[cfg(test)]
const ISOLATED_TEST_PROBE_ENV: &str = "CRUISE_TEST_PROBE";
#[cfg(test)]
const ISOLATED_TEST_PROBE_RAN: &str = "CRUISE_TEST_PROBE_RAN";

/// Run one ignored test with a child-only PATH, requiring proof that its body ran.
#[cfg(test)]
pub(crate) fn run_isolated_test_with_path(test_name: &str, path: &Path) {
    // Keep cooperative process-wide environment mutations out of the child's inherited env.
    let _lock = lock_process();
    let output = Command::new(std::env::current_exe().unwrap_or_else(|e| panic!("{e}")))
        .args([
            "--exact",
            test_name,
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ISOLATED_TEST_PROBE_ENV, test_name)
        .env("PATH", path)
        .output()
        .unwrap_or_else(|e| panic!("failed to run isolated test {test_name}: {e}"));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "isolated test {test_name} failed:\n{stdout}{stderr}"
    );
    assert!(
        stdout.contains(&format!("{ISOLATED_TEST_PROBE_RAN}:{test_name}")),
        "isolated test {test_name} did not run:\n{stdout}{stderr}"
    );
}

#[cfg(test)]
pub(crate) fn report_isolated_test_probe() {
    let test_name = std::env::var(ISOLATED_TEST_PROBE_ENV)
        .unwrap_or_else(|e| panic!("isolated test probe was not invoked by its parent: {e}"));
    println!("{ISOLATED_TEST_PROBE_RAN}:{test_name}");
}

/// Run a git command in the given directory, panicking if it fails.
///
/// # Panics
///
/// Panics if the git command fails to start or exits with a non-zero status.
pub fn run_git_ok(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        // Git reads only pairs with index < count, so count 0 disables any `GIT_CONFIG_*`
        // pairs inherited from an outer cruise commit guard.
        .env("GIT_CONFIG_COUNT", "0")
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("git command failed to start: {e}"));
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr).trim()
    );
}

/// Initialise a regular git repository with an initial commit in the given directory.
///
/// # Panics
///
/// Panics if any git command or file-system operation fails.
pub fn init_git_repo(dir: &Path) {
    run_git_ok(dir, &["init"]);
    run_git_ok(dir, &["config", "user.email", "test@example.com"]);
    run_git_ok(dir, &["config", "user.name", "Test"]);
    std::fs::write(dir.join("README.md"), "init").unwrap_or_else(|e| panic!("{e:?}"));
    run_git_ok(dir, &["add", "."]);
    run_git_ok(dir, &["commit", "-m", "init"]);
    run_git_ok(dir, &["branch", "-M", "main"]);
}

/// Prepend `dir` to the current `PATH` and return a guard that restores the
/// original value on drop.  Caller must hold `GLOBAL_PROCESS_LOCK`.
///
/// # Panics
///
/// Panics if the resulting path cannot be joined into a valid `OsString`.
#[must_use]
pub fn prepend_to_path(dir: &Path) -> EnvGuard {
    let prev_path = std::env::var_os("PATH");
    let mut paths = vec![dir.to_path_buf()];
    if let Some(ref existing) = prev_path {
        paths.extend(std::env::split_paths(existing));
    }
    let joined = std::env::join_paths(&paths).unwrap_or_else(|e| panic!("{e}"));
    EnvGuard::set("PATH", joined)
}

/// Argument that makes a stub written by [`write_executable_script`] exit
/// immediately, so the installer can prove the image is executable without
/// triggering any of the stub's real behaviour.
#[cfg(unix)]
const EXEC_PROBE_FLAG: &str = "--cruise-exec-probe";

/// Write `script` to `path` as a `0o755` executable and return only once the
/// file can actually be executed.
///
/// On Linux, `execve` fails with `ETXTBSY` ("Text file busy") while any
/// process holds the image open for writing. Tests are parallel threads of one
/// process, so a thread that forks while another thread is writing a stub
/// inherits that writable descriptor, and the exec of that stub fails until
/// the forked child reaches its own exec. That is why a stub test can fail
/// with "Text file busy" even though nothing shares the stub.
///
/// Publishing by rename is not sufficient on its own: a standalone C
/// reproduction of the real pattern (each thread installs its own stub, then
/// forks and execs it) still recorded failures with rename, because the
/// inherited descriptor follows the inode rather than the name. Retrying the
/// exec is what converges, so this installs the stub and then probes it with
/// [`EXEC_PROBE_FLAG`] until the kernel accepts the image. In that
/// reproduction the probe took `ETXTBSY` from roughly 6 failures per 2400
/// spawns to zero.
///
/// The probe is side-effect free: a guard clause inserted after the shebang
/// exits before the body runs, so callers can assert on whatever the stub
/// records for its real invocations.
///
/// # Panics
///
/// Panics if writing, setting permissions, or renaming the script fails, or if
/// the stub is still unexecutable after the retry budget.
#[cfg(unix)]
pub fn write_executable_script(path: &Path, script: &str) {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    // Insert the probe guard directly after the shebang so it runs before any
    // of the stub's own behaviour (recording argv, reading stdin, sleeping).
    let guarded = match script.split_once('\n') {
        Some((shebang, body)) if shebang.starts_with("#!") => {
            format!("{shebang}\ncase \"${{1:-}}\" in {EXEC_PROBE_FLAG}) exit 0 ;; esac\n{body}")
        }
        _ => panic!("stub script must start with a shebang line: {script:?}"),
    };

    let staging = path.with_extension(format!("tmp{}", std::process::id()));
    {
        let mut file = std::fs::File::create(&staging).unwrap_or_else(|e| panic!("{e:?}"));
        file.write_all(guarded.as_bytes())
            .unwrap_or_else(|e| panic!("{e:?}"));
        file.sync_all().unwrap_or_else(|e| panic!("{e:?}"));
        // The handle must be closed before the rename publishes the path.
    }
    std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|e| panic!("{e:?}"));
    std::fs::rename(&staging, path).unwrap_or_else(|e| panic!("{e:?}"));

    // ETXTBSY is transient: it lasts only until every forked child that
    // inherited the writable descriptor reaches its own exec.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let probe = Command::new(path)
            .arg(EXEC_PROBE_FLAG)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        match probe {
            Ok(_) => return,
            Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{} stayed unexecutable (ETXTBSY) past the retry budget",
                    path.display()
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(err) => panic!("probing {} failed: {err:?}", path.display()),
        }
    }
}

/// Install a minimal `gh` stub that exits 0 for `--version` and 1 for
/// everything else.  Used to simulate an installed `gh` CLI that passes the
/// preflight check.
///
/// # Panics
///
/// Panics if writing the script file or setting permissions fails.
#[cfg(unix)]
pub fn install_version_only_gh(bin_dir: &Path) {
    let script = concat!(
        "#!/bin/sh\n",
        "if [ \"$1\" = \"--version\" ]; then\n",
        "  printf 'gh version test\\n'\n",
        "  exit 0\n",
        "fi\n",
        "exit 1\n",
    );
    write_executable_script(&bin_dir.join("gh"), script);
}

/// Install and prepend a Jcode executable that exits without contacting a provider.
/// The returned guard restores PATH on drop. Caller must hold `GLOBAL_PROCESS_LOCK`.
///
/// # Panics
///
/// Panics if the executable directory or stub script cannot be created.
#[cfg(unix)]
#[must_use]
pub fn install_exiting_jcode_stub(bin_dir: &Path) -> EnvGuard {
    std::fs::create_dir_all(bin_dir).unwrap_or_else(|error| panic!("{error}"));
    write_executable_script(&bin_dir.join("jcode"), "#!/bin/sh\nexit 1\n");
    prepend_to_path(bin_dir)
}

/// Extract the error message from a `Result`, panicking if it was `Ok`.
///
/// # Panics
///
/// Panics if the result is `Ok`.
pub fn err_string<T: std::fmt::Debug>(result: crate::error::Result<T>) -> String {
    match result {
        Ok(v) => panic!("expected Err, got Ok({v:?})"),
        Err(err) => err.to_string(),
    }
}

/// A workflow config whose group `review` has a configurable `max_retries`,
/// used to probe the group retry-budget fail-fast validation (a group's
/// `max_retries` ("R") must not exceed the effective global loop-protection
/// ceiling ("G")). `max_retries: 5` is unreachable under the default ceiling
/// of 3.
#[must_use]
pub fn group_retry_budget_config_with(max_retries: usize) -> String {
    format!(
        r"
command:
  - cat
groups:
  review:
    max_retries: {max_retries}
    steps:
      simplify:
        command: |
          printf simplify
steps:
  edit:
    command: |
      printf direct > out.txt
  review-pass:
    group: review
"
    )
}

/// A workflow config with a flat step cycle that mixes one unsafe conditional
/// back-edge (`c` jumps back to `a` on `if.file-changed`) with unconditional
/// sequential edges. Once the back-edge has fired G times, the sequential
/// edges need a G+1th traversal and hit `LoopProtection`, regardless of G.
#[must_use]
pub fn mixed_conditional_cycle_config() -> String {
    r"
command:
  - cat
steps:
  a:
    command: |
      printf a > out.txt
  b:
    command: |
      printf b > out.txt
  c:
    command: |
      printf c > out.txt
    if:
      file-changed: a
"
    .to_string()
}

/// Create a minimal `Planned` session for use in tests.
#[must_use]
pub fn make_session(id: &str, base_dir: &Path) -> SessionState {
    let mut session = SessionState::new(
        id.to_string(),
        PathBuf::from(base_dir),
        SessionConfigRef::File {
            path: PathBuf::from(base_dir).join("cruise.yaml"),
        },
        "test task".to_string(),
    );
    session.phase = SessionPhase::Planned;
    session
}

/// Set up a fake HOME directory for tests.
///
/// Returns a list of `EnvGuard`s that restore the original values on drop.
/// Caller must hold [`lock_process`] for the lifetime of the returned guards.
#[cfg(unix)]
#[must_use]
pub fn set_fake_home(path: &Path) -> Vec<EnvGuard> {
    vec![
        EnvGuard::set("HOME", path.as_os_str()),
        EnvGuard::remove("XDG_CONFIG_HOME"),
        EnvGuard::remove("XDG_DATA_HOME"),
        EnvGuard::remove("XDG_STATE_HOME"),
        EnvGuard::remove("CRUISE_CONFIG"),
    ]
}

#[cfg(windows)]
#[must_use]
pub fn set_fake_home(path: &Path) -> Vec<EnvGuard> {
    vec![
        EnvGuard::remove("HOME"),
        EnvGuard::set("USERPROFILE", path.as_os_str()),
        EnvGuard::remove("APPDATA"),
        EnvGuard::remove("LOCALAPPDATA"),
        EnvGuard::remove("XDG_CONFIG_HOME"),
        EnvGuard::remove("XDG_DATA_HOME"),
        EnvGuard::remove("XDG_STATE_HOME"),
        EnvGuard::remove("CRUISE_CONFIG"),
    ]
}

#[cfg(all(test, unix))]
mod tests {
    use super::{EnvGuard, init_git_repo, lock_process, run_git_ok};

    /// A `reference-transaction` hook that rejects every ref update, mimicking the
    /// cruise commit guard's hook without depending on its implementation.
    fn install_rejecting_hook(hooks_dir: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;

        std::fs::create_dir_all(hooks_dir).unwrap_or_else(|e| panic!("{e:?}"));
        let hook = hooks_dir.join("reference-transaction");
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap_or_else(|e| panic!("{e:?}"));
        let mut perms = std::fs::metadata(&hook)
            .unwrap_or_else(|e| panic!("{e:?}"))
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&hook, perms).unwrap_or_else(|e| panic!("{e:?}"));
    }

    #[test]
    fn run_git_ok_ignores_an_inherited_commit_guard_hooks_path() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e:?}"));
        let hooks_dir = dir.path().join("guard-hooks");
        install_rejecting_hook(&hooks_dir);
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap_or_else(|e| panic!("{e:?}"));

        let _lock = lock_process();
        let _count = EnvGuard::set("GIT_CONFIG_COUNT", "1");
        let _key = EnvGuard::set("GIT_CONFIG_KEY_0", "core.hooksPath");
        let _value = EnvGuard::set("GIT_CONFIG_VALUE_0", hooks_dir.as_os_str());

        // init_git_repo / run_git_ok must be unaffected and reach a real commit.
        init_git_repo(&repo);
        run_git_ok(&repo, &["rev-parse", "--verify", "HEAD"]);
    }
}
