//! What a backend emits while a prompt runs, and how cruise folds it.
//!
//! A backend produces [`StreamChunk`]s on a channel; [`ChunkReducer`] folds them
//! into a terminal [`ChunkOutcome`] while [`LineBuffer`] reshapes token-level
//! deltas into the whole lines a `command`-style stdout callback expects.

/// A provider rate/usage limit reported by a backend, distinguished from an
/// ordinary error because it is retryable.
///
/// `detail` carries the provider's own text, which is where a `Retry-After`
/// hint lives (see [`crate::retry`]); it is empty when the backend has nothing
/// to add.
#[derive(Debug)]
pub struct LimitError {
    pub provider: String,
    pub detail: String,
}

impl std::fmt::Display for LimitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Provider '{}' hit API rate/usage limit", self.provider)?;
        if !self.detail.is_empty() {
            write!(f, ": {}", self.detail)?;
        }
        Ok(())
    }
}

impl std::error::Error for LimitError {}

/// Evidence from Devin after a quiet prompt was refused. The executor still
/// has to verify that the request was fresh and the worktree did not change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevinRefusal {
    ZeroEffectReport,
    CleanupFailed,
}

/// One event from a running prompt.
#[derive(Debug)]
pub enum StreamChunk {
    /// Provider-reported usage for one model round.
    Usage(crate::usage::UsageRound),
    /// Streaming text delta from the assistant.
    Delta(String),
    /// Final completion with the full assistant text of the turn: every message
    /// the agent wrote, not only the last one, joined as [`TurnText::full_text`]
    /// does. It replaces the text accumulated from `Delta`, so a backend must
    /// never send a part of the turn here (it may send an empty string if all
    /// text was already surfaced via `Delta`).
    Done(String),
    /// The last assistant message of a turn that has several, sent before
    /// `Done` (see [`TurnText::done`]) for callers that need the reply alone.
    FinalMessage(String),
    /// The backend session id for this run (newly generated or resumed).
    /// Emitted once, before the terminal chunk, so consumers can persist it for
    /// a follow-up turn -- but not necessarily before the first `Delta`: a
    /// backend that only learns the id from its turn-completion event reports it
    /// after the text.
    Session(String),
    /// A durable checkpoint acknowledged before the backend starts execution.
    SessionReady {
        id: String,
        ready: std::sync::mpsc::Sender<bool>,
    },
    /// This attempt must not be replayed, even without visible output.
    RetryBarrier,
    /// A transient failure before sending a prompt, with cleanup confirmed.
    Unstarted(String),
    /// The provider reported a rate/usage limit.
    Limit(LimitError),
    /// Devin answered the `session/prompt` of a fresh session with a usage
    /// limit before reporting any turn activity. The prompt was sent; this is
    /// not evidence that it did not run (see `retry.devin_prompt_limit_resend`).
    PromptLimit(LimitError),
    /// A quiet Devin refusal with a zero-effect report and confirmed shutdown,
    /// or with failed shutdown (which also disables legacy opt-in replay).
    DevinLimit(LimitError, DevinRefusal),
    /// Any other error (provider error, transport error, ...) -- stringified.
    Error(String),
}

/// Collects the assistant text of one turn, message by message.
///
/// An agent often writes several messages in a turn: narration between tool
/// calls, the requested report, then a short closing remark. The step output
/// (`output_file`, `{prev.output}`) is the text of all of them. SDK backends
/// build it here; the command backend keeps the command's whole stdout.
#[derive(Default)]
pub(crate) struct TurnText {
    messages: Vec<TurnMessage>,
}

struct TurnMessage {
    /// Provider correlation id, when the backend reports one.
    id: Option<String>,
    text: String,
    done: bool,
}

impl TurnText {
    /// The message `id` names, or the open anonymous message for `None`.
    fn position(&self, id: Option<&String>) -> Option<usize> {
        self.messages
            .iter()
            .rposition(|message| message.id.as_ref() == id && (id.is_some() || !message.done))
    }

