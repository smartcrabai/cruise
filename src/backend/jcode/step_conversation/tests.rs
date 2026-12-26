use super::*;

const PROMPT: &str = "do the task";

fn begun(dir: &Path) -> Arc<StepConversation> {
    let conversation = StepConversation::open(Some("s1"), Some(dir), "implement");
    conversation.begin("session_1", &dir.join("jcode"), PROMPT);
    conversation
}

fn temp() -> tempfile::TempDir {
    tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"))
}

#[test]
fn reading_tools_leave_the_attempt_as_it_was() {
    let dir = temp();
    let conversation = begun(dir.path());

    for name in ["read", "functions.read_file", "Grep", "agentgrep"] {
        conversation.note_tool("call", name, false);
    }
    conversation.block("unused");

    assert!(!conversation.is_pending());
    assert!(conversation.stop_error().is_none());
}

#[test]
fn any_other_tool_keeps_the_conversation() {
    for (name, custom, commands) in [
        ("bash", false, true),
        ("batch", false, true),
        ("mcp__server__tool", false, true),
        ("something_new", false, true),
        ("write", false, false),
        ("functions.apply_patch", false, false),
        // A custom tool is judged as one, whatever it is called.
        ("read", true, false),
    ] {
        let dir = temp();
        let conversation = begun(dir.path());

        conversation.note_tool("call", name, custom);

        assert!(conversation.is_pending(), "{name}");
        assert_eq!(conversation.ran_commands(), commands, "{name}");
    }
}

#[test]
fn the_record_outlives_the_attempt_until_the_step_succeeds() {
    let dir = temp();
    begun(dir.path()).note_tool("call", "bash", false);

    let again = StepConversation::open(Some("s1"), Some(dir.path()), "implement");
    assert!(again.is_pending());
    assert!(!StepConversation::open(Some("s1"), Some(dir.path()), "other").is_pending());

    again.finish();
    assert!(!StepConversation::open(Some("s1"), Some(dir.path()), "implement").is_pending());
}

#[test]
fn resetting_a_session_forgets_every_step() {
    let dir = temp();
    for step in ["implement", "parent/child"] {
        let conversation = StepConversation::open(Some("s1"), Some(dir.path()), step);
        conversation.begin("session_1", &dir.path().join("jcode"), PROMPT);
        conversation.note_tool("call", "edit", false);
    }

    clear_session(dir.path());

    for step in ["implement", "parent/child"] {
        assert!(!StepConversation::open(Some("s1"), Some(dir.path()), step).is_pending());
    }
}

#[test]
fn a_blocked_conversation_stops_the_step_every_time() {
    let dir = temp();
    let conversation = begun(dir.path());
    conversation.note_tool("call", "bash", false);
    conversation.block("the saved conversation could not be reopened");

    for conversation in [
        Arc::clone(&conversation),
        StepConversation::open(Some("s1"), Some(dir.path()), "implement"),
    ] {
        let error = conversation
            .stop_error()
            .unwrap_or_else(|| panic!("blocked"));
        assert!(error.prompt_replay_blocked());
        assert_eq!(
            error.to_string(),
            "Warning: cannot continue step 'implement' in the same jcode conversation: the saved conversation could not be reopened.\nThe model may already have run tools, so the original prompt will not be sent again.\nCheck the working tree, then resume with `cruise run s1`."
        );
    }
}

/// Rewrite the saved record as if an earlier Cruise process had written it.
fn from_an_earlier_process(dir: &Path, boot: u64) {
    let file = dir.join(RECORD_FILE);
    let mut records = load(&file).unwrap_or_else(|error| panic!("{error}"));
    for record in records.values_mut() {
        record.owner = "earlier".to_string();
        record.boot = boot;
    }
    store(&file, &records).unwrap_or_else(|error| panic!("{error}"));
}

fn reopen(dir: &Path) -> Arc<StepConversation> {
    StepConversation::open(Some("s1"), Some(dir), "implement")
}

#[test]
fn a_later_process_continues_even_a_conversation_with_no_noted_tool() {
    let dir = temp();
    drop(begun(dir.path()));
    // Another boot, so there is nothing to stop.
    from_an_earlier_process(dir.path(), 1);

    let conversation = reopen(dir.path());

    assert!(conversation.is_pending());
    assert!(conversation.stop_error().is_none());
}

#[cfg(unix)]
#[test]
fn a_call_left_open_stops_the_step_until_the_computer_restarts() {
    for (boot, stopped) in [(boot_time(), true), (1, false)] {
        let dir = temp();
        begun(dir.path()).note_tool("call", "bash", false);
        from_an_earlier_process(dir.path(), boot);

        let conversation = reopen(dir.path());

        assert_eq!(conversation.stop_error().is_some(), stopped, "boot {boot}");
    }
}

#[test]
fn a_finished_or_stopped_call_is_not_left_open() {
    let dir = temp();
    let conversation = begun(dir.path());
    conversation.note_tool("first", "bash", false);
    conversation.note_tool("second", "bash", false);
    assert!(conversation.stop_error().is_some());

    conversation.call_finished("first", "done");
    conversation.attempt_ended(false);

    assert!(conversation.stop_error().is_none());
    assert!(conversation.is_pending());
}

#[cfg(all(unix, feature = "microvm-experimental"))]
mod microvm;
