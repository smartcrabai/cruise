//! What may cross the tool channel, in the terms of the pinned jcode v1.11.7
//! `exec-worker` protocol. The guest is not trusted: everything it sends is
//! checked here before jcode sees it.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::borrow::Cow;

pub(crate) const WORKSPACE_TOOLS: &[&str] =
    &["bash", "read", "write", "edit", "apply_patch", "agentgrep"];

/// The pinned worker promotes a longer command to its background.
const MAX_BASH_MS: u64 = 600_000;
/// The pinned worker's own default.
const DEFAULT_BASH_MS: u64 = 120_000;

const IMAGE_TYPES: &[(&str, &[u8])] = &[
    ("image/png", b"\x89PNG\r\n\x1a\n"),
    ("image/jpeg", b"\xff\xd8\xff"),
    ("image/gif", b"GIF8"),
    ("image/webp", b"RIFF"),
];
const MAX_IMAGES: usize = 16;
/// The pinned `read` tool attaches images up to this size.
const MAX_IMAGE: usize = 20 * 1024 * 1024;
const MAX_IMAGE_TOTAL: usize = 32 * 1024 * 1024;

const MAX_OUTPUT: usize = 1024 * 1024;
/// The largest single output chunk the guest may send. A chunk is never cut:
/// the harness marker and the exported bytes ride in the chunk that carries
/// them, so a cut would lose the exit code or corrupt the export. The limit
/// sits well above `MAX_OUTPUT` and still bounds what one message can hold.
const MAX_CHUNK: usize = 4 * 1024 * 1024;
const MAX_LABEL: usize = 4096;
const TRUNCATED: &str = "\n[truncated by cruise]";

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    Call {
        id: u64,
        name: String,
        input: Value,
        session_id: String,
        message_id: String,
        tool_call_id: String,
        working_dir: Option<String>,
    },
    Cancel {
        id: u64,
    },
    ProbeEnv {
        id: u64,
        working_dir: Option<String>,
    },
}

impl Request {
    pub(super) fn id(&self) -> u64 {
        match self {
            Self::Call { id, .. } | Self::Cancel { id } | Self::ProbeEnv { id, .. } => *id,
        }
    }

    pub(super) fn set_id(&mut self, new: u64) {
        match self {
            Self::Call { id, .. } | Self::Cancel { id } | Self::ProbeEnv { id, .. } => *id = new,
        }
    }

    /// Whether this is a tool call that can do more than read files.
    pub(super) fn may_change_something(&self) -> bool {
        matches!(self, Self::Call { name, .. } if !matches!(name.as_str(), "read" | "agentgrep"))
    }

    /// Confine the request to the guest, or say why it cannot be sent there.
    pub(super) fn confine(&mut self, guest_dir: &str) -> Result<(), &'static str> {
        match self {
            Self::Call {
                name,
                input,
                working_dir,
                ..
            } => {
                if !WORKSPACE_TOOLS.contains(&name.as_str()) {
                    return Err("this tool is not available in the microVM");
                }
                if name == "bash" {
                    limit_bash(input)?;
                }
                *working_dir = Some(guest_dir.to_owned());
            }
            Self::ProbeEnv { working_dir, .. } => *working_dir = Some(guest_dir.to_owned()),
            Self::Cancel { .. } => {}
        }
        Ok(())
    }
}

fn limit_bash(input: &mut Value) -> Result<(), &'static str> {
    let input = input
        .as_object_mut()
        .ok_or("bash arguments must be an object")?;
    let timeout = match input.get("timeout") {
        None | Some(Value::Null) => DEFAULT_BASH_MS,
        Some(value) => value
            .as_u64()
            .ok_or("bash timeout must be a whole number of milliseconds")?
            .clamp(1, MAX_BASH_MS),
    };
    input.insert("timeout".into(), timeout.into());
    // The pinned host clears this flag and runs the call in the background
    // itself, so `ToolCalls` detects that request.
    input.insert("run_in_background".into(), false.into());
    Ok(())
}