    fn message(&mut self, id: Option<String>) -> &mut TurnMessage {
        let index = self.position(id.as_ref()).unwrap_or_else(|| {
            self.messages.push(TurnMessage {
                id,
                text: String::new(),
                done: false,
            });
            self.messages.len() - 1
        });
        &mut self.messages[index]
    }

    pub(crate) fn append(&mut self, id: Option<String>, delta: &str) {
        self.message(id).text.push_str(delta);
    }

    /// Replace a message's text; an empty replacement retracts the message.
    pub(crate) fn replace(&mut self, id: Option<String>, text: String) {
        self.message(id).text = text;
    }

    /// End a message, so later text without an id starts a new one.
    pub(crate) fn finish_message(&mut self, id: Option<&String>) {
        if let Some(index) = self.position(id) {
            self.messages[index].done = true;
        }
    }

    /// The terminal chunk of a completed turn. Sends
    /// [`StreamChunk::FinalMessage`] first when the turn has several messages.
    pub(crate) fn done(&self, tx: &std::sync::mpsc::SyncSender<StreamChunk>) -> StreamChunk {
        let mut nonblank = self
            .messages
            .iter()
            .filter(|message| !message.text.trim().is_empty());
        if let (Some(last), Some(_)) = (nonblank.next_back(), nonblank.next()) {
            // A closed channel also drops the terminal chunk; nobody is waiting.
            let _ = tx.send(StreamChunk::FinalMessage(last.text.clone()));
        }
        StreamChunk::Done(self.full_text())
    }

    /// Every nonblank message of the turn in order, with one blank line between
    /// messages so a heading or marker that starts a message also starts a
    /// line. The text of a single-message turn is returned unchanged.
    pub(crate) fn full_text(&self) -> String {
        let mut full = String::new();
        for message in &self.messages {
            if message.text.trim().is_empty() {
                continue;
            }
            if !full.is_empty() {
                while !full.ends_with("\n\n") {
                    full.push('\n');
                }
            }
            full.push_str(&message.text);
        }
        full
    }
}

/// Buffers streamed token fragments and emits them as complete lines, so a
/// line-oriented [`crate::step::prompt::StreamCallbacks::on_stdout`] sees the
/// same shape from the jcode SDK backend as from the command backend.
pub(crate) struct LineBuffer {
    pending: String,
}

impl LineBuffer {
    pub(crate) fn new() -> Self {
        Self {
            pending: String::new(),
        }
    }

    /// Append `frag`, emitting each newly-completed line (without its trailing
    /// `\n`/`\r\n`).
    pub(crate) fn push<F: FnMut(&str)>(&mut self, frag: &str, mut emit: F) {
        self.pending.push_str(frag);
        while let Some(idx) = self.pending.find('\n') {
            let rest = self.pending.split_off(idx + 1);
            let mut line = std::mem::replace(&mut self.pending, rest);
            line.pop(); // drop '\n'
            if line.ends_with('\r') {
                line.pop();
            }
            emit(&line);
        }
    }

    /// Emit any buffered partial line (no trailing newline) and clear.
    pub(crate) fn flush<F: FnMut(&str)>(&mut self, mut emit: F) {
        if !self.pending.is_empty() {
            emit(&self.pending);
            self.pending.clear();
        }
    }
}

/// Terminal (or closed) outcome of folding a stream of [`StreamChunk`]s.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ChunkOutcome {
    /// The run completed with the given full text.
    Done {
        output: String,
        /// The last message, when `output` joins several.
        final_message: Option<String>,
        session: Option<String>,
    },
    /// The provider reported a rate/usage limit.
    Limited {
        message: String,
        session: Option<String>,
    },
    /// No prompt was sent and cleanup completed.
    Unstarted(String),
    /// A quiet Devin refusal, optionally carrying evidence from host teardown.
    DevinLimited(String, Option<DevinRefusal>),
    /// The run failed with a non-limit error.
    Failed {
        message: String,
        session: Option<String>,
    },
    /// The channel closed before any terminal chunk arrived.
    Closed {
        partial: String,
        session: Option<String>,
    },
}

