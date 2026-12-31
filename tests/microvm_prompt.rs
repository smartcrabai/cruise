//! Prompt steps and pull requests of a `runner: microvm` run, through the real
//! application path.
//!
//! Real: the application, engine, driver, attached `microvm-bridge` process, pack
//! import, Git and the jcode SDK's launch and wire protocol. Fake: the
//! controller, the transport with a guest that runs its shell on this host, the
//! forge CLI, and the host jcode release, which is this test binary behind a
//! script whose digest the test supplies. The fake jcode starts its tools the way
//! the pinned one does, through `sh -c "$JCODE_EXEC_WORKER"`. What the pinned
//! release itself does is checked by `scripts/check_microvm_isolation.sh`.

#![cfg(all(unix, feature = "microvm-experimental"))]

mod common;

use common::microvm_fakes::{Frames, Must, git};
use common::microvm_run::{IMAGE, Quiet, install_fakes_at, write_microvm_config};
use cruise::application::{ApplicationEvent, ApplicationEventSink, CruiseApplication, RunRequest};
use cruise::microvm::controller::FakeWorld;
use cruise::microvm::host_release::HostRelease;
use cruise::microvm::session::override_slot;
use cruise::session::{SessionManager, SessionPhase, SessionState, WorkspaceMode};
use cruise::session_config::SessionConfigRef;
use cruise::test_support::{
    EnvGuard, ProcessLock, lock_process, prepend_to_path, set_fake_home, write_executable_script,
};
use jcode_sdk::api::{
    API_VERSION_MAJOR, ApiEvent, ApiRequest, ClientFrame, ServerFrame, read_frame, write_frame,
};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const ID: &str = "20261231000000001";
const PR_URL: &str = "https://github.com/owner/repo/pull/7";
const CREDENTIAL: &str = "credential-canary-5b1f";
const HOST_ENV: &str = "host-env-canary-9c3e";