/// An error answer of the kind jcode expects for `request`.
pub(super) fn refusal(request: &Value, id: u64, reason: &str) -> Value {
    let error = format!("cruise microVM bridge: {reason}");
    match request["type"].as_str() {
        Some("run_hook") => json!({"type": "hook_result", "id": id, "outcome": {
            "exit_code": 1, "stdout": "", "stderr": error, "timed_out": false,
        }}),
        Some("infer") => json!({"type": "infer_end", "id": id, "error": error}),
        _ => json!({"type": "result", "id": id, "output": "", "error": error}),
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Reply {
    OutputChunk {
        id: u64,
        stream: Stream,
        data: String,
    },
    Result {
        id: u64,
        output: String,
        title: Option<String>,
        metadata: Option<Value>,
        #[serde(default)]
        images: Vec<Image>,
        error: Option<String>,
    },
    EnvInfo {
        id: u64,
        info: EnvInfo,
    },
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stream {
    Stdout,
    Stderr,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Image {
    media_type: String,
    data: String,
    label: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EnvInfo {
    os: String,
    arch: String,
    hostname: Option<String>,
    working_dir: Option<String>,
    git_branch: Option<String>,
}

impl Reply {
    pub(super) fn id(&self) -> u64 {
        match self {
            Self::OutputChunk { id, .. } | Self::Result { id, .. } | Self::EnvInfo { id, .. } => {
                *id
            }
        }
    }

    pub(super) fn set_id(&mut self, new: u64) {
        match self {
            Self::OutputChunk { id, .. } | Self::Result { id, .. } | Self::EnvInfo { id, .. } => {
                *id = new;
            }
        }
    }

    /// Whether the call is over once this answer arrived.
    pub(super) fn is_last(&self) -> bool {
        !matches!(self, Self::OutputChunk { .. })
    }

    /// Parse a guest message. Errors never quote it.
    pub(super) fn parse(payload: &[u8]) -> Result<Self, &'static str> {
        serde_json::from_slice(payload).map_err(|_| "the guest sent an unsupported message")
    }

    /// Bound and clean everything that came from the guest.
    pub(super) fn sanitize(&mut self) -> Result<(), &'static str> {
        match self {
            Self::OutputChunk { data, .. } => {
                if data.len() > MAX_CHUNK {
                    return Err("the guest sent an output chunk above the size limit");
                }
                strip(data);
            }
            Self::Result {
                output,
                title,
                metadata,
                images,
                error,
                ..
            } => {
                check_images(images)?;
                clean(output, MAX_OUTPUT);
                if let Some(text) = title {
                    clean(text, MAX_LABEL);
                }
                if let Some(text) = error {
                    clean(text, MAX_OUTPUT);
                }
                // The guest agent killed what the worker calls a background task.
                if metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata["timeout_promoted"] == true)
                {
                    *error = Some(
                        "the command timed out, and every process it started was stopped".into(),
                    );
                }
                // The rest can name host paths, and nothing on the host needs it.
                let diff = match metadata.take() {
                    Some(Value::Object(mut fields)) => fields.remove("diff"),
                    _ => None,
                };
                if let Some(Value::String(mut diff)) = diff {
                    clean(&mut diff, MAX_OUTPUT);
                    *metadata = Some(json!({"diff": diff}));
                }
            }
            Self::EnvInfo { info, .. } => {
                for text in [&mut info.os, &mut info.arch]
                    .into_iter()
                    .chain(&mut info.hostname)
                    .chain(&mut info.working_dir)
                    .chain(&mut info.git_branch)
                {
                    clean(text, MAX_LABEL);
                }
            }
        }
        Ok(())
    }
}

fn check_images(images: &mut [Image]) -> Result<(), &'static str> {
    if images.len() > MAX_IMAGES {
        return Err("the guest sent too many images");
    }
    let mut total = 0;
    for image in images {
        let Some((_, signature)) = IMAGE_TYPES
            .iter()
            .find(|(media_type, _)| *media_type == image.media_type)
        else {
            return Err("the guest sent an image of an unsupported type");
        };
        let data = STANDARD
            .decode(&image.data)
            .map_err(|_| "the guest sent an image that is not valid base64")?;
        if !data.starts_with(signature) {
            return Err("the guest sent an image that does not match its type");
        }
        total += data.len();
        if data.len() > MAX_IMAGE || total > MAX_IMAGE_TOTAL {
            return Err("the guest sent images above the size limit");
        }
        if let Some(label) = &mut image.label {
            clean(label, MAX_LABEL);
        }
    }
    Ok(())
}

fn strip(text: &mut String) {
    if let Cow::Owned(plain) = strip_controls(text) {
        *text = plain;
    }
}

fn clean(text: &mut String, limit: usize) {
    strip(text);
    if text.len() > limit {
        text.truncate(text.floor_char_boundary(limit - TRUNCATED.len()));
        text.push_str(TRUNCATED);
    }
}

/// Remove terminal control sequences and every control character except
/// newline, tab and carriage return.
pub(crate) fn strip_controls(text: &str) -> Cow<'_, str> {
    let kept = |c: char| !c.is_control() || matches!(c, '\n' | '\t' | '\r');
    if text.chars().all(kept) {
        return Cow::Borrowed(text);
    }
    let mut plain = String::with_capacity(text.len());
    let mut rest = text;
    // Without a terminator left, a string sequence loses only its introducer.
    // Remembering that also keeps this linear.
    let mut terminated = true;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        if kept(c) {
            plain.push(c);
            continue;
        }
        let introducer = if c == '\u{1b}' {
            let next = rest.chars().next();
            match next {
                // The seven-bit spelling of a C1 control.
                Some('@'..='_') => {
                    rest = &rest[1..];
                    next.and_then(|next| char::from_u32(u32::from(next) + 0x40))
                }
                Some(' '..='~') => {
                    // Intermediates, then one final character.
                    rest = rest.trim_start_matches(|c| matches!(c, ' '..='/'));
                    rest = rest
                        .strip_prefix(|c| matches!(c, '0'..='~'))
                        .unwrap_or(rest);
                    None
                }
                _ => None,
            }
        } else {
            Some(c)
        };
        match introducer {
            // CSI: parameters and intermediates, then one final character.
            Some('\u{9b}') => {
                rest = rest.trim_start_matches(|c| matches!(c, ' '..='?'));
                rest = rest
                    .strip_prefix(|c| matches!(c, '@'..='~'))
                    .unwrap_or(rest);
            }
            // DCS, SOS, OSC, PM and APC: everything up to BEL or ST.
            Some('\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}') if terminated => {
                let end = rest.char_indices().find_map(|(at, c)| match c {
                    '\u{7}' | '\u{9c}' => Some(at + c.len_utf8()),
                    '\u{1b}' if rest[at + 1..].starts_with('\\') => Some(at + 2),
                    _ => None,
                });
                match end {
                    Some(end) => rest = &rest[end..],
                    None => terminated = false,
                }
            }
            _ => {}
        }
    }
    Cow::Owned(plain)
}