/// A folded stream: the terminal outcome plus whether the turn already emitted
/// assistant text to the caller's output sink. A turn whose text the user has
/// seen must not be replayed on another model (see [`crate::retry`]).
pub(crate) struct Folded {
    pub(crate) outcome: ChunkOutcome,
    pub(crate) streamed: bool,
    pub(crate) retry_barrier: bool,
}

/// Incrementally folds [`StreamChunk`]s into a [`ChunkOutcome`], surfacing text
/// deltas through an `on_delta` sink as they arrive.
pub(crate) struct ChunkReducer {
    pub(crate) usage: crate::usage::UsageAccumulator,
    buf: String,
    final_message: Option<String>,
    session: Option<String>,
    retry_barrier: bool,
}

impl ChunkReducer {
    pub(crate) fn new() -> Self {
        Self {
            usage: crate::usage::UsageAccumulator::default(),
            buf: String::new(),
            final_message: None,
            session: None,
            retry_barrier: false,
        }
    }

    pub(crate) fn retry_barrier(&self) -> bool {
        self.retry_barrier
    }

    /// Feed one chunk. Returns `Some(outcome)` when a terminal chunk arrives,
    /// `None` to keep consuming.
    pub(crate) fn step<F: FnMut(&str)>(
        &mut self,
        chunk: StreamChunk,
        on_delta: &mut F,
    ) -> Option<ChunkOutcome> {
        match chunk {
            StreamChunk::Usage(round) => {
                self.usage.add(round);
                None
            }
            StreamChunk::RetryBarrier => {
                self.retry_barrier = true;
                None
            }
            StreamChunk::SessionReady { id, ready } => {
                self.session = Some(id);
                let _ = ready.send(true);
                None
            }
            StreamChunk::Delta(d) => {
                on_delta(&d);
                self.buf.push_str(&d);
                None
            }
            StreamChunk::Session(id) => {
                self.session = Some(id);
                None
            }
            StreamChunk::FinalMessage(text) => {
                self.final_message = Some(text);
                None
            }
            StreamChunk::Done(text) => {
                let output = if text.is_empty() {
                    std::mem::take(&mut self.buf)
                } else {
                    text
                };
                Some(ChunkOutcome::Done {
                    output,
                    final_message: self.final_message.take(),
                    session: self.session.take(),
                })
            }
            StreamChunk::Unstarted(message) => Some(ChunkOutcome::Unstarted(message)),
            StreamChunk::Limit(e) => Some(ChunkOutcome::Limited {
                message: e.to_string(),
                session: self.session.take(),
            }),
            StreamChunk::PromptLimit(e) => Some(ChunkOutcome::DevinLimited(e.to_string(), None)),
            StreamChunk::DevinLimit(e, refusal) => {
                Some(ChunkOutcome::DevinLimited(e.to_string(), Some(refusal)))
            }
            StreamChunk::Error(msg) => Some(ChunkOutcome::Failed {
                message: msg,
                session: self.session.take(),
            }),
        }
    }

