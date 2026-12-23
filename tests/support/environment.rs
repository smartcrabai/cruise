//! Reads the environment a running process was started with.
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// Returns `NAME=value` entries.
pub fn of_process(pid: u32) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let pid = Pid::from_u32(pid);
    let mut system = System::new()?;
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_environ(UpdateKind::Always),
    );
    let environ = system.process(pid).ok_or("process not found")?.environ();
    if environ.is_empty() {
        return Err("process environment is not readable".into());
    }
    Ok(environ
        .iter()
        .map(|entry| entry.to_string_lossy().into_owned())
        .collect())
}
