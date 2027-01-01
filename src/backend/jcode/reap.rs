//! Stops the commands a failed, timed-out or interrupted attempt left running.
//!
//! A target is a descendant of the attempt's private runtime, or a process
//! whose `JCODE_HOME` is exactly the conversation's private home (which also
//! finds commands that left the process tree and kept their environment), plus
//! the descendants of those. Names, arguments, ages and partial matches never
//! select a process. Cruise itself, its ancestors and pid 1 are never signaled,
//! and no signal is ever sent to a process group.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::Path;

const JCODE_HOME_ENV: &str = "JCODE_HOME";

/// A process, pinned to its start time so that a reused pid is another process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Identity {
    pid: u32,
    start: u64,
}

#[derive(Clone, Copy)]
struct Process {
    identity: Identity,
    parent: u32,
    /// `JCODE_HOME` is exactly the private home.
    marked: bool,
}

/// The processes that already carry this private home. Taken before the prompt
/// is sent, these are the runtime itself rather than commands.
pub(super) fn runtime_processes(home: &Path) -> Vec<Identity> {
    let Ok(processes) = platform::list(&marker(home)) else {
        return Vec::new();
    };
    let excluded = excluded(&processes);
    processes
        .iter()
        .filter(|process| process.marked && !excluded.contains(&process.identity.pid))
        .map(|process| process.identity)
        .collect()
}

/// Whether there are `processes` and every one of them is still running.
pub(super) fn all_running(home: &Path, processes: &[Identity]) -> bool {
    !processes.is_empty()
        && platform::list(&marker(home)).is_ok_and(|live| {
            processes
                .iter()
                .all(|identity| live.iter().any(|process| process.identity == *identity))
        })
}

/// The commands running now, to be found again once their parents are gone.
pub(super) fn commands(home: &Path, runtime: &[Identity]) -> Vec<Identity> {
    platform::list(&marker(home))
        .map(|processes| targets(&processes, runtime, &[], &std::collections::HashSet::new()))
        .unwrap_or_default()
}

/// Kill every command of this home and every `known` one, sparing the `runtime`
/// processes, and confirm that none survives. An error means survivors cannot
/// be ruled out.
pub(super) fn stop_commands(
    home: &Path,
    runtime: &[Identity],
    known: &[Identity],
) -> Result<(), String> {
    platform::stop(&marker(home), runtime, known)
        .map_err(|error| format!("could not confirm that its commands stopped: {error}"))
}

/// Kill everything this process started, and confirm that none survives.
/// `spare_worker` keeps the direct child `worker` but not its descendants.
///
/// On Linux the caller must be a child subreaper, so that every orphan stays
/// its descendant. Elsewhere an orphan is only found in the worker's process
/// group. That is enough to test the guest agent, but only Linux can be a guest.
#[cfg(all(unix, feature = "microvm-experimental"))]
pub(crate) fn stop_descendants(
    worker: u32,
    spare_worker: bool,
    spared_pids: &HashSet<u32>,
) -> Result<(), String> {
    let this = std::process::id();
    let list = || {
        let mut processes = platform::list_unmarked()?;
        for process in &mut processes {
            process.marked =
                process.parent == this || platform::in_group(process.identity.pid, worker);
        }
        Ok(processes)
    };
    let stop = || {
        let runtime: Vec<_> = list()?
            .iter()
            .filter(|process| spare_worker && process.identity.pid == worker)
            .map(|process| process.identity)
            .collect();
        if spare_worker && runtime.is_empty() {
            return Err(std::io::Error::other("the worker already exited"));
        }
        unix::stop(&runtime, &[], spared_pids, list, platform::signal)
    };
    stop().map_err(|error| format!("could not confirm that guest processes stopped: {error}"))
}

fn marker(home: &Path) -> OsString {
    let mut marker = OsString::from(JCODE_HOME_ENV);
    marker.push("=");
    marker.push(home.as_os_str());
    marker
}

/// Cruise and everything above it.
fn excluded(processes: &[Process]) -> HashSet<u32> {
    let parents: HashMap<u32, u32> = processes
        .iter()
        .map(|process| (process.identity.pid, process.parent))
        .collect();
    let mut excluded = HashSet::from([0, 1]);
    let mut pid = std::process::id();
    while excluded.insert(pid) {
        let Some(parent) = parents.get(&pid) else {
            break;
        };
        pid = *parent;
    }
    excluded
}

