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