/// The longest escape sequence held back for its end. Real sequences are far
/// shorter; a longer one is taken as runaway output and dropped.
const MAX_HELD_CONTROL: usize = 4096;

/// Removes terminal control sequences from a stream piece by piece. A
/// sequence split across pieces is held back until the rest of it arrives,
/// instead of leaking half-parsed bytes into the log.
pub(crate) struct ControlStrip {
    hold: String,
}

impl ControlStrip {
    pub(crate) fn new() -> Self {
        Self {
            hold: String::new(),
        }
    }

    /// Strip the complete part of the stream so far. A trailing incomplete
    /// escape sequence is held for the next piece.
    pub(crate) fn push(&mut self, text: &str) -> String {
        let mut joined = std::mem::take(&mut self.hold);
        joined.push_str(text);
        let complete = complete_prefix_len(&joined);
        joined[complete..].clone_into(&mut self.hold);
        // A sequence that never ends is runaway output. Holding it would grow
        // without bound and rescan on every piece, so it is dropped instead.
        if self.hold.len() > MAX_HELD_CONTROL {
            self.hold.clear();
        }
        strip_controls(&joined[..complete]).into_owned()
    }

    /// Strip whatever is left once the stream is over. An incomplete sequence
    /// at the very end loses only its control bytes, as before.
    pub(crate) fn finish(mut self, tail: &str) -> String {
        let mut joined = std::mem::take(&mut self.hold);
        joined.push_str(tail);
        strip_controls(&joined).into_owned()
    }
}

