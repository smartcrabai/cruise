//! Graceful shutdown for the Cruise daemon.

use std::future::Future;
use std::time::Duration;

use crate::application::CruiseApplication;
use crate::daemon::log;
#[cfg(unix)]
use crate::error::CruiseError;
use crate::error::Result;
use crate::webui::WebState;

/// Hard deadline between the first signal and process exit.
#[cfg(not(feature = "microvm-experimental"))]
pub(crate) const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(10);

/// A running VM is wound down inside the deadline: its tunnel is stopped, and
/// its terminate call is issued and confirmed. Nothing is collected on shutdown.
#[cfg(feature = "microvm-experimental")]
pub(crate) const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(300);

#[cfg(all(test, unix, feature = "microvm-experimental"))]
mod tests {
    use super::SHUTDOWN_GRACE_PERIOD;
    use crate::microvm::lifecycle::{CONTROLLER_TIMEOUT, HOOK_TIMEOUT};
    use std::time::Duration;

    #[test]
    fn the_grace_period_covers_a_vm_wind_down() {
        // A cancelled run stops its tunnel, waits for the agent, and confirms
        // termination with a get, a terminate and a second get, each bounded.
        let wind_down: Duration = HOOK_TIMEOUT * 3 + CONTROLLER_TIMEOUT * 3;
        assert!(
            SHUTDOWN_GRACE_PERIOD >= wind_down,
            "the grace period {SHUTDOWN_GRACE_PERIOD:?} must cover {wind_down:?}"
        );
    }
}

const HANGUP: &str = "SIGHUP";

/// Begin shutdown: cancel active operations and close every SSE stream.
pub(crate) fn begin(state: &WebState, cause: &str) {
    crate::manager_provider::begin_shutdown();
    let signalled = state.application.runtime().begin_shutdown();
    state.hub.close();
    eprintln!(
        "{}",
        log::line(&format!(
            "shutting down after {cause} (cancelling {signalled} active operation(s)); press Ctrl+C again to quit immediately"
        ))
    );
}

/// Wait until every cancelled operation has released its claim.
pub(crate) async fn wait_for_operations(application: &CruiseApplication) {
    while !application.runtime().is_idle() || !crate::manager_provider::is_idle() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(unix)]
pub(crate) struct ShutdownSignals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    quit: tokio::signal::unix::Signal,
    /// `None` when the parent ignores it, as `nohup` does.
    hangup: Option<tokio::signal::unix::Signal>,
}

#[cfg(unix)]
fn hangup_is_ignored() -> bool {
    // SAFETY: a null new action only reads the current one into the zeroed value.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGHUP, std::ptr::null(), &raw mut current) == 0
            && current.sa_sigaction == libc::SIG_IGN
    }
}

#[cfg(unix)]
impl ShutdownSignals {
    pub(crate) fn new() -> Result<Self> {
        let register = |kind| {
            tokio::signal::unix::signal(kind).map_err(|error| {
                CruiseError::Other(format!("failed to register signal handler: {error}"))
            })
        };
        Ok(Self {
            interrupt: register(tokio::signal::unix::SignalKind::interrupt())?,
            terminate: register(tokio::signal::unix::SignalKind::terminate())?,
            // By default these end the process at once: no log line, no cancellation, and
            // the running commands and agents are left behind.
            quit: register(tokio::signal::unix::SignalKind::quit())?,
            hangup: if hangup_is_ignored() {
                None
            } else {
                Some(register(tokio::signal::unix::SignalKind::hangup())?)
            },
        })
    }

    async fn recv(&mut self) -> &'static str {
        let hangup = async {
            match &mut self.hangup {
                Some(signal) => signal.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = self.interrupt.recv() => "SIGINT",
            _ = self.terminate.recv() => "SIGTERM",
            _ = self.quit.recv() => "SIGQUIT",
            _ = hangup => HANGUP,
        }
    }
}

#[cfg(not(unix))]
pub(crate) struct ShutdownSignals;

#[cfg(not(unix))]
impl ShutdownSignals {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self)
    }

    async fn recv(&mut self) -> &'static str {
        let _ = tokio::signal::ctrl_c().await;
        "Ctrl+C"
    }
}

/// Production signal future: the first signal starts graceful shutdown and
/// arms a hard-deadline watchdog. A second signal quits immediately. Returns the cause.
pub(crate) async fn production_signal<F>(
    mut signals: ShutdownSignals,
    control: tokio::sync::oneshot::Receiver<()>,
    monitor: F,
) -> &'static str
where
    F: Future<Output = ()> + Send,
{
    let cause = tokio::select! {
        signal = signals.recv() => signal,
        result = control => {
            if result.is_err() {
                signals.recv().await
            } else {
                "an API request"
            }
        },
        () = monitor => "its registry record was removed or replaced",
    };
    std::thread::spawn(|| {
        std::thread::sleep(SHUTDOWN_GRACE_PERIOD);
        eprintln!(
            "{}",
            log::line(&format!(
                "shutdown did not finish within {}s; exiting",
                SHUTDOWN_GRACE_PERIOD.as_secs()
            ))
        );
        std::process::exit(1);
    });
    tokio::spawn(async move {
        // A closing terminal can send several hangups; they do not ask for a forced exit.
        let mut signal = signals.recv().await;
        while signal == HANGUP {
            signal = signals.recv().await;
        }
        eprintln!("{}", log::line(&format!("forced exit after {signal}")));
        std::process::exit(130);
    });
    cause
}