/// The processes to stop: the marked and known ones and the descendants of
/// those and of the runtime, without the runtime itself.
fn targets(
    processes: &[Process],
    runtime: &[Identity],
    known: &[Identity],
    spared_pids: &HashSet<u32>,
) -> Vec<Identity> {
    let excluded = excluded(processes);
    let spared: HashSet<Identity> = runtime.iter().copied().collect();
    let mut selected: HashSet<u32> = processes
        .iter()
        .filter(|process| !excluded.contains(&process.identity.pid))
        .filter(|process| !spared_pids.contains(&process.identity.pid))
        .filter(|process| {
            process.marked
                || spared.contains(&process.identity)
                || known.contains(&process.identity)
        })
        .map(|process| process.identity.pid)
        .collect();
    loop {
        let before = selected.len();
        for process in processes {
            if !excluded.contains(&process.identity.pid) && selected.contains(&process.parent) {
                selected.insert(process.identity.pid);
            }
        }
        if selected.len() == before {
            break;
        }
    }
    processes
        .iter()
        .map(|process| process.identity)
        .filter(|identity| selected.contains(&identity.pid) && !spared.contains(identity))
        .filter(|identity| !spared_pids.contains(&identity.pid))
        .collect()
}

#[cfg(unix)]
mod unix {
    use super::{Identity, Process, targets};
    use std::collections::HashSet;
    use std::io;
    use std::time::{Duration, Instant};

    const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
    const POLL_INTERVAL: Duration = Duration::from_millis(20);

    /// Freeze the runtime so it starts nothing new, freeze targets until no new
    /// one appears, then kill them all. A failure never leaves a process
    /// stopped: every target is still killed and the runtime resumed.
    pub(super) fn stop(
        runtime: &[Identity],
        known: &[Identity],
        spared_pids: &HashSet<u32>,
        list: impl Fn() -> io::Result<Vec<Process>>,
        signal: impl Fn(Identity, i32) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut result = runtime
            .iter()
            .try_for_each(|identity| signal(*identity, libc::SIGSTOP))
            .and_then(|()| kill_targets(runtime, known, spared_pids, list, &signal));
        for identity in runtime {
            result = result.and(signal(*identity, libc::SIGCONT));
        }
        result
    }

