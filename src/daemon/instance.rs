//! Persistent, private registry for the single local Cruise daemon.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use fs2::FileExt as _;
use serde::{Deserialize, Serialize};

use crate::error::{CruiseError, Result};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InstanceRecord {
    pub schema_version: u32,
    pub instance_id: String,
    pub mode: String,
    pub pid: u32,
    pub process_started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_identity: Option<String>,
    pub host: String,
    pub port: u16,
    pub origin: String,
    pub token: String,
    #[serde(default)]
    pub port_explicit: bool,
    pub version: String,
    pub executable: PathBuf,
    pub working_dir: PathBuf,
    pub log_path: Option<PathBuf>,
    pub started_at: u64,
}

impl InstanceRecord {
    #[must_use]
    pub(crate) fn is_live(&self) -> bool {
        self.verify_identity().unwrap_or(false)
    }

    pub(crate) fn verify_identity(&self) -> Result<bool> {
        verify_process_identity(
            self.pid,
            self.process_started_at,
            self.process_identity.as_deref(),
            "legacy daemon record",
            "daemon",
        )
    }
}
/// Verifies the PID, precise process identity, and process start time in a registry record.
pub(crate) fn verify_process_identity(
    pid: u32,
    process_started_at: u64,
    expected_identity: Option<&str>,
    record_label: &str,
    process_label: &str,
) -> Result<bool> {
    if process_definitely_absent(pid) || process_has_exited(pid) {
        return Ok(false);
    }
    let expected = expected_identity.ok_or_else(|| {
        CruiseError::Other(format!(
            "{record_label} has no precise process identity; verify the process manually before removing the record"
        ))
    })?;
    let actual = match precise_identity(pid) {
        Some(identity) => identity,
        None if process_definitely_absent(pid) => return Ok(false),
        None => {
            return Err(CruiseError::Other(format!(
                "cannot verify {process_label} process identity for PID {pid}; record retained"
            )));
        }
    };
    if expected != actual {
        return Ok(false);
    }
    match process_start_time(pid) {
        Some(started_at) => Ok(process_started_at == started_at),
        None if process_definitely_absent(pid) || process_has_exited(pid) => Ok(false),
        None => Err(CruiseError::Other(format!(
            "cannot verify {process_label} process start time for PID {pid}; record retained"
        ))),
    }
}

pub(crate) trait ProcessTarget {
    fn pid(&self) -> u32;
    #[cfg(windows)]
    fn expected_process_identity(&self) -> Option<&str>;
    fn verify_identity(&self) -> Result<bool>;
    fn process_label(&self) -> &'static str;
}

impl ProcessTarget for InstanceRecord {
    fn pid(&self) -> u32 {
        self.pid
    }

    #[cfg(windows)]
    fn expected_process_identity(&self) -> Option<&str> {
        self.process_identity.as_deref()
    }

    fn verify_identity(&self) -> Result<bool> {
        InstanceRecord::verify_identity(self)
    }