/// The length of `text`'s longest prefix that ends no escape sequence halfway.
fn complete_prefix_len(text: &str) -> usize {
    let mut consumed = 0;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if c.is_control() && !matches!(c, '\n' | '\t' | '\r') {
            let Some(length) = escape_sequence_len(rest) else {
                break;
            };
            consumed += length;
            rest = &rest[length..];
        } else {
            consumed += c.len_utf8();
            rest = &rest[c.len_utf8()..];
        }
    }
    consumed
}

/// The length of the escape sequence at the start of `text`, which begins
/// with a control character. `None` means the sequence continues past the
/// text. Mirrors the cases `strip_controls` strips.
fn escape_sequence_len(text: &str) -> Option<usize> {
    let mut chars = text.chars();
    let first = chars.next()?;
    let mut len = first.len_utf8();
    let introducer = if first == '\u{1b}' {
        // A lone ESC at the end may begin a sequence.
        let next = chars.next()?;
        len += next.len_utf8();
        match next {
            // The seven-bit spelling of a C1 control.
            '@'..='_' => char::from_u32(u32::from(next) + 0x40)?,
            // Intermediates, then one final character.
            ' '..='~' => {
                let mut current = next;
                loop {
                    if matches!(current, ' '..='/') {
                        current = chars.next()?;
                        len += current.len_utf8();
                    } else {
                        // The final character, or a malformed end either way.
                        return Some(len);
                    }
                }
            }
            // Anything else ends the sequence after the ESC alone.
            _ => return Some(len - next.len_utf8()),
        }
    } else {
        first
    };
    match introducer {
        // CSI: parameters and intermediates, then one final character.
        '\u{9b}' => {
            let mut current = chars.next()?;
            loop {
                if matches!(current, ' '..='?') {
                    len += current.len_utf8();
                    current = chars.next()?;
                } else {
                    // One final character ends it; anything else is malformed
                    // and ends it here either way.
                    if matches!(current, '@'..='~') {
                        len += current.len_utf8();
                    }
                    return Some(len);
                }
            }
        }
        // DCS, SOS, OSC, PM and APC: everything up to BEL or ST.
        '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => {
            let tail = &text[len..];
            for (at, c) in tail.char_indices() {
                match c {
                    '\u{7}' | '\u{9c}' => return Some(len + at + c.len_utf8()),
                    '\u{1b}' if tail[at + 1..].starts_with('\\') => {
                        return Some(len + at + 2);
                    }
                    _ => {}
                }
            }
            None
        }
        _ => Some(len),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_output_chunk_over_one_mib_is_kept_whole() {
        // A 1 MiB read plus the harness's newline and marker line, as the
        // driver receives it. Cutting it would lose the exit code.
        let marker = "\nCRUISE_RESULT_0123=0\n";
        let data = format!("{}{marker}", "A".repeat(MAX_OUTPUT));
        let mut reply = Reply::OutputChunk {
            id: 1,
            stream: Stream::Stdout,
            data: data.clone(),
        };
        assert!(reply.sanitize().is_ok(), "a chunk under the limit passes");
        let Reply::OutputChunk { data: kept, .. } = reply else {
            panic!("the chunk kind is kept");
        };
        assert_eq!(kept, data);
    }

    #[test]
    fn an_output_chunk_above_the_chunk_limit_is_refused() {
        let mut reply = Reply::OutputChunk {
            id: 1,
            stream: Stream::Stdout,
            data: "A".repeat(MAX_CHUNK + 1),
        };
        assert!(reply.sanitize().is_err());
    }

    #[test]
    fn control_sequences_are_removed_without_eating_plain_text() {
        for (raw, plain) in [
            ("plain\r\n\ttext é", "plain\r\n\ttext é"),
            ("a\u{1b}[1;31mb\u{1b}[0mc", "abc"),
            ("a\u{9b}31mb", "ab"),
            ("a\u{1b}]8;;https://x.invalid\u{1b}\\b", "ab"),
            ("a\u{1b}Pq#0\u{9c}b\u{9d}0;t\u{7}c", "abc"),
            ("a\u{1b}(Bb\u{1b}cc\u{1b}7d", "abcd"),
            ("a\u{8}\u{7f}\u{0}b", "ab"),
            ("a\u{1b}]no end", "ano end"),
            ("a\u{1b}[31é", "aé"),
            ("a\u{1b}", "a"),
        ] {
            assert_eq!(strip_controls(raw), plain, "{raw:?}");
        }
    }

    #[test]
    fn many_string_sequences_stay_linear() {
        for unit in ["\u{1b}]", "\u{1b}]\u{1b}\\"] {
            assert_eq!(strip_controls(&unit.repeat(1024 * 1024)), "");
        }
    }

    #[test]
    fn long_text_is_cut_at_a_character_boundary() {
        let mut text = "é".repeat(MAX_LABEL);
        clean(&mut text, MAX_LABEL);
        assert!(text.len() <= MAX_LABEL && text.ends_with(TRUNCATED));
    }

    #[test]
    fn bash_limits_replace_missing_and_excessive_values() {
        for (input, expected) in [
            (json!({}), Ok(DEFAULT_BASH_MS)),
            (json!({"timeout": null}), Ok(DEFAULT_BASH_MS)),
            (json!({"timeout": 0}), Ok(1)),
            (json!({"timeout": u64::MAX}), Ok(MAX_BASH_MS)),
            (json!({"timeout": "3600000"}), Err(())),
            (json!({"timeout": -1}), Err(())),
            (json!([]), Err(())),
        ] {
            let mut limited = input.clone();
            let outcome = limit_bash(&mut limited).map_err(|_| ());
            assert_eq!(outcome.is_ok(), expected.is_ok(), "{input}");
            if let Ok(timeout) = expected {
                assert_eq!(limited["timeout"], timeout);
                assert_eq!(limited["run_in_background"], false);
            }
        }
    }

    #[test]
    fn an_image_must_match_its_declared_type() {
        let data = STANDARD.encode("<svg/>");
        let mut images = [Image {
            media_type: "image/png".into(),
            data,
            label: None,
        }];
        assert!(check_images(&mut images).is_err());
    }

    fn sanitized(raw: &Value) -> Value {
        let mut reply =
            Reply::parse(raw.to_string().as_bytes()).unwrap_or_else(|error| panic!("{error}"));
        reply.sanitize().unwrap_or_else(|error| panic!("{error}"));
        serde_json::to_value(reply).unwrap_or_else(|error| panic!("{error}"))
    }

    #[test]
    fn a_promoted_timeout_becomes_an_error() {
        let reply = sanitized(&json!({
            "type": "result", "id": 1, "output": "continuing in background",
            "metadata": {"timeout_promoted": true, "output_file": "/host/file"},
        }));
        assert!(
            reply["error"].is_string() && reply["metadata"].is_null(),
            "{reply}"
        );
    }

    #[test]
    fn only_a_clean_diff_is_left_of_the_metadata() {
        for (metadata, expected) in [
            (
                json!({"diff": "-a\u{1b}[31m\n+b\n", "file_path": "/host/file"}),
                json!({"diff": "-a\n+b\n"}),
            ),
            (json!({"diff": ["/host/file"]}), Value::Null),
            (json!("/host/file"), Value::Null),
            (json!(["/host/file"]), Value::Null),
        ] {
            let reply = sanitized(&json!({
                "type": "result", "id": 1, "output": "", "metadata": metadata,
            }));
            assert_eq!(reply["metadata"], expected);
        }
    }

    #[test]
    fn a_runaway_escape_sequence_is_dropped_without_growing_the_hold() {
        let mut strip = ControlStrip::new();
        let mut shown = String::new();
        // An operating system command that never ends, in pieces that split it.
        for _ in 0..3000 {
            shown.push_str(&strip.push("\u{1b}]0;"));
            assert!(strip.hold.len() <= MAX_HELD_CONTROL);
        }
        assert!(
            !shown.contains('\u{1b}'),
            "no part of the runaway sequence reaches the output"
        );
    }
}