    /// Produce a [`ChunkOutcome::Closed`] when the stream ends without a terminal
    /// chunk.
    pub(crate) fn finish(&mut self) -> ChunkOutcome {
        ChunkOutcome::Closed {
            partial: std::mem::take(&mut self.buf),
            session: self.session.take(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reducer_usage_chunk_is_not_terminal() {
        let mut reducer = ChunkReducer::new();
        let round = crate::usage::UsageRound {
            model: None,
            counts: crate::usage::UsageCounts {
                input_tokens: Some(1),
                ..Default::default()
            },
        };
        assert!(
            reducer
                .step(StreamChunk::Usage(round), &mut |_| {})
                .is_none()
        );
        assert_eq!(
            reducer.step(StreamChunk::Done("x".into()), &mut |_| {}),
            Some(ChunkOutcome::Done {
                output: "x".into(),
                final_message: None,
                session: None
            })
        );
    }

    #[test]
    fn reducer_accumulates_usage_rounds_across_chunks() {
        let mut reducer = ChunkReducer::new();
        for (input, cache) in [(10, None), (5, Some(3))] {
            let round = crate::usage::UsageRound {
                model: None,
                counts: crate::usage::UsageCounts {
                    input_tokens: Some(input),
                    cache_read_input_tokens: cache,
                    ..Default::default()
                },
            };
            assert!(
                reducer
                    .step(StreamChunk::Usage(round), &mut |_| {})
                    .is_none()
            );
        }
        match reducer.usage.into_field("not_reported") {
            crate::usage::UsageField::Reported { totals, .. } => {
                assert_eq!(totals.input_tokens, Some(15));
                assert_eq!(totals.cache_read_input_tokens, None);
            }
            crate::usage::UsageField::Unavailable { .. } => panic!("expected reported usage"),
        }
    }

    // -- ChunkReducer ---------------------------------------------------------

    fn no_sink() -> impl FnMut(&str) {
        |_: &str| {}
    }

    #[test]
    fn reducer_accumulates_deltas_and_captures_session() {
        let mut r = ChunkReducer::new();
        let mut collected = String::new();
        let mut sink = |d: &str| collected.push_str(d);
        assert_eq!(
            r.step(StreamChunk::Session("sid-1".to_string()), &mut sink),
            None
        );
        assert_eq!(
            r.step(StreamChunk::Delta("Hello ".to_string()), &mut sink),
            None
        );
        assert_eq!(
            r.step(StreamChunk::Delta("world".to_string()), &mut sink),
            None
        );
        let out = r
            .step(StreamChunk::Done(String::new()), &mut sink)
            .unwrap_or_else(|| panic!("expected terminal"));
        assert_eq!(collected, "Hello world");
        assert_eq!(
            out,
            ChunkOutcome::Done {
                output: "Hello world".to_string(),
                final_message: None,
                session: Some("sid-1".to_string()),
            }
        );
    }

    #[test]
    fn reducer_done_text_overrides_buffered_deltas() {
        let mut r = ChunkReducer::new();
        let mut sink = no_sink();
        r.step(StreamChunk::Delta("partial".to_string()), &mut sink);
        let out = r
            .step(StreamChunk::Done("FINAL".to_string()), &mut sink)
            .unwrap_or_else(|| panic!("expected terminal"));
        assert_eq!(
            out,
            ChunkOutcome::Done {
                output: "FINAL".to_string(),
                final_message: None,
                session: None,
            }
        );
    }

    #[test]
    fn reducer_surfaces_error_chunk() {
        let mut r = ChunkReducer::new();
        let mut sink = no_sink();
        let out = r
            .step(StreamChunk::Error("boom".to_string()), &mut sink)
            .unwrap_or_else(|| panic!("expected terminal"));
        assert_eq!(
            out,
            ChunkOutcome::Failed {
                message: "boom".to_string(),
                session: None,
            }
        );
    }

    #[test]
    fn reducer_surfaces_limit_chunk_with_the_provider_detail() {
        let mut r = ChunkReducer::new();
        let mut sink = no_sink();
        let out = r
            .step(
                StreamChunk::Limit(LimitError {
                    provider: "anthropic".to_string(),
                    detail: "429; retry-after: 30".to_string(),
                }),
                &mut sink,
            )
            .unwrap_or_else(|| panic!("expected terminal"));
        match out {
            ChunkOutcome::Limited { message, .. } => {
                assert!(message.contains("anthropic"), "got: {message}");
                // The provider's own text must survive: it carries the
                // `Retry-After` hint the retry policy prefers.
                assert!(message.contains("retry-after: 30"), "got: {message}");
            }
            other => panic!("expected Limited, got {other:?}"),
        }
    }

    // -- TurnText -------------------------------------------------------------

    #[test]
    fn turn_text_keeps_every_message_separated_by_one_blank_line() {
        let mut text = TurnText::default();
        for (id, message) in [
            ("a", "one"),
            ("b", "two\n"),
            ("c", " \n"),
            ("d", "## Three"),
        ] {
            text.append(Some(id.to_string()), message);
            text.finish_message(Some(&id.to_string()));
        }
        assert_eq!(text.full_text(), "one\n\ntwo\n\n## Three");
    }

    #[test]
    fn turn_text_separates_anonymous_messages_only_when_finished() {
        let mut text = TurnText::default();
        text.append(None, "Hel");
        text.append(None, "lo");
        text.finish_message(None);
        // A boundary without open text is not a message.
        text.finish_message(None);
        text.append(None, "world");
        assert_eq!(text.full_text(), "Hello\n\nworld");
    }

    #[test]
    fn turn_text_applies_replacements_and_retractions_after_the_message_ended() {
        let mut text = TurnText::default();
        for (id, message) in [("a", "draft"), ("b", "retracted"), ("c", "end")] {
            text.append(Some(id.to_string()), message);
            text.finish_message(Some(&id.to_string()));
        }
        text.replace(Some("a".to_string()), "final".to_string());
        text.replace(Some("b".to_string()), String::new());
        assert_eq!(text.full_text(), "final\n\nend");
    }

    #[test]
    fn turn_text_returns_a_single_message_unchanged() {
        for message in ["plain", "\n  padded  \n\n\n", "no newline\r\n"] {
            let mut text = TurnText::default();
            text.append(Some("a".to_string()), message);
            assert_eq!(text.full_text(), message);
        }
    }

    #[test]
    fn a_turn_with_several_messages_also_reports_the_last_one() {
        for (messages, expected) in [
            (
                &["Let me look.", "steps: {}\n", " \n"][..],
                Some("steps: {}\n"),
            ),
            (&["steps: {}\n", ""][..], None),
            (&[][..], None),
        ] {
            let mut text = TurnText::default();
            for message in messages {
                text.append(None, message);
                text.finish_message(None);
            }
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let done = text.done(&tx);
            let mut reducer = ChunkReducer::new();
            for chunk in rx.try_iter() {
                assert!(reducer.step(chunk, &mut |_| {}).is_none());
            }
            let Some(ChunkOutcome::Done {
                output,
                final_message,
                ..
            }) = reducer.step(done, &mut |_| {})
            else {
                panic!("expected Done for {messages:?}");
            };
            assert_eq!(output, text.full_text());
            assert_eq!(final_message.as_deref(), expected, "{messages:?}");
        }
    }

    // -- LineBuffer -----------------------------------------------------------

    fn collect_lines(frags: &[&str]) -> (Vec<String>, Vec<String>) {
        let mut lb = LineBuffer::new();
        let mut lines = Vec::new();
        for f in frags {
            lb.push(f, |l| lines.push(l.to_string()));
        }
        let mut flushed = Vec::new();
        lb.flush(|l| flushed.push(l.to_string()));
        (lines, flushed)
    }

    #[test]
    fn line_buffer_emits_complete_lines_and_flushes_remainder() {
        let (lines, flushed) = collect_lines(&["Hel", "lo\nwor", "ld"]);
        assert_eq!(lines, vec!["Hello".to_string()]);
        assert_eq!(flushed, vec!["world".to_string()]);
    }

    #[test]
    fn line_buffer_handles_multiple_lines_in_one_fragment() {
        let (lines, flushed) = collect_lines(&["a\nb\nc\n"]);
        assert_eq!(
            lines,
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        assert!(flushed.is_empty(), "no partial line should remain");
    }

    #[test]
    fn line_buffer_strips_carriage_return() {
        let (lines, _) = collect_lines(&["x\r\n"]);
        assert_eq!(lines, vec!["x".to_string()]);
    }

    #[test]
    fn reducer_finish_reports_closed_with_partial() {
        let mut r = ChunkReducer::new();
        let mut sink = no_sink();
        r.step(StreamChunk::Delta("half".to_string()), &mut sink);
        assert_eq!(
            r.finish(),
            ChunkOutcome::Closed {
                partial: "half".to_string(),
                session: None,
            }
        );
    }
}
