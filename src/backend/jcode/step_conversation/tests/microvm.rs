//! A `MicroVM` attempt must not continue what a step did on the host. The saved
//! conversation holds host tool output, and its home holds host state.

use super::*;
use crate::backend::jcode::{
    JcodeRunnerConfig, LaunchMode, SESSION_HOME_DIR, SESSION_ID_FILE, find_session_home,
    microvm::{Base, Guest},
    session_storage_key, stream_agent, stream_attempt,
};
use crate::backend::stream::StreamChunk;
use crate::executor::PromptAttemptError;
use crate::microvm::host_release::HostRelease;
use serde::Deserialize;
use std::process::Command;
use std::sync::mpsc::Receiver;
use std::time::Duration;

const HOST_SESSION: &str = "session_host";
const CHILD: &str = "backend::jcode::step_conversation::tests::microvm::attempt_child";
const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/microvm_isolation/conversation.py"
);

type Attempt = std::result::Result<Receiver<StreamChunk>, PromptAttemptError>;

fn guest(binary: PathBuf, worker: String, workdir: String, commit: String) -> LaunchMode {
    LaunchMode::MicroVm(Guest {
        release: HostRelease::pinned(binary),
        worker_command: worker,
        workdir,
        base: Some(Base {
            commit,
            branch: "guest-branch".into(),
        }),
        end: None,
    })
}

/// What an attempt produced, and the error that ended it, if any.
fn drain(attempt: Attempt) -> (Vec<StreamChunk>, Option<String>) {
    let events = match attempt {
        Ok(events) => events,
        Err(PromptAttemptError::Safe(error) | PromptAttemptError::Stop(error)) => {
            return (Vec::new(), Some(error.to_string()));
        }
    };
    let mut output = Vec::new();
    loop {
        match events
            .recv_timeout(Duration::from_secs(90))
            .unwrap_or_else(|error| panic!("receive attempt event: {error}"))
        {
            StreamChunk::Error(error) | StreamChunk::Unstarted(error) => {
                return (output, Some(error));
            }
            StreamChunk::RetryBarrier => {}
            chunk => {
                let done = matches!(chunk, StreamChunk::Done(_) | StreamChunk::Limit(_));
                output.push(chunk);
                if done {
                    return (output, None);
                }
            }
        }
    }
}

fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(dir).unwrap_or_else(|error| panic!("{error}")) {
        let path = entry.unwrap_or_else(|error| panic!("{error}")).path();
        if path.is_dir() {
            found.append(&mut files(&path));
            found.insert(path, Vec::new());
        } else {
            let bytes = fs::read(&path).unwrap_or_else(|error| panic!("{error}"));
            found.insert(path, bytes);
        }
    }
    found
}

#[test]
fn a_saved_host_conversation_is_refused_with_its_reason() {
    let temp = temp();
    let repo = temp.path().join("repo");
    fs::create_dir(&repo).unwrap_or_else(|error| panic!("{error}"));
    crate::trusted_git::git_output(&repo, &["init", "--quiet", "--template="])
        .unwrap_or_else(|error| panic!("{error}"));
    let source_home = temp.path().join("jcode");
    let root = source_home.join(SESSION_HOME_DIR);
    let home = root.join(session_storage_key(HOST_SESSION));
    fs::create_dir_all(home.join("sessions")).unwrap_or_else(|error| panic!("{error}"));
    fs::write(home.join(SESSION_ID_FILE), HOST_SESSION).unwrap_or_else(|error| panic!("{error}"));
    fs::write(home.join("sessions/session_host.json"), "host tool output")
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        find_session_home(&root, &home, HOST_SESSION).as_deref(),
        Some(home.as_path()),
        "the fixture is not a saved host home"
    );
    let before = files(&source_home);
    let session = temp.path().join("session");
    fs::create_dir(&session).unwrap_or_else(|error| panic!("{error}"));
    let conversation = StepConversation::open(Some("s1"), Some(&session), "implement");
    conversation.begin(HOST_SESSION, &source_home, PROMPT);
    conversation.note_tool("call", "edit", false);

    // The executable is not the pinned release, so it can never start. Like the
    // other unsupported inputs, the conversation is refused before that check:
    // otherwise its reason would stay hidden behind the wrong executable.
    let (output, error) = drain(stream_attempt(
        JcodeRunnerConfig {
            cwd: Some(repo),
            conversation: Some(Arc::clone(&conversation)),
            ..Default::default()
        },
        PROMPT.into(),
        guest(
            "/usr/bin/false".into(),
            "/usr/bin/false".into(),
            "/workspace".into(),
            "0".repeat(40),
        ),
    ));

    assert!(output.is_empty(), "the attempt went on: {output:?}");
    let error = error.unwrap_or_else(|| panic!("the attempt was not refused"));
    assert!(error.to_lowercase().contains("conversation"), "{error}");
    assert_eq!(files(&source_home), before, "the host home changed");
    // Losing the record would let the original prompt run a second time.
    let record = conversation
        .pending()
        .unwrap_or_else(|| panic!("the host conversation was forgotten"));
    assert_eq!(
        (record.session_id.as_str(), record.source_home.as_path()),
        (HOST_SESSION, source_home.as_path())
    );
}

#[derive(Deserialize)]
struct Fixture {
    microvm: bool,
    binary: PathBuf,
    cwd: PathBuf,
    session_dir: Option<PathBuf>,
    resume: Option<String>,
    prompt: String,
    worker: String,
    guest_workdir: String,
    base_commit: String,
}

/// One attempt of a step, in a process of its own as after a restart.
#[test]
#[ignore = "child of the pinned MicroVM conversation fixture"]
fn attempt_child() {
    let manifest = std::env::var_os("MICROVM_TEST_MANIFEST")
        .unwrap_or_else(|| panic!("missing fixture manifest path"));
    let json = fs::read(manifest).unwrap_or_else(|error| panic!("{error}"));
    let fixture: Fixture = serde_json::from_slice(&json).unwrap_or_else(|error| panic!("{error}"));
    let config = JcodeRunnerConfig {
        trust_workspace: true,
        binary: Some(fixture.binary.clone()),
        cwd: Some(fixture.cwd),
        provider: Some("microvm-local".into()),
        model: Some("microvm-fixture".into()),
        resume_session_id: fixture.resume,
        conversation: fixture
            .session_dir
            .map(|dir| StepConversation::open(Some("s1"), Some(&dir), "implement")),
        ..Default::default()
    };
    let (output, error) = drain(if fixture.microvm {
        let mode = guest(
            fixture.binary,
            fixture.worker,
            fixture.guest_workdir,
            fixture.base_commit,
        );
        stream_attempt(config, fixture.prompt, mode)
    } else {
        stream_agent(config, fixture.prompt)
    });
    println!();
    for chunk in output {
        match chunk {
            StreamChunk::Session(id) => println!("FIXTURE_SESSION {id}"),
            StreamChunk::Done(text) => println!("FIXTURE_DONE {text}"),
            _ => {}
        }
    }
    if let Some(error) = error {
        println!("FIXTURE_ERROR {error}");
    }
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn pinned_microvm_leaves_a_host_conversation_to_the_host() {
    let binary = std::env::current_exe().unwrap_or_else(|error| panic!("{error}"));
    let status = Command::new("python3")
        .args(["-EB", FIXTURE])
        .arg(binary)
        .arg(CHILD)
        .status()
        .unwrap_or_else(|error| panic!("start the conversation fixture: {error}"));
    assert!(status.success(), "conversation contract failed: {status}");
}