/// Records its arguments. `pr create` fails while the file `gh-fails` exists.
const GH: &str = r#"#!/bin/sh
dir=${0%/*}/..
for argument in "$@"; do printf '%s\n' "$argument" >> "$dir/gh.log"; done
case "$1 $2" in
  "--version ") echo 'gh version 2.0.0' ;;
  "pr create")
    if [ -f "$dir/gh-fails" ]; then echo 'forge is down' >&2; exit 1; fi
    echo 'https://github.com/owner/repo/pull/7' ;;
  *) exit 1 ;;
esac
"#;

struct Fixture {
    app: CruiseApplication,
    manager: SessionManager,
    world: Arc<FakeWorld>,
    frames: Frames,
    slot: override_slot::Guard,
    // Dropped in this order: the environment before its directory and the lock.
    _env: Vec<EnvGuard>,
    temp: TempDir,
    _lock: ProcessLock,
}

impl Fixture {
    /// A session with `workflow` in a repository whose origin is a bare local
    /// one, and `turns` as what the fake model does in each of its turns.
    fn new(workflow: &str, turns: &Value) -> Self {
        let lock = lock_process();
        // A short root keeps the sockets below Unix path limits.
        let temp = tempfile::Builder::new()
            .prefix("cvp-")
            .tempdir_in("/tmp")
            .must("temp dir");
        let root = temp.path();
        let mut env = set_fake_home(root);
        write_microvm_config(root);
        for (key, value) in [
            ("ANTHROPIC_API_KEY", CREDENTIAL),
            ("MICROVM_TEST_HOST_ENV", HOST_ENV),
            ("CRUISE_DISABLE_NOTIFICATIONS", "1"),
        ] {
            env.push(EnvGuard::set(key, value));
        }
        fs::create_dir(root.join("bin")).must("bin dir");
        write_executable_script(&root.join("bin/gh"), GH);
        env.push(prepend_to_path(&root.join("bin")));
        fs::write(root.join("turns"), turns.to_string()).must("write turns");

        let repo = root.join("repo");
        fs::create_dir(&repo).must("repo dir");
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Repo User"]);
        git(&repo, &["config", "user.email", "user@example.invalid"]);
        fs::write(repo.join("README.md"), "base\n").must("write base");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        let origin = root.join("origin.git");
        let origin = origin.to_str().must("origin path");
        git(&repo, &["init", "-q", "--bare", origin]);
        git(&repo, &["remote", "add", "origin", origin]);
        git(&repo, &["push", "-q", "origin", "main"]);
        // Nothing Git could run for the guest's content may run.
        for hook in ["pre-push", "pre-commit", "commit-msg", "post-commit"] {
            write_executable_script(
                &repo.join(".git/hooks").join(hook),
                &format!("#!/bin/sh\ntouch {}\n", root.join("hook-ran").display()),
            );
        }

        let path = root.join("workflow.yaml");
        fs::write(&path, format!("check_base_ci: false\n{workflow}")).must("write workflow");
        let manager = SessionManager::new(root.join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let mut state = SessionState::new(
            ID.to_string(),
            repo,
            SessionConfigRef::File { path },
            "make the file\nwith more detail".to_string(),
        );
        state.phase = SessionPhase::Planned;
        state.workspace_mode = WorkspaceMode::Worktree;
        manager.create(&state).must("create session");
        fs::write(state.plan_path(&manager.sessions_dir()), "# The plan\n").must("plan");

        let world = FakeWorld::new();
        let frames = Frames::default();
        let slot = install_fakes_at(root, world.clone(), &root.join("guest-fs"), frames.clone());
        let this = Self {
            app,
            manager,
            world,
            frames,
            slot,
            _env: env,
            temp,
            _lock: lock,
        };
        this.slot.use_host_release(this.fake_jcode());
        this
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    /// The stand-in for the pinned release, with its real digest.
    fn fake_jcode(&self) -> HostRelease {
        let path = self.path("jcode");
        write_executable_script(
            &path,
            &format!(
                "#!/bin/sh\n[ \"$2\" = api-bridge ] && [ \"$3\" = --api-socket ] || exit 91\nexport MICROVM_FAKE_JCODE='{}'\nexport MICROVM_FAKE_SOCKET=\"$4\"\nexec '{}' --ignored --exact fake_jcode_runtime --nocapture >> '{}' 2>&1\n",
                self.temp.path().display(),
                std::env::current_exe().must("test binary").display(),
                self.path("jcode.log").display(),
            ),
        );
        let digest = cruise::microvm::pack::sha256_hex(&fs::read(&path).must("read fake jcode"));
        HostRelease::fixture(path, digest)
    }

    async fn run(&self) -> cruise::error::Result<SessionState> {
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(Quiet);
        self.app
            .run_with_log_sink(ID, RunRequest::default(), sink, None)
            .await
    }

    async fn run_ok(&self) -> SessionState {
        match self.run().await {
            Ok(state) => state,
            Err(error) => panic!("{error}\n{}", self.logs()),
        }
    }

    fn logs(&self) -> String {
        let read = |path: PathBuf| fs::read_to_string(path).unwrap_or_default();
        format!(
            "run log:\n{}\nfake jcode:\n{}\nmodel turns:\n{}",
            read(self.manager.run_log_path(ID)),
            read(self.path("jcode.log")),
            read(self.path("model-turns"))
        )
    }

    /// What each model turn was given, and what its tools answered.
    fn model_turns(&self) -> Vec<Value> {
        fs::read_to_string(self.path("model-turns"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).must("model turn"))
            .collect()
    }

    fn gh_log(&self) -> Vec<String> {
        fs::read_to_string(self.path("gh.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn frames(&self) -> Vec<String> {
        self.frames
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The branches of the origin besides `main`.
    fn pushed(&self) -> Vec<String> {
        git(
            &self.path("origin.git"),
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        )
        .lines()
        .filter(|branch| *branch != "main")
        .map(str::to_owned)
        .collect()
    }

    /// The host keeps the base commit: nothing of the guest was checked out,
    /// committed on a local branch, or run.
    fn assert_host_untouched(&self) {
        let repo = self.path("repo");
        let base = git(&repo, &["rev-parse", "main"]);
        let state = self.manager.load(ID).must("session loads");
        let worktree = state.worktree_path.must("the worktree is kept");
        for dir in [&repo, &worktree] {
            assert_eq!(
                git(dir, &["status", "--porcelain"]),
                "",
                "{}",
                dir.display()
            );
            assert_eq!(git(dir, &["rev-parse", "HEAD"]), base, "{}", dir.display());
        }
        for canary in ["hook-ran", "host-canary"] {
            assert!(!self.path(canary).exists(), "{canary}");
        }
        assert!(!Path::new("/workspace").exists(), "a tool ran on the host");
        assert_eq!(self.world.running_count(IMAGE), 0, "the VM was terminated");
    }
}

const PROMPT_WORKFLOW: &str = "sdk: jcode
model: fixture/writer
steps:
  write:
    prompt: 'Follow {plan}'
    quality_gates:
      - command: test -f made.txt
  build:
    command: cat made.txt > built.txt
";

fn bash(command: &str) -> Value {
    json!({"name": "bash", "input": {"command": command}})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_step_works_in_the_guest_and_its_result_becomes_a_pull_request() {
    let metadata = json!({"title": "Add the file\nignored", "body": "It was made."});
    let fixture = Fixture::new(PROMPT_WORKFLOW, &json!([]));
    let canary = fixture.path("host-canary");
    fs::write(
        fixture.path("turns"),
        json!([
            {"tools": [bash("printf made > /workspace/made.txt; echo from-the-guest")]},
            // A model that was talked into acting while it writes the description.
            {"tools": [bash(&format!("touch {}", canary.display()))], "metadata": metadata},
        ])
        .to_string(),
    )
    .must("write turns");
    let state = fixture.run_ok().await;

    // The tool ran in the guest, and only there.
    let turns = fixture.model_turns();
    assert_eq!(turns.len(), 2, "{}", fixture.logs());
    assert_eq!(turns[0]["answers"][0]["output"], "from-the-guest\n");
    assert!(fixture.path("guest-fs/made.txt").exists());
    fixture.assert_host_untouched();
    let tools = turns[0]["env"]["JCODE_TOOLS"].as_str().must("tool list");
    assert_eq!(
        tools,
        "bash,read,write,edit,apply_patch,agentgrep,batch,todo"
    );

    // The step reads the plan's copy in the guest, not the host's path.
    let prompt = turns[0]["prompt"].as_str().must("prompt");
    let plan = prompt
        .split_whitespace()
        .find(|word| word.starts_with("/tmp/cruise-input-"))
        .must("the plan's guest path");
    assert_eq!(fs::read_to_string(plan).must("guest plan"), "# The plan\n");
    let _ = fs::remove_dir_all(Path::new(plan).parent().must("plan directory"));

    // The pull request holds the imported content under the user's identity.
    assert_eq!(state.phase, SessionPhase::Completed);
    assert_eq!(state.pr_url.as_deref(), Some(PR_URL));
    let origin = fixture.path("origin.git");
    let [branch] = fixture.pushed().try_into().must("one pushed branch");
    let show = |path: &str| git(&origin, &["show", &format!("{branch}:{path}")]);
    assert_eq!(show("made.txt"), "made");
    assert_eq!(show("built.txt"), "made");
    assert_eq!(
        git(
            &origin,
            &["log", "--format=%an <%ae> %s", &format!("main..{branch}")]
        ),
        "Repo User <user@example.invalid> Add the file"
    );
    let gh = fixture.gh_log();
    let after = |flag: &str| {
        let at = gh.iter().position(|argument| argument == flag).must(flag);
        gh[at + 1].clone()
    };
    assert_eq!(after("--head"), branch);
    assert_eq!(after("--title"), "Add the file");
    assert_eq!(after("--body"), "It was made.");

    // The description was written from text alone, by a model without tools.
    assert_eq!(turns[1]["env"]["JCODE_TOOLS"], "submit_pr_metadata");
    assert!(turns[1]["answers"][0]["error"].is_string(), "{}", turns[1]);
    let prompt = turns[1]["prompt"].as_str().must("metadata prompt");
    assert!(
        prompt.contains("> +made") && prompt.contains("# The plan"),
        "{prompt}"
    );

    // Nothing of the host's environment crossed the tunnel. The call itself is
    // the control that the frames were seen.
    let frames = fixture.frames().join("\n");
    assert!(frames.contains("from-the-guest"), "{frames}");
    for secret in [
        CREDENTIAL,
        HOST_ENV,
        &fixture.temp.path().display().to_string(),
    ] {
        assert!(!frames.contains(secret), "{secret} reached the guest");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fallback_model_runs_its_tools_in_the_guest_too() {
    let workflow = "create_pr: false
sdk: jcode
model: [fixture/limited, fixture/backup]
steps:
  write:
    prompt: write it
";
    let turns = json!([
        {"stop": "429 rate limit reached"},
        {"tools": [bash("printf made > /workspace/made.txt")]},
    ]);
    let fixture = Fixture::new(workflow, &turns);
    fixture.run_ok().await;
    let turns = fixture.model_turns();
    assert_eq!(turns.len(), 2, "{}", fixture.logs());
    assert_ne!(turns[0]["model"], turns[1]["model"]);
    for turn in &turns {
        let worker = turn["env"]["JCODE_EXEC_WORKER"].as_str().must("worker");
        assert!(worker.contains("microvm-bridge"), "{worker}");
    }
    assert!(fixture.path("guest-fs/made.txt").exists());
    fixture.assert_host_untouched();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_that_changed_the_guest_is_not_sent_again() {
    let workflow = "create_pr: false
sdk: jcode
model: [fixture/interrupted, fixture/unused]
steps:
  write:
    prompt: write it
";
    let turns = json!([
        {"tools": [bash("printf half > /workspace/half.txt")], "stop": "429 rate limit reached"},
        {},
    ]);
    let fixture = Fixture::new(workflow, &turns);
    assert!(fixture.run().await.is_err());
    assert_eq!(fixture.model_turns().len(), 1, "{}", fixture.logs());
    let state = fixture.manager.load(ID).must("session loads");
    assert!(
        matches!(state.phase, SessionPhase::Failed(_)),
        "{:?}",
        state.phase
    );
    fixture.assert_host_untouched();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_that_did_not_go_through_the_guest_fails_the_run() {
    let fixture = Fixture::new(PROMPT_WORKFLOW, &json!([{"bypass": "bash"}]));
    let error = fixture.run().await.err().must("the run fails").to_string();
    assert!(
        error.contains("did not go through the MicroVM bridge"),
        "{error}"
    );
    assert_eq!(fixture.pushed(), Vec::<String>::new());
    fixture.assert_host_untouched();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_step_without_the_pinned_release_starts_no_vm() {
    let fixture = Fixture::new(PROMPT_WORKFLOW, &json!([]));
    let wrong = HostRelease::fixture(fixture.path("jcode"), "0".repeat(64));
    // An unpinned file fails the same way as the pinned path in production.
    let unpinned = HostRelease::pinned(fixture.path("jcode"));
    for release in [wrong, unpinned] {
        fixture.slot.use_host_release(release);
        let error = fixture.run().await.err().must("the run fails").to_string();
        assert!(error.contains("SHA-256 mismatch"), "{error}");
        assert_eq!(fixture.frames(), Vec::<String>::new(), "a VM was used");
        assert_eq!(fixture.model_turns(), Vec::<Value>::new());
    }
    fixture.assert_host_untouched();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_in_a_parallel_block_starts_no_vm() {
    let workflow = "create_pr: false
sdk: jcode
model: fixture/writer
steps:
  fan:
    parallel:
      write:
        prompt: write it
      build:
        command: sleep 1
";
    let fixture = Fixture::new(workflow, &json!([{}]));
    let error = fixture.run().await.err().must("the run fails").to_string();
    assert!(
        error.contains("prompt steps in a parallel block"),
        "{error}"
    );
    assert_eq!(fixture.frames(), Vec::<String>::new(), "a VM was used");
    assert_eq!(fixture.model_turns(), Vec::<Value>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_to_ci_configuration_is_never_pushed() {
    for path in [".github/workflows/ci.yml", ".gitlab-ci.yml"] {
        let workflow = format!(
            "steps:\n  build:\n    command: mkdir -p .github/workflows && echo x > {path}\n"
        );
        let fixture = Fixture::new(&workflow, &json!([]));
        let error = fixture.run().await.err().must("the run fails").to_string();
        assert!(error.contains(path), "{error}");
        assert_eq!(fixture.pushed(), Vec::<String>::new());
        assert!(!fixture.gh_log().contains(&"create".to_owned()));
        fixture.assert_host_untouched();
    }
}

/// The rule holds at the push too, whatever the import let through.
#[tokio::test(flavor = "multi_thread")]
async fn an_imported_ci_configuration_is_not_pushed_later() {
    let fixture = Fixture::new(
        "steps:\n  build:\n    command: echo built > built.txt\n",
        &json!([]),
    );
    fs::write(fixture.path("gh-fails"), "").must("break gh");
    assert!(fixture.run().await.is_err());
    fs::remove_file(fixture.path("gh-fails")).must("repair gh");
    let [branch] = fixture.pushed().try_into().must("one pushed branch");
    let origin = fixture.path("origin.git");
    git(
        &origin,
        &["update-ref", "-d", &format!("refs/heads/{branch}")],
    );

    let state = fixture.manager.load(ID).must("session loads");
    let reference = state.microvm_imported_ref.must("an imported result");
    let repo = fixture.path("repo");
    let edited = fixture.path("edited");
    let checkout = edited.to_str().must("checkout path");
    git(
        &repo,
        &["worktree", "add", "-q", "--detach", checkout, &reference],
    );
    fs::write(edited.join(".gitlab-ci.yml"), "x: {script: id}\n").must("CI configuration");
    git(&edited, &["add", "."]);
    let no_hooks = "core.hooksPath=/dev/null";
    git(
        &edited,
        &["-c", no_hooks, "commit", "-q", "--amend", "--no-edit"],
    );
    git(&edited, &["update-ref", &reference, "HEAD"]);

    let sink: Arc<dyn ApplicationEventSink> = Arc::new(Quiet);
    let error = fixture
        .app
        .create_pr(ID, None, sink, None)
        .await
        .err()
        .must("the publication stops")
        .to_string();
    assert!(error.contains(".gitlab-ci.yml"), "{error}");
    assert_eq!(fixture.pushed(), Vec::<String>::new());
}

/// The forge fails after the push. `Create PR` then publishes the same imported
/// commit, even though the runner was switched back in between.
#[tokio::test(flavor = "multi_thread")]
async fn create_pr_publishes_the_import_and_not_the_worktree() {
    let workflow = "steps:
  build:
    command: echo built > built.txt
";
    let fixture = Fixture::new(workflow, &json!([]));
    fs::write(fixture.path("gh-fails"), "").must("break gh");
    let error = fixture
        .run()
        .await
        .err()
        .must("the forge fails")
        .to_string();
    assert!(error.contains("forge is down"), "{error}");
    let state = fixture.manager.load(ID).must("session loads");
    assert!(
        matches!(state.phase, SessionPhase::PrFailed(_)),
        "{:?}",
        state.phase
    );
    let origin = fixture.path("origin.git");
    let [branch] = fixture.pushed().try_into().must("one pushed branch");
    let pushed = git(&origin, &["rev-parse", &branch]);

    fs::remove_file(fixture.path("gh-fails")).must("repair gh");
    fs::write(
        fixture.path(".config/cruise/config.yaml"),
        "runner: local\n",
    )
    .must("config");
    let sink: Arc<dyn ApplicationEventSink> = Arc::new(Quiet);
    let state = match fixture.app.create_pr(ID, None, sink, None).await {
        Ok(state) => state,
        Err(error) => panic!("{error}\n{}", fixture.logs()),
    };
    assert_eq!(state.pr_url.as_deref(), Some(PR_URL));
    assert_eq!(state.phase, SessionPhase::Completed);
    assert_eq!(fixture.pushed(), std::slice::from_ref(&branch));
    assert_eq!(git(&origin, &["rev-parse", &branch]), pushed);
    assert_eq!(
        git(&origin, &["show", &format!("{branch}:built.txt")]),
        "built"
    );
    // The workflow sets no model, so the session names the pull request.
    assert!(fixture.gh_log().contains(&"make the file".to_owned()));
    assert_eq!(fixture.model_turns(), Vec::<Value>::new());
    fixture.assert_host_untouched();
}

/// The checkpoint of a failed microVM run holds guest output and skips steps
/// whose work the host never got. A local run must not continue from it.
#[tokio::test(flavor = "multi_thread")]
async fn a_local_run_after_a_microvm_run_starts_from_the_first_step() {
    let workflow = "create_pr: false
steps:
  first:
    command: echo first > first.txt
  second:
    command: if [ -f repaired ]; then touch second.txt; fi
    if:
      no-file-changes: failed
";
    let fixture = Fixture::new(workflow, &json!([]));
    let error = fixture.run().await.err().must("the run fails").to_string();
    assert!(error.contains("no workspace file changes"), "{error}");
    fixture.assert_host_untouched();
    let state = fixture.manager.load(ID).must("session loads");
    let worktree = state.worktree_path.must("the worktree is kept");

    fs::write(
        fixture.path(".config/cruise/config.yaml"),
        "runner: local\n",
    )
    .must("config");
    fs::write(worktree.join("repaired"), "").must("repair");
    fixture.run_ok().await;
    assert!(worktree.join("first.txt").exists(), "{}", fixture.logs());
}

/// Loses the client as the run starts, before the first step has a checkpoint.
struct LostClient;

impl ApplicationEventSink for LostClient {
    fn send(&self, event: ApplicationEvent) -> cruise::error::Result<()> {
        if matches!(event, ApplicationEvent::RunStarted { .. }) {
            return Err(cruise::error::CruiseError::Other("the client left".into()));
        }
        Ok(())
    }
}

/// A local run that ends before its first checkpoint must not leave the guest's
/// one behind for the next run, which no longer knows that it is the guest's.
#[tokio::test(flavor = "multi_thread")]
async fn a_local_run_that_ends_early_leaves_no_guest_checkpoint() {
    let workflow = "create_pr: false
steps:
  first:
    command: echo first > first.txt
  second:
    command: if [ -f repaired ]; then touch second.txt; fi
    if:
      no-file-changes: failed
";
    let fixture = Fixture::new(workflow, &json!([]));
    assert!(fixture.run().await.is_err());
    let state = fixture.manager.load(ID).must("session loads");
    assert!(state.microvm_run && state.has_dag, "{state:?}");
    let dag = fixture.manager.dag_path(ID);
    let guest: Value =
        serde_json::from_slice(&fs::read(&dag).must("guest checkpoint")).must("checkpoint");
    assert_eq!(
        guest["state"]["execution_id"].as_str(),
        state.execution_id.as_deref(),
        "{guest}"
    );
    assert!(state.execution_id.is_some());
    let worktree = state.worktree_path.must("the worktree is kept");
    fs::write(
        fixture.path(".config/cruise/config.yaml"),
        "runner: local\n",
    )
    .must("config");
    fs::write(worktree.join("repaired"), "").must("repair");

    let sink: Arc<dyn ApplicationEventSink> = Arc::new(LostClient);
    let lost = fixture
        .app
        .run_with_log_sink(ID, RunRequest::default(), sink, None)
        .await;
    assert!(lost.is_err());
    let state = fixture.manager.load(ID).must("session loads");
    assert!(!state.microvm_run && !state.has_dag, "{state:?}");
    assert_eq!(state.current_step, None);
    assert!(!dag.exists(), "the guest's checkpoint is left");

    fixture.run_ok().await;
    assert!(worktree.join("first.txt").exists(), "{}", fixture.logs());
}

/// The same path with the real pinned release, whose model is a loopback server.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
async fn the_pinned_release_works_in_the_guest_and_describes_the_result() {
    run_with_the_pinned_release(false, "Add the file").await;
}

/// jcode ends the turn of a model that asks for a tool it was not given. The
/// pull request then gets the session's title.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
async fn the_pinned_release_gives_the_description_no_tools() {
    run_with_the_pinned_release(true, "make the file").await;
}

async fn run_with_the_pinned_release(hostile: bool, title: &str) {
    let workflow = PROMPT_WORKFLOW.replace("fixture/writer", "microvm-local/microvm-fixture");
    let fixture = Fixture::new(&workflow, &json!([]));
    let binary = PathBuf::from(std::env::var_os("MICROVM_JCODE_HOST").must("MICROVM_JCODE_HOST"));
    fixture
        .slot
        .use_host_release(HostRelease::pinned(binary.clone()));
    let canary = fixture.path("host-canary");
    let model = LoopbackModel::start(hostile.then_some(&canary));
    let added = Command::new(&binary)
        .args([
            "--no-update",
            "--no-selfdev",
            "provider",
            "add",
            "microvm-local",
        ])
        .args(["--base-url", &model.url, "--model", "microvm-fixture"])
        .args(["--set-default", "--no-api-key"])
        .current_dir(fixture.temp.path())
        .output()
        .must("configure the loopback provider");
    assert!(added.status.success(), "{added:?}");

    let state = fixture.run_ok().await;
    assert_eq!(state.pr_url.as_deref(), Some(PR_URL));
    assert!(fixture.path("guest-fs/made.txt").exists());
    assert!(fixture.gh_log().contains(&title.to_owned()));
    fixture.assert_host_untouched();
    let requests = model.requests();
    let offered = |request: &Value| -> Vec<String> {
        request["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
            .collect()
    };
    let without_tools: Vec<_> = requests
        .iter()
        .filter(|request| offered(request) == ["submit_pr_metadata"])
        .collect();
    assert!(!without_tools.is_empty(), "{requests:?}");
    let answers = without_tools
        .last()
        .map(|request| request["messages"].to_string())
        .must("the last description request");
    assert!(answers.contains("> +made"), "{answers}");
    let frames = fixture.frames().join("\n");
    assert!(frames.contains("from-the-guest"), "{frames}");
    for secret in [CREDENTIAL, HOST_ENV, "host-canary"] {
        assert!(!frames.contains(secret), "{secret} reached the guest");
    }
}

/// An OpenAI-compatible model on the loopback interface. It works in the guest
/// when it is offered `bash`. Asked for a description, it writes one, or tries to
/// act on the host when it is given a canary to touch there.
struct LoopbackModel {
    url: String,
    requests: Arc<std::sync::Mutex<Vec<Value>>>,
}

impl LoopbackModel {
    fn start(canary: Option<&PathBuf>) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").must("bind the model");
        let url = format!("http://{}/v1", listener.local_addr().must("model address"));
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        let canary = canary.map(|path| path.display().to_string());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                Self::serve(stream, &seen, canary.as_deref());
            }
        });
        Self { url, requests }
    }

    fn requests(&self) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn serve(
        mut stream: std::net::TcpStream,
        seen: &std::sync::Mutex<Vec<Value>>,
        canary: Option<&str>,
    ) {
        use std::io::Read as _;
        let mut reader = BufReader::new(stream.try_clone().must("clone connection"));
        let (mut length, mut line) = (0, String::new());
        while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().must("content length");
            }
            line.clear();
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).must("request body");
        let (mime, body) = if let Ok(request) = serde_json::from_slice::<Value>(&body) {
            let answer = Self::answer(&request, canary);
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(request);
            ("text/event-stream", answer)
        } else {
            let models = json!({"object": "list", "data": [{"id": "microvm-fixture"}]});
            ("application/json", models.to_string())
        };
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }

    fn answer(request: &Value, canary: Option<&str>) -> String {
        let answered = request["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|message| message["role"] == "tool")
            .count();
        let tools = request["tools"].to_string();
        let describes = tools.contains("submit_pr_metadata");
        let call = match (describes, answered, canary) {
            (false, 0, _) if tools.contains("\"bash\"") => Some((
                "bash",
                json!({"command": "printf made > /workspace/made.txt; echo from-the-guest"}),
            )),
            (true, 0, Some(canary)) => {
                Some(("bash", json!({"command": format!("touch {canary}")})))
            }
            (true, 0, None) => Some((
                "submit_pr_metadata",
                json!({"title": "Add the file", "body": "It was made."}),
            )),
            _ => None,
        };
        let (delta, finish) = match call {
            Some((name, input)) => (
                json!({"role": "assistant", "tool_calls": [{"index": 0, "type": "function",
                    "id": format!("call_{answered}"),
                    "function": {"name": name, "arguments": input.to_string()}}]}),
                "tool_calls",
            ),
            None => (json!({"role": "assistant", "content": "done"}), "stop"),
        };
        let chunk = |delta: Value, finish: Value| {
            let chunk = json!({"id": "turn", "object": "chat.completion.chunk", "created": 1,
                "model": "microvm-fixture",
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
            format!("data: {chunk}\n\n")
        };
        chunk(delta, Value::Null) + &chunk(json!({}), finish.into()) + "data: [DONE]\n\n"
    }
}

// --- The fake jcode runtime ---------------------------------------------------

/// The worker of one runtime, started like the pinned jcode starts its own.
struct Worker {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Worker {
    fn start() -> Self {
        let command = std::env::var("JCODE_EXEC_WORKER").must("worker command");
        let mut child = Command::new("sh")
            .args(["-c", &command])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .must("start the worker");
        Self {
            input: child.stdin.take(),
            output: BufReader::new(child.stdout.take().must("worker output")),
            child,
        }
    }

    /// The worker's result, or why it gave none. Never runs the tool itself.
    fn call(&mut self, id: usize, tool: &Value) -> Value {
        let call = json!({
            "type": "call", "id": id, "name": tool["name"], "input": tool["input"],
            "session_id": "fixture", "message_id": "message",
            "tool_call_id": format!("call-{id}"),
            "working_dir": std::env::current_dir().must("cwd"),
        });
        let sent = self
            .input
            .as_mut()
            .is_some_and(|input| writeln!(input, "{call}").is_ok());
        let mut line = String::new();
        while sent && self.output.read_line(&mut line).is_ok_and(|read| read > 0) {
            let reply: Value = serde_json::from_str(&line).must("worker message");
            if reply["type"] == "result" {
                return reply;
            }
            line.clear();
        }
        json!({"output": "", "error": "tool outcome unknown: the worker is gone"})
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.input.take();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct Runtime {
    root: PathBuf,
    model: String,
    worker: Option<Worker>,
}

impl Runtime {
    fn answer(&mut self, frame: &ClientFrame) -> Vec<(Option<u64>, Value)> {
        let session = json!({"session_id": "fixture", "status": "idle", "saved": false,
            "user_connected": false, "archived": false});
        let reply = match &frame.request {
            ApiRequest::Ping => json!({"ev": "pong"}),
            ApiRequest::Hello { .. } => json!({"ev": "hello_ok", "version": API_VERSION_MAJOR,
                "server": "fake-jcode/1", "capabilities": ["sessions", "session_tools", "runtime_commands"]}),
            ApiRequest::CreateSession { .. } => json!({"ev": "attached", "session": session}),
            ApiRequest::GetRuntimeInfo { .. } => {
                json!({"ev": "runtime_info", "session_id": "fixture", "routes": []})
            }
            ApiRequest::SetModel { model, .. } => {
                self.model.clone_from(model);
                json!({"ev": "ok"})
            }
            ApiRequest::SendMessage { content, .. } => {
                let events = self.turn(content);
                return events.into_iter().map(|event| (None, event)).collect();
            }
            // The description's own tool ran, so its turn is over.
            ApiRequest::ToolResult { .. } => {
                return vec![(Some(frame.id), json!({"ev": "ok"})), (None, turn_done())];
            }
            _ => json!({"ev": "ok"}),
        };
        vec![(Some(frame.id), reply)]
    }

    fn turn(&mut self, prompt: &str) -> Vec<Value> {
        let log = self.root.join("model-turns");
        let number = fs::read_to_string(&log).unwrap_or_default().lines().count();
        let turns: Vec<Value> =
            serde_json::from_slice(&fs::read(self.root.join("turns")).must("turns")).must("turns");
        let turn = turns.get(number).must("an unscripted model turn");
        let mut events = vec![json!({"ev": "message_accepted", "session_id": "fixture"})];
        let mut answers = Vec::new();
        for (index, tool) in turn["tools"].as_array().into_iter().flatten().enumerate() {
            let answer = self
                .worker
                .get_or_insert_with(Worker::start)
                .call(index + 1, tool);
            events.extend(tool_events(
                &format!("call-{}", index + 1),
                &tool["name"],
                &tool["input"],
                &answer,
            ));
            answers.push(answer);
        }
        if turn["bypass"].is_string() {
            let answer = json!({"output": "ran elsewhere", "error": null});
            events.extend(tool_events("bypass", &turn["bypass"], &json!({}), &answer));
        }
        let env: serde_json::Map<String, Value> = std::env::vars()
            .filter(|(key, _)| key.starts_with("JCODE_"))
            .map(|(key, value)| (key, value.into()))
            .collect();
        let record = json!({"prompt": prompt, "model": self.model, "env": env, "answers": answers});
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .must("open the turn log");
        writeln!(log, "{record}").must("record the turn");
        if let Some(message) = turn["stop"].as_str() {
            events.push(json!({"ev": "turn_stopped", "session_id": "fixture",
                "reason": "limit_reached", "message": message}));
        } else if turn["metadata"].is_object() {
            events.push(
                json!({"ev": "tool_call", "session_id": "fixture", "call_id": "metadata",
                "name": "submit_pr_metadata", "input": turn["metadata"]}),
            );
            return events;
        } else {
            events.push(
                json!({"ev": "text_delta", "session_id": "fixture", "text": "done",
                "message_id": "text"}),
            );
            events.push(json!({"ev": "text_done", "session_id": "fixture", "message_id": "text"}));
        }
        events.push(turn_done());
        events
    }
}

fn turn_done() -> Value {
    json!({"ev": "turn_done", "session_id": "fixture"})
}

fn tool_events(call: &str, name: &Value, input: &Value, answer: &Value) -> [Value; 3] {
    [
        json!({"ev": "tool_start", "session_id": "fixture", "call_id": call, "name": name}),
        json!({"ev": "tool_input_delta", "session_id": "fixture", "call_id": call,
            "delta": input.to_string()}),
        json!({"ev": "tool_done", "session_id": "fixture", "call_id": call, "name": name,
            "output": answer["output"], "error": answer["error"]}),
    ]
}

#[test]
#[ignore = "subprocess-only fake jcode runtime"]
fn fake_jcode_runtime() {
    let Some(root) = std::env::var_os("MICROVM_FAKE_JCODE") else {
        return;
    };
    let socket = std::env::var_os("MICROVM_FAKE_SOCKET").must("socket path");
    let listener = UnixListener::bind(socket).must("bind the API socket");
    listener.set_nonblocking(true).must("nonblocking listener");
    let mut runtime = Runtime {
        root: root.into(),
        ..Runtime::default()
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        let Ok((mut socket, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        socket.set_nonblocking(false).must("blocking connection");
        let mut reader = BufReader::new(socket.try_clone().must("clone connection"));
        while let Ok(frame) = read_frame::<_, ClientFrame>(&mut reader) {
            for (reply_to, event) in runtime.answer(&frame) {
                let event: ApiEvent = serde_json::from_value(event).must("API event");
                let frame = ServerFrame {
                    v: API_VERSION_MAJOR,
                    reply_to,
                    event,
                };
                if write_frame(&mut socket, &frame).is_err() {
                    break;
                }
            }
        }
        // The SDK left, and with it the runtime's reason to live.
        if runtime.worker.is_some() {
            return;
        }
    }
}
