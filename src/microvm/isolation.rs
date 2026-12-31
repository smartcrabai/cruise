//! Production admission gate for the pinned jcode microVM tool runtime.

/// Refuse admission before allocating state, spawning a worker, or starting a
/// jcode session. This is a release capability check, not an availability probe:
/// successfully starting the pinned worker cannot establish Bash isolation.
///
/// jcode v1.11.7 (632b29e76) sends stdio `bash` calls through the ordinary Bash
/// implementation, whose foreground timeout adopts unfinished work into the
/// background manager instead of killing it. A checksum-verified Linux arm64
/// worker returned `timeout_promoted: true` and wrote a canary after its deadline
/// while the worker stayed alive. Neither a completed tool reply nor an input
/// timeout cap proves that all guest work has stopped before step completion.
/// The guest agent stops that work before it passes on a reply, but this command
/// starts no agent, so it still refuses.
/// Do not replace this denial with a host fallback or a different worker.
pub(crate) fn reject_launch() -> ! {
    eprintln!(concat!(
        "cruise: microVM isolation unavailable [worker_quiescence_unverified]: ",
        "pinned jcode v1.11.7 (632b29e76) continued a Bash command after reporting its timeout",
    ));
    std::process::exit(1);
}