    fn process_label(&self) -> &'static str {
        "daemon"
    }
}
/// Whether the process has ended and only waits for its parent to reap it. In a container
/// whose first process reaps nothing, a killed daemon stays in this state.
pub(crate) fn process_has_exited(pid: u32) -> bool {
    // sysinfo on macOS does not list zombie processes
    // (GuillaumeGomez/sysinfo#1838), but `proc_pidinfo` fails with zero for
    // them, which is the same signal upstream uses. Checking it here keeps the
    // caller working without waiting on the crate.
    #[cfg(target_os = "macos")]
    {
        let Ok(native_pid) = i32::try_from(pid) else {
            return false;
        };
        if native_pid <= 0 {
            return false;
        }
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = match i32::try_from(std::mem::size_of::<libc::proc_bsdinfo>()) {
            Ok(size) => size,
            Err(_) => return false,
        };
        let result = unsafe {
            libc::proc_pidinfo(
                native_pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        if result <= 0 {
            return unsafe { libc::kill(native_pid, 0) } == 0
                || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        }
    }
    let Ok(mut system) = sysinfo::System::new() else {
        return false;
    };
    let pid = sysinfo::Pid::from_u32(pid);
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
    system.process(pid).is_some_and(|process| {
        matches!(
            process.status(),
            sysinfo::ProcessStatus::Zombie | sysinfo::ProcessStatus::Dead
        )
    })
}

/// Return a process's OS start time, in Unix seconds, if it can be inspected.
#[must_use]
pub(crate) fn process_start_time(pid: u32) -> Option<u64> {
    let mut system = sysinfo::System::new().ok()?;
    let pid = sysinfo::Pid::from_u32(pid);
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
    system.process(pid).and_then(|process| {
        if matches!(
            process.status(),
            sysinfo::ProcessStatus::Zombie | sysinfo::ProcessStatus::Dead
        ) {
            None
        } else {
            Some(process.start_time())
        }
    })
}

#[cfg(unix)]
pub(crate) fn process_definitely_absent(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    unsafe {
        libc::kill(pid, 0) != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
}

#[cfg(windows)]
pub(crate) fn process_definitely_absent(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if !handle.is_null() {
            // An exited process remains openable while another process holds a
            // handle to it. A signaled process handle proves it has exited.
            let exited = WaitForSingleObject(handle, 0) == WAIT_OBJECT_0;
            CloseHandle(handle);
            return exited;
        }
        io::Error::last_os_error().raw_os_error() == Some(87)
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn process_definitely_absent(_pid: u32) -> bool {
    false
}

#[cfg(target_os = "linux")]
#[must_use]
pub(crate) fn precise_identity(pid: u32) -> Option<String> {
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let ticks: u64 = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()?;
    Some(format!("linux:{}:{ticks}", boot.trim()))
}

#[cfg(target_os = "macos")]
#[must_use]
pub(crate) fn precise_identity(pid: u32) -> Option<String> {
    let native_pid = i32::try_from(pid).ok()?;
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = i32::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    let result = unsafe {
        libc::proc_pidinfo(
            native_pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if result != size || info.pbi_pid != pid {
        return None;
    }
    Some(format!(
        "macos:{}:{}",
        info.pbi_start_tvsec, info.pbi_start_tvusec
    ))
}

#[cfg(windows)]
#[must_use]
pub(crate) fn precise_identity(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut creation: FILETIME = std::mem::zeroed();
        let mut exit: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        let ok = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user);
        CloseHandle(handle);
        if ok == 0 {
            return None;
        }
        Some(format!(
            "windows:{}:{}",
            creation.dwHighDateTime, creation.dwLowDateTime
        ))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
#[must_use]
pub(crate) fn precise_identity(_pid: u32) -> Option<String> {
    None
}

#[must_use]
pub(crate) fn new_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Compare bearer tokens without short-circuiting on a byte mismatch.
#[must_use]
pub(crate) fn tokens_match(expected: &str, actual: &str) -> bool {
    let a = expected.as_bytes();
    let b = actual.as_bytes();
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= usize::from(a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0));
    }
    !a.is_empty() && diff == 0
}

#[derive(Clone, Debug)]
pub(crate) struct Registry {
    dir: PathBuf,
}

/// The lock is released when this value is dropped.
pub(crate) struct RegistryLock(File);

impl Drop for RegistryLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl Registry {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self::at(crate::paths::state_dir()?.join("daemon")))
    }

    #[must_use]
    pub(crate) fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    #[must_use]
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }
    #[must_use]
    pub(crate) fn record_path(&self) -> PathBuf {
        self.dir.join("instance.json")
    }
    #[must_use]
    pub(crate) fn log_path(&self) -> PathBuf {
        self.dir.join("daemon.log")
    }

    pub(crate) fn prepare(&self) -> Result<()> {
        fs::create_dir_all(&self.dir)?;
        private_dir(&self.dir)?;
        Ok(())
    }

    pub(crate) fn lock(&self) -> Result<RegistryLock> {
        self.prepare()?;
        let file = private_open(&self.dir.join("instance.lock"), false)?;
        file.lock_exclusive()?;
        Ok(RegistryLock(file))
    }

    /// `None` while another command holds the lock.
    pub(crate) fn try_lock(&self) -> Result<Option<RegistryLock>> {
        self.prepare()?;
        let file = private_open(&self.dir.join("instance.lock"), false)?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(RegistryLock(file))),
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn read(&self) -> Result<Option<InstanceRecord>> {
        let bytes = match fs::read(self.record_path()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let record: InstanceRecord = serde_json::from_slice(&bytes).map_err(|error| {
            CruiseError::Other(format!("invalid daemon instance record: {error}"))
        })?;
        if record.schema_version != 1 {
            return Err(CruiseError::Other(format!(
                "unsupported daemon instance schema version: {}",
                record.schema_version
            )));
        }
        if !matches!(record.mode.as_str(), "foreground" | "daemon") {
            return Err(CruiseError::Other(
                "invalid daemon instance mode".to_owned(),
            ));
        }
        Ok(Some(record))
    }

    pub(crate) fn read_for_start(&self) -> Result<Option<InstanceRecord>> {
        self.read().map_err(|error| CruiseError::Other(format!(
            "cannot safely start daemon: {error}; verify no daemon is running, then inspect and remove the instance record at {}",
            self.record_path().display()
        )))
    }

    /// Publish via a private, uniquely named temporary file and atomic rename.
    pub(crate) fn write(&self, record: &InstanceRecord) -> Result<()> {
        self.prepare()?;
        let temp = self
            .dir
            .join(format!(".instance-{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| -> Result<()> {
            let mut file = private_open(&temp, true)?;
            serde_json::to_writer(&mut file, record)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, self.record_path())?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }

    pub(crate) fn remove(&self) -> Result<()> {
        match fs::remove_file(self.record_path()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn remove_if_owned(&self, instance_id: &str) -> Result<bool> {
        if self.read()?.is_some_and(|r| r.instance_id == instance_id) {
            self.remove()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

fn private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    crate::platform::set_owner_only_acl(path)?;
    Ok(())
}

fn private_open(path: &Path, create_new: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    if create_new {
        options.create_new(true);
    } else {
        options.create(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(windows)]
    crate::platform::set_owner_only_acl(path)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> Result<InstanceRecord> {
        let pid = std::process::id();
        Ok(InstanceRecord {
            schema_version: 1,
            instance_id: "test-id".into(),
            mode: "foreground".into(),
            pid,
            process_started_at: process_start_time(pid).ok_or_else(|| {
                CruiseError::Other("current process start time unavailable".into())
            })?,
            process_identity: precise_identity(pid),
            host: "127.0.0.1".into(),
            port: 1234,
            origin: "http://127.0.0.1:1234/".into(),
            token: new_token(),
            port_explicit: true,
            version: env!("CARGO_PKG_VERSION").into(),
            executable: "test".into(),
            working_dir: ".".into(),
            log_path: None,
            started_at: 1,
        })
    }

    /// As a killed daemon in a container whose first process reaps nothing.
    #[cfg(unix)]
    #[test]
    fn unreaped_process_is_not_live() -> Result<()> {
        let mut child = std::process::Command::new("sleep").arg("60").spawn()?;
        let mut record = record()?;
        record.pid = child.id();
        record.process_started_at = process_start_time(child.id())
            .ok_or_else(|| CruiseError::Other("child start time unavailable".into()))?;
        record.process_identity = precise_identity(child.id());
        let config = crate::session_config::SessionConfigRef::InlineSnapshot;
        let mut session =
            crate::session::SessionState::new("s".into(), ".".into(), config, "i".into());
        session.set_runner_to_process(child.id());
        assert!(record.verify_identity()? && session.is_runner_alive());
        child.kill()?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !process_has_exited(child.id()) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!record.verify_identity()?);
        assert!(!session.is_runner_alive());
        child.wait()?;
        Ok(())
    }

    #[test]
    fn round_trip_identity_and_owned_cleanup() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let registry = Registry::at(temp.path().join("daemon"));
        let _guard = registry.lock()?;
        let record = record()?;
        assert!(record.is_live());
        let mut reused = record.clone();
        reused.process_identity = Some("different-process-in-same-second".to_owned());
        assert_eq!(reused.pid, record.pid);
        assert_eq!(reused.process_started_at, record.process_started_at);
        assert!(!reused.verify_identity()?);
        let mut wrong_start = record.clone();
        wrong_start.process_started_at += 1;
        assert!(!wrong_start.verify_identity()?);
        registry.write(&record)?;
        assert_eq!(
            registry
                .read()?
                .ok_or_else(|| CruiseError::Other("missing record".into()))?
                .instance_id,
            "test-id"
        );
        assert!(!registry.remove_if_owned("someone-else")?);
        assert!(registry.remove_if_owned("test-id")?);
        assert!(registry.read()?.is_none());
        Ok(())
    }

    #[test]
    fn registry_lock_blocks_another_handle_until_drop() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let registry = Registry::at(temp.path().join("daemon"));
        let guard = registry.lock()?;
        let other = private_open(&registry.dir().join("instance.lock"), false)?;
        let Err(err) = fs2::FileExt::try_lock_exclusive(&other) else {
            return Err(CruiseError::Other(
                "second lock unexpectedly succeeded".into(),
            ));
        };
        assert_eq!(err.kind(), fs2::lock_contended_error().kind());
        drop(guard);
        fs2::FileExt::try_lock_exclusive(&other)?;
        fs2::FileExt::unlock(&other)?;
        Ok(())
    }

    #[test]
    fn rejects_unknown_fields_and_versions() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let registry = Registry::at(temp.path().join("daemon"));
        let mut value = serde_json::to_value(record()?)?;
        registry.prepare()?;
        value["unknown"] = true.into();
        fs::write(registry.record_path(), value.to_string())?;
        assert!(registry.read().is_err());
        value
            .as_object_mut()
            .ok_or_else(|| CruiseError::Other("record is not an object".into()))?
            .remove("unknown");
        value["schema_version"] = 2.into();
        fs::write(registry.record_path(), value.to_string())?;
        assert!(registry.read().is_err());
        Ok(())
    }

    #[test]
    fn tokens_have_expected_shape_and_compare() {
        let token = new_token();
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(tokens_match(&token, &token));
        assert!(!tokens_match(&token, &token[..63]));
        assert!(!tokens_match(&token, &"z".repeat(64)));
    }

    #[cfg(unix)]
    #[test]
    fn registry_permissions_are_private() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir()?;
        let registry = Registry::at(temp.path().join("daemon"));
        let _guard = registry.lock()?;
        registry.write(&record()?)?;
        assert_eq!(
            fs::metadata(registry.dir())?.permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(registry.record_path())?.permissions().mode() & 0o777,
            0o600
        );
        Ok(())
    }
}
