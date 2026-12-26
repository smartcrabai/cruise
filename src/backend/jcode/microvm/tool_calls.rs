//! Compares the tools the SDK reported with the calls the bridge recorded.
//!
//! This detects a workspace tool that did not run in the guest after it ran. It
//! does not prevent one.

use crate::microvm::messages::WORKSPACE_TOOLS;
use crate::microvm::records::State;
use jcode_sdk::ApiEvent;
use serde_json::Value;
use std::collections::HashMap;

/// The pinned `batch` tool runs nothing when it gets more calls than this.
const MAX_BATCH: usize = 10;

const BACKGROUND_BASH: &str =
    "jcode ran a `bash` call in the background, which the MicroVM does not support";

#[derive(Default)]
pub(in crate::backend::jcode) struct ToolCalls {
    /// Streamed arguments of `bash` calls, and of `batch` calls, which name their
    /// subcalls.
    inputs: HashMap<String, String>,
    /// Legacy argument events without an ID belong to this call.
    latest: String,
    executed: Vec<Executed>,
}

struct Executed {
    call_id: String,
    name: String,
    failed: bool,
}

impl ToolCalls {
    /// Fail when `event` finishes a `bash` call that jcode ran in the background.
    /// jcode itself refuses the `denied` tools.
    pub(in crate::backend::jcode) fn observe(
        &mut self,
        event: &ApiEvent,
        denied: &[&str],
    ) -> Result<(), String> {
        match event {
            ApiEvent::ToolStart { call_id, name, .. } => {
                self.latest.clone_from(call_id);
                if matches!(canonical(name), "bash" | "batch") {
                    self.inputs.insert(call_id.clone(), String::new());
                }
            }
            ApiEvent::ToolInputDelta { call_id, delta, .. } => {
                let call_id = if call_id.is_empty() {
                    &self.latest
                } else {
                    call_id
                };
                if let Some(input) = self.inputs.get_mut(call_id) {
                    input.push_str(delta);
                }
            }
            // Only a finished call certainly ran: jcode can discard a started
            // one when it retries the model request.
            ApiEvent::ToolDone {
                call_id,
                name,
                error,
                ..
            } => {
                let call = Executed {
                    call_id: call_id.clone(),
                    name: name.clone(),
                    failed: error.is_some(),
                };
                let background = self.ran_background_bash(&call, denied);
                self.executed.push(call);
                if background {
                    return Err(BACKGROUND_BASH.into());
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Unreadable arguments are not a background request.
    fn ran_background_bash(&self, call: &Executed, denied: &[&str]) -> bool {
        let input = self.input(&call.call_id);
        match canonical(&call.name) {
            "bash" => {
                !call.failed
                    && serde_json::from_str(input).is_ok_and(|input| wants_background(&input))
            }
            // A denied subcall reports its error only inside the output.
            "batch" => {
                !denied.contains(&"bash")
                    && batch_tools(input)
                        .unwrap_or_default()
                        .iter()
                        .any(|(tool, background)| tool == "bash" && *background)
            }
            _ => false,
        }
    }

    fn input(&self, call_id: &str) -> &str {
        self.inputs.get(call_id).map_or("", String::as_str)
    }

    /// Fail unless every workspace tool went through the bridge and all guest
    /// work is confirmed stopped. jcode itself refuses the `denied` tools.
    pub(in crate::backend::jcode) fn check(
        &self,
        records: &HashMap<String, State>,
        denied: &[&str],
    ) -> Result<(), String> {
        for call in &self.executed {
            let tool = canonical(&call.name);
            if tool == "batch" {
                for (index, (tool, _)) in batch_tools(self.input(&call.call_id))
                    .ok_or("the subcalls of a MicroVM batch call could not be read")?
                    .iter()
                    .enumerate()
                {
                    let id = format!(
                        "{}:{}:batch-{}-{tool}",
                        call.call_id.len(),
                        call.call_id,
                        index + 1
                    );
                    // A denied subcall reports its error only inside the output.
                    if !denied.contains(&tool.as_str()) {
                        require_record(records, &id, tool)?;
                    }
                }
            } else if !(call.failed && denied.contains(&tool)) {
                require_record(records, &call.call_id, tool)?;
            }
        }
        if records.values().any(|state| *state == State::Forwarded) {
            return Err(
                "a MicroVM tool call ended without confirming that its processes stopped".into(),
            );
        }
        Ok(())
    }
}

fn require_record(records: &HashMap<String, State>, id: &str, tool: &str) -> Result<(), String> {
    if WORKSPACE_TOOLS.contains(&tool) && !records.contains_key(id) {
        return Err(format!(
            "the `{tool}` call {id} did not go through the MicroVM bridge"
        ));
    }
    Ok(())
}

/// The tools a `batch` call ran, by position, and whether the arguments of each
/// ask for the background. Empty when jcode refuses the whole batch before it
/// runs any. `None` when the arguments are not readable.
fn batch_tools(input: &str) -> Option<Vec<(String, bool)>> {
    let input: Value = serde_json::from_str(input).ok()?;
    let tools: Option<Vec<_>> = input["tool_calls"].as_array().and_then(|calls| {
        calls
            .iter()
            .map(|call| {
                let name = call.get("tool").or_else(|| call.get("name"))?;
                let tool = canonical(name.as_str()?).to_owned();
                // The pinned `batch` uses only the first of these that exists.
                let input = ["parameters", "arguments", "args", "input"]
                    .iter()
                    .find_map(|key| call.get(key))
                    .unwrap_or(call);
                Some((tool, wants_background(input)))
            })
            .collect()
    });
    Some(
        tools
            .filter(|tools| {
                tools.len() <= MAX_BATCH && !tools.iter().any(|(tool, _)| tool == "batch")
            })
            .unwrap_or_default(),
    )
}

/// Whether the pinned jcode runs a `bash` call with these arguments in the
/// background. It accepts only the JSON boolean.
fn wants_background(input: &Value) -> bool {
    input.get("run_in_background") == Some(&Value::Bool(true))
}

/// The pinned jcode v1.11.7 names for tools that matter here.
fn canonical(name: &str) -> &str {
    let name = name.strip_prefix("functions.").unwrap_or(name);
    match name {
        "shell" | "shell_exec" | "Bash" => "bash",
        "read_file" | "file_read" | "Read" => "read",
        "write_file" | "file_write" | "Write" => "write",
        "edit_file" | "file_edit" | "multiedit" | "MultiEdit" | "multi_edit" | "Edit" => "edit",
        "patch" | "Patch" => "apply_patch",
        "grep" | "file_grep" | "Grep" => "agentgrep",
        name => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calls(name: &str, input: &str, error: Option<&str>) -> ToolCalls {
        observed(name, input, error, &[]).0
    }

    fn ran_in_background(name: &str, input: &str, error: Option<&str>, denied: &[&str]) -> bool {
        observed(name, input, error, denied).1 == Err(BACKGROUND_BASH.into())
    }

    fn observed(
        name: &str,
        input: &str,
        error: Option<&str>,
        denied: &[&str],
    ) -> (ToolCalls, Result<(), String>) {
        let mut calls = ToolCalls::default();
        let mut result = Ok(());
        let session_id = || "session".to_owned();
        for event in [
            ApiEvent::ToolStart {
                session_id: session_id(),
                call_id: "call".into(),
                name: name.into(),
            },
            ApiEvent::ToolInputDelta {
                session_id: session_id(),
                call_id: String::new(),
                delta: input.into(),
            },
            ApiEvent::ToolDone {
                session_id: session_id(),
                call_id: "call".into(),
                name: name.into(),
                output: String::new(),
                error: error.map(str::to_owned),
            },
        ] {
            result = result.and_then(|()| calls.observe(&event, denied));
        }
        (calls, result)
    }

    fn records(entries: &[(&str, State)]) -> HashMap<String, State> {
        entries
            .iter()
            .map(|(id, state)| ((*id).to_owned(), *state))
            .collect()
    }

    #[test]
    fn a_direct_workspace_tool_needs_its_own_record() {
        let none = records(&[]);
        let finished = records(&[("call", State::Finished)]);
        for name in ["bash", "Bash", "functions.shell", "read"] {
            assert!(calls(name, "{}", None).check(&none, &[]).is_err(), "{name}");
            assert!(calls(name, "{}", Some("failed")).check(&none, &[]).is_err());
            assert!(calls(name, "{}", None).check(&finished, &[]).is_ok());
        }
        assert!(calls("todo", "{}", None).check(&none, &[]).is_ok());
        let refused = records(&[("call", State::Refused)]);
        assert!(calls("bash", "{}", Some("no")).check(&refused, &[]).is_ok());
    }

    #[test]
    fn a_denied_tool_is_excused_only_when_it_failed() {
        let none = records(&[]);
        let denied = ["bash"];
        assert!(
            calls("bash", "{}", Some("denied"))
                .check(&none, &denied)
                .is_ok()
        );
        assert!(calls("bash", "{}", None).check(&none, &denied).is_err());
    }

    #[test]
    fn a_direct_background_bash_call_fails_the_step() {
        let background = r#"{"command":"true","run_in_background":true}"#;
        for name in ["bash", "Bash", "functions.shell"] {
            assert!(ran_in_background(name, background, None, &[]), "{name}");
        }
        for input in [
            r#"{"command":"true","run_in_background":false}"#,
            r#"{"command":"true","run_in_background":"true"}"#,
            r#"{"command":"true"}"#,
            "{",
        ] {
            assert!(!ran_in_background("bash", input, None, &[]), "{input}");
        }
        assert!(!ran_in_background("todo", background, None, &[]));
        let denied = Some("denied");
        assert!(!ran_in_background("bash", background, denied, &["bash"]));
    }

    #[test]
    fn a_background_bash_subcall_fails_the_step() {
        let batch = |call: &str| format!(r#"{{"tool_calls":[{{"tool":"read"}},{call}]}}"#);
        let sibling = batch(r#"{"tool":"bash","run_in_background":true}"#);
        assert!(ran_in_background("batch", &sibling, None, &[]));
        for key in ["parameters", "arguments", "args", "input"] {
            let nested = format!(r#"{{"name":"Bash","{key}":{{"run_in_background":true}}}}"#);
            assert!(
                ran_in_background("batch", &batch(&nested), None, &[]),
                "{key}"
            );
        }
        let ignored = r#"{"tool":"bash","run_in_background":true,"parameters":{"command":"true"}}"#;
        assert!(!ran_in_background("batch", &batch(ignored), None, &[]));
        assert!(!ran_in_background("batch", &sibling, None, &["bash"]));
        let refused =
            r#"{"tool_calls":[{"tool":"bash","run_in_background":true},{"tool":"batch"}]}"#;
        assert!(!ran_in_background("batch", refused, Some("no"), &[]));
    }

    #[test]
    fn unfinished_guest_work_fails_the_step() {
        let open = records(&[("call", State::Forwarded)]);
        assert!(calls("bash", "{}", None).check(&open, &[]).is_err());
        assert!(calls("todo", "{}", None).check(&open, &[]).is_err());
    }

    #[test]
    fn every_batch_subcall_needs_a_record() {
        let input = r#"{"tool_calls":[{"tool":"todo"},{"name":"Bash"},{"tool":"grep"}]}"#;
        let batch = calls("batch", input, None);
        let bash = ("4:call:batch-2-bash", State::Finished);
        let grep = ("4:call:batch-3-agentgrep", State::Finished);
        assert!(batch.check(&records(&[bash, grep]), &[]).is_ok());
        assert!(batch.check(&records(&[bash]), &[]).is_err());
        assert!(batch.check(&records(&[grep]), &["bash"]).is_ok());
        assert!(calls("batch", "{", None).check(&records(&[]), &[]).is_err());
        let refused = r#"{"tool_calls":[{"tool":"bash"},{"tool":"batch"}]}"#;
        assert!(
            calls("batch", refused, Some("no"))
                .check(&records(&[]), &[])
                .is_ok()
        );
    }
}