    fn kill_targets(
        runtime: &[Identity],
        known: &[Identity],
        spared_pids: &HashSet<u32>,
        list: impl Fn() -> io::Result<Vec<Process>>,
        signal: &impl Fn(Identity, i32) -> io::Result<()>,
    ) -> io::Result<()> {
        let deadline = Instant::now() + SETTLE_TIMEOUT;
        // Killed processes stay targets: their children are reparented and would
        // otherwise drop out of the tree.
        let mut frozen = HashSet::new();
        let froze = freeze(
            &mut frozen,
            deadline,
            runtime,
            known,
            spared_pids,
            &list,
            signal,
        );
        // Even when freezing failed: nothing may stay stopped.
        let mut killed = Ok(());
        for identity in &frozen {
            killed = killed.and(signal(*identity, libc::SIGKILL));
        }
        froze.and(killed)?;
        loop {
            let processes = list()?;
            let mut survivors = targets(&processes, runtime, known, spared_pids);
            survivors.extend(
                processes
                    .iter()
                    .map(|process| process.identity)
                    .filter(|identity| frozen.contains(identity)),
            );
            if survivors.is_empty() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other("a process survived SIGKILL"));
            }
            for identity in survivors {
                signal(identity, libc::SIGKILL)?;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    /// Stop targets until no new one appears. `frozen` holds every process a
    /// stop was attempted on, also when this fails.
    fn freeze(
        frozen: &mut HashSet<Identity>,
        deadline: Instant,
        runtime: &[Identity],
        known: &[Identity],
        spared_pids: &HashSet<u32>,
        list: &impl Fn() -> io::Result<Vec<Process>>,
        signal: &impl Fn(Identity, i32) -> io::Result<()>,
    ) -> io::Result<()> {
        loop {
            let mut found = targets(&list()?, runtime, known, spared_pids);
            found.retain(|identity| !frozen.contains(identity));
            if found.is_empty() {
                return Ok(());
            }
            for identity in found {
                frozen.insert(identity);
                signal(identity, libc::SIGSTOP)?;
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other("new processes kept appearing"));
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{Identity, Process};
    use std::collections::HashSet;
    use std::ffi::OsStr;
    use std::fs;
    use std::io::{self, Read as _};
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::time::{Duration, Instant};

    /// How long one process may stay inside `execve` before it is left unmarked.
    const EXEC_TIMEOUT: Duration = Duration::from_secs(1);
    const EXEC_POLL_INTERVAL: Duration = Duration::from_millis(1);

    /// Live processes. A zombie runs nothing and is left to its parent, unless
    /// only its main thread exited: its other threads then still run.
    pub(super) fn list(marker: &OsStr) -> io::Result<Vec<Process>> {
        // Larger than a usual environment; grown when one is not.
        let mut buffer = vec![0; 128 * 1024];
        list_marked(|pid| has_environment(pid, marker, &mut buffer))
    }

    #[cfg(feature = "microvm-experimental")]
    pub(super) fn list_unmarked() -> io::Result<Vec<Process>> {
        list_marked(|_| false)
    }

    fn list_marked(mut marked: impl FnMut(u32) -> bool) -> io::Result<Vec<Process>> {
        let mut processes = Vec::new();
        for entry in fs::read_dir("/proc")? {
            let Some(pid) = entry?
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            if let Some(mut process) = read(pid) {
                process.marked = marked(pid);
                processes.push(process);
            }
        }
        Ok(processes)
    }

    fn read(pid: u32) -> Option<Process> {
        let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
        let fields = fields(&stat)?;
        let dead = match *fields.first()? {
            "X" => true,
            // num_threads, field 20 of proc(5), counts the dead main thread.
            "Z" => {
                !cfg!(feature = "microvm-experimental")
                    || matches!(fields.get(17), Some(&"0" | &"1"))
            }
            _ => false,
        };
        if dead {
            return None;
        }
        Some(Process {
            identity: Identity {
                pid,
                start: fields.get(19)?.parse().ok()?,
            },
            parent: fields.get(1)?.parse().ok()?,
            marked: false,
        })
    }

    /// An environment reads as empty while its process is inside `execve`, so an
    /// empty read counts only once the process is known to have none.
    fn has_environment(pid: u32, marker: &OsStr, buffer: &mut Vec<u8>) -> bool {
        let deadline = Instant::now() + EXEC_TIMEOUT;
        loop {
            let Ok(environment) = environment(pid, buffer) else {
                return false;
            };
            if !environment.is_empty() {
                return environment
                    .split(|byte| *byte == 0)
                    .any(|entry| entry == marker.as_bytes());
            }
            if has_no_environment(pid) || Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(EXEC_POLL_INTERVAL);
        }
    }

    /// The whole environment from one `read`. Reading it in pieces can end early
    /// without an error when the process calls `execve` in between.
    fn environment(pid: u32, buffer: &mut Vec<u8>) -> io::Result<&[u8]> {
        loop {
            let len = fs::File::open(format!("/proc/{pid}/environ"))?.read(buffer)?;
            if len < buffer.len() {
                return Ok(&buffer[..len]);
            }
            buffer.resize(buffer.len() * 2, 0);
        }
    }

    /// No memory of its own (a kernel thread, or gone), or a finished `execve`
    /// that was given no variable. `execve` sets the end of the code after the
    /// environment bounds, which can be equal before then.
    fn has_no_environment(pid: u32) -> bool {
        let Ok(stat) = fs::read(format!("/proc/{pid}/stat")) else {
            return true;
        };
        let Some(fields) = fields(&stat) else {
            return true;
        };
        // vsize, endcode, env_start and env_end are fields 23, 27, 50 and 51 of
        // proc(5).
        fields.get(20) == Some(&"0")
            || (fields.get(24) != Some(&"0")
                && fields.get(47) != Some(&"0")
                && fields.get(47) == fields.get(48))
    }

    /// The fields after the command name, which may hold anything: index 0 is
    /// field 3 of proc(5).
    fn fields(stat: &[u8]) -> Option<Vec<&str>> {
        let rest = &stat[stat.iter().rposition(|byte| *byte == b')')? + 1..];
        Some(std::str::from_utf8(rest).ok()?.split_whitespace().collect())
    }

    pub(super) fn stop(marker: &OsStr, runtime: &[Identity], known: &[Identity]) -> io::Result<()> {
        super::unix::stop(runtime, known, &HashSet::new(), || list(marker), signal)
    }

    /// The subreaper's process tree is complete without groups.
    #[cfg(feature = "microvm-experimental")]
    pub(super) fn in_group(_pid: u32, _group: u32) -> bool {
        false
    }

    /// Signal exactly this process. A process that is already gone is stopped.
    pub(super) fn signal(identity: Identity, signal: i32) -> io::Result<()> {
        let pid = i32::try_from(identity.pid).map_err(io::Error::other)?;
        // SAFETY: pidfd_open takes a pid and flags and returns an owned fd.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        let pidfd = i32::try_from(fd)
            .ok()
            .filter(|fd| *fd >= 0)
            // SAFETY: the descriptor was just returned to this call alone.
            .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
        // Checked after the pidfd pins the process, so the pid cannot be reused
        // between this check and the signal.
        if read(identity.pid).is_none_or(|process| process.identity != identity) {
            return Ok(());
        }
        let sent = if let Some(pidfd) = pidfd {
            // SAFETY: a live pidfd, a valid signal and no extra siginfo.
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    pidfd.as_raw_fd(),
                    signal,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            }
        } else {
            // SAFETY: a positive pid names one process, never a group.
            i64::from(unsafe { libc::kill(pid, signal) })
        };
        if sent == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(error)
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use super::{Identity, Process};
    use std::ffi::OsStr;
    use std::io;
    use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};

    fn system() -> io::Result<System> {
        let mut system = System::new().map_err(io::Error::other)?;
        system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_environ(UpdateKind::Always),
        );
        Ok(system)
    }

    fn processes(system: &System, marker: &OsStr) -> Vec<Process> {
        system
            .processes()
            .iter()
            .filter(|(_, process)| {
                !matches!(
                    process.status(),
                    ProcessStatus::Zombie | ProcessStatus::Dead
                )
            })
            .map(|(pid, process)| Process {
                identity: Identity {
                    pid: pid.as_u32(),
                    start: process.start_time(),
                },
                parent: process.parent().map_or(0, Pid::as_u32),
                marked: process.environ().iter().any(|entry| entry == marker),
            })
            .collect()
    }

    pub(super) fn list(marker: &OsStr) -> io::Result<Vec<Process>> {
        system().map(|system| processes(&system, marker))
    }

    #[cfg(all(unix, feature = "microvm-experimental"))]
    pub(super) fn list_unmarked() -> io::Result<Vec<Process>> {
        list(OsStr::new(""))
    }

    #[cfg(all(unix, feature = "microvm-experimental"))]
    pub(super) fn in_group(pid: u32, group: u32) -> bool {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        // SAFETY: getpgid only reads the process table.
        u32::try_from(unsafe { libc::getpgid(pid) }) == Ok(group)
    }

    #[cfg(unix)]
    pub(super) fn stop(marker: &OsStr, runtime: &[Identity], known: &[Identity]) -> io::Result<()> {
        super::unix::stop(
            runtime,
            known,
            &std::collections::HashSet::new(),
            || list(marker),
            signal,
        )
    }

    #[cfg(unix)]
    fn start_time(pid: u32) -> io::Result<Option<u64>> {
        let pid = Pid::from_u32(pid);
        let mut system = System::new().map_err(io::Error::other)?;
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::nothing(),
        );
        Ok(system.process(pid).map(sysinfo::Process::start_time))
    }

    #[cfg(unix)]
    pub(super) fn signal(identity: Identity, signal: i32) -> io::Result<()> {
        // Only this process: a full listing per signal is slow and can fail
        // between stopping a process and killing it.
        if start_time(identity.pid)? != Some(identity.start) {
            return Ok(());
        }
        let pid = i32::try_from(identity.pid).map_err(io::Error::other)?;
        // SAFETY: a positive pid names one process, never a group.
        if unsafe { libc::kill(pid, signal) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(error)
        }
    }

    /// Kills what can be found, but a parent chain is not reliable enough here
    /// to prove that nothing survived.
    #[cfg(not(unix))]
    pub(super) fn stop(marker: &OsStr, runtime: &[Identity], known: &[Identity]) -> io::Result<()> {
        let system = system()?;
        for identity in super::targets(
            &processes(&system, marker),
            runtime,
            known,
            &std::collections::HashSet::new(),
        ) {
            if let Some(process) = system.process(Pid::from_u32(identity.pid))
                && process.start_time() == identity.start
            {
                let _ = process.kill();
            }
        }
        Err(io::Error::other(
            "stopping every descendant cannot be verified on this platform",
        ))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
