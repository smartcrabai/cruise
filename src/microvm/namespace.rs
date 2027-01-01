//! Starts the guest agent as PID 1 of fresh PID, network and mount namespaces.
//! The in-VM endpoint runs this command once for each tunnel session.
//!
//! This process unshares the namespaces, makes the mount table private, brings
//! up the loopback interface and installs a loopback resolver. It then forks the
//! guest agent. That child is the first fork after the unshare, so it is PID 1
//! of the new PID namespace. Its `pre_exec` mounts a fresh `/proc`, which has to
//! happen inside the namespace, and drops every privilege before the agent runs.

use clap::Args;
use std::ffi::OsString;
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::path::PathBuf;
use std::process::{Command, ExitStatus};

/// The unprivileged account the guest agent and the model's processes run as.
/// The image creates it.
pub const GUEST_UID: u32 = 10001;
pub const GUEST_GID: u32 = 10001;
/// The only environment variables that cross into the namespace. Everything else
/// the endpoint was started with, including any secret, stays behind.
pub(super) const INHERITED_VARIABLES: [&str; 4] =
    ["PATH", "HOME", "JCODE_HOME", "JCODE_NO_TELEMETRY"];
#[cfg(target_os = "linux")]
const LOOPBACK_RESOLVER: &str = "nameserver 127.0.0.1\n";
/// The kernel's version 3 capability header, which has two data records.
#[cfg(target_os = "linux")]
const CAPABILITY_VERSION_3: u32 = 0x2008_0522;
/// `IFF_UP` from `linux/if.h`.
#[cfg(target_os = "linux")]
const IFF_UP: libc::c_short = 0x1;
#[cfg(target_os = "linux")]
const RESOLVER_FILE: &str = "/etc/resolv.conf";

/// What the guest agent needs to start inside the namespaces.
#[derive(Args, Clone, Debug)]
pub struct GuestLaunch {
    /// Pinned jcode executable inside the guest.
    #[arg(long)]
    pub jcode: PathBuf,
    /// Workspace directory inside the guest.
    #[arg(long)]
    pub workdir: PathBuf,
    /// User the guest agent and the model's processes run as. Must not be root.
    #[arg(long, default_value_t = GUEST_UID)]
    pub guest_uid: u32,
    /// Group the guest agent and the model's processes run as.
    #[arg(long, default_value_t = GUEST_GID)]
    pub guest_gid: u32,
}

impl GuestLaunch {
    /// # Errors
    ///
    /// Returns an error when the guest user is root.
    pub fn validate(&self) -> io::Result<()> {
        if self.guest_uid == 0 {
            return Err(io::Error::other(
                "the guest user must not be root: the model's processes would keep root",
            ));
        }
        Ok(())
    }

    /// The arguments that make `internal microvm-namespace` run this launch.
    #[must_use]
    pub fn arguments(&self) -> Vec<OsString> {
        let mut arguments = vec![OsString::from("--jcode"), self.jcode.clone().into()];
        arguments.extend([OsString::from("--workdir"), self.workdir.clone().into()]);
        arguments.extend([
            OsString::from("--guest-uid"),
            self.guest_uid.to_string().into(),
            OsString::from("--guest-gid"),
            self.guest_gid.to_string().into(),
        ]);
        arguments
    }
}

/// Runs the guest agent in its namespaces and returns its exit code.
#[must_use]
pub fn run(launch: &GuestLaunch) -> i32 {
    match enter_and_run(launch) {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!("cruise: microVM guest could not start: {error}");
            1
        }
    }
}

/// Names the setup step an error came from; the raw OS error alone does not.
#[cfg(target_os = "linux")]
fn at(step: &'static str) -> impl Fn(io::Error) -> io::Error {
    move |error| io::Error::other(format!("{step}: {error}"))
}

#[cfg(target_os = "linux")]
fn enter_and_run(launch: &GuestLaunch) -> io::Result<ExitStatus> {
    launch.validate()?;
    let mut guest = guest_command(launch)?;
    unshare(libc::CLONE_NEWNS | libc::CLONE_NEWNET | libc::CLONE_NEWPID).map_err(at("unshare"))?;
    make_mounts_private().map_err(at("make mounts private"))?;
    bring_up_loopback().map_err(at("bring up loopback"))?;
    // The VM's root filesystem is read-only (measured). The workspace and the
    // guest's home must take writes, and the platform's own mounts cannot be
    // relied on, so both are fresh tmpfs here. Nothing is lost: a VM serves one
    // session and the result is imported before it is destroyed.
    // The scratch tmpfs comes first: tools need a writable /tmp and the
    // resolver file lives there. Sticky and world-writable like a real /tmp.
    mount_tmpfs(std::path::Path::new("/tmp"), 0, 0, 0o1777).map_err(at("mount tmpfs over /tmp"))?;
    mount_tmpfs(&launch.workdir, launch.guest_uid, launch.guest_gid, 0o0750)
        .map_err(at("mount tmpfs over the workspace"))?;
    // The image always has the guest's home; a test harness may not. A missing
    // path has nothing to shadow, so it is simply not mounted over.
    let home = std::path::Path::new("/home/cruise");
    if home.is_dir() {
        mount_tmpfs(home, launch.guest_uid, launch.guest_gid, 0o0750)
            .map_err(at("mount tmpfs over home"))?;
    }
    install_loopback_resolver().map_err(at("install loopback resolver"))?;
    guest.spawn()?.wait()
}

#[cfg(not(target_os = "linux"))]
fn enter_and_run(_launch: &GuestLaunch) -> io::Result<ExitStatus> {
    Err(io::Error::other("the guest agent runs only on Linux"))
}

#[cfg(target_os = "linux")]
fn guest_command(launch: &GuestLaunch) -> io::Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["internal", "microvm-guest", "--jcode"])
        .arg(&launch.jcode)
        .arg("--workdir")
        .arg(&launch.workdir);
    let (uid, gid) = (launch.guest_uid, launch.guest_gid);
    // SAFETY: the closure runs in the forked child before exec. It makes system
    // calls with integer and static C-string arguments only, and allocates nothing.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, move || become_guest(uid, gid));
    }
    Ok(command)
}

/// Runs in the forked guest child: the first child after the unshare, so PID 1.
#[cfg(target_os = "linux")]
fn become_guest(uid: u32, gid: u32) -> io::Result<()> {
    mount_proc()?;
    drop_bounding_set()?;
    // SAFETY: setgroups, setgid and setuid take plain integers.
    check(unsafe { libc::setgroups(0, std::ptr::null()) })?;
    check(unsafe { libc::setgid(gid) })?;
    check(unsafe { libc::setuid(uid) })?;
    clear_capabilities()?;
    // SAFETY: prctl takes integers only.
    check(unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) })
}

#[cfg(target_os = "linux")]
fn check(result: libc::c_int) -> io::Result<()> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn unshare(flags: libc::c_int) -> io::Result<()> {
    // SAFETY: unshare takes integer flags only.
    check(unsafe { libc::unshare(flags) })
}

/// Mount events from the host must not enter this namespace, and nothing done
/// here may reach the host's mount table.
#[cfg(target_os = "linux")]
fn make_mounts_private() -> io::Result<()> {
    // SAFETY: every argument is a static string, null or an integer.
    check(unsafe {
        libc::mount(
            std::ptr::null(),
            c"/".as_ptr(),
            std::ptr::null(),
            libc::MS_REC | libc::MS_PRIVATE,
            std::ptr::null(),
        )
    })
}

/// A fresh tmpfs owned by the guest user. Mode 0750 keeps the host's root out
/// only in the original namespace, which never sees this mount at all.
#[cfg(target_os = "linux")]
fn mount_tmpfs(path: &std::path::Path, uid: u32, gid: u32, mode: u32) -> io::Result<()> {
    let target =
        std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).map_err(io::Error::other)?;
    let options = std::ffi::CString::new(format!("mode={mode:04o},uid={uid},gid={gid}"))
        .map_err(io::Error::other)?;
    // SAFETY: every string outlives the call, and the data pointer is the
    // tmpfs option string the syscall expects.
    check(unsafe {
        libc::mount(
            c"tmpfs".as_ptr(),
            target.as_ptr(),
            c"tmpfs".as_ptr(),
            0,
            options.as_ptr().cast(),
        )
    })
}

#[cfg(target_os = "linux")]
fn mount_proc() -> io::Result<()> {
    // SAFETY: every argument is a static string, null or an integer.
    check(unsafe {
        libc::mount(
            c"proc".as_ptr(),
            c"/proc".as_ptr(),
            c"proc".as_ptr(),
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            std::ptr::null(),
        )
    })
}

/// Removes every capability from the bounding set, so no later exec can regain one.
#[cfg(target_os = "linux")]
fn drop_bounding_set() -> io::Result<()> {
    for capability in 0..64 {
        // SAFETY: prctl takes integers only.
        if unsafe { libc::prctl(libc::PR_CAPBSET_DROP, capability, 0, 0, 0) } == -1 {
            let error = io::Error::last_os_error();
            // The first capability the kernel does not know ends the list.
            if error.raw_os_error() == Some(libc::EINVAL) {
                return Ok(());
            }
            return Err(error);
        }
    }
    Ok(())
}

/// Clears the effective, permitted and inheritable sets. A change of user already
/// clears them, but a target of uid 0 would keep them.
#[cfg(target_os = "linux")]
fn clear_capabilities() -> io::Result<()> {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: libc::c_int,
    }
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let header = Header {
        version: CAPABILITY_VERSION_3,
        pid: 0,
    };
    let data = [Data::default(); 2];
    // SAFETY: the header and two data records match the kernel's version 3 layout.
    let result = unsafe { libc::syscall(libc::SYS_capset, &raw const header, data.as_ptr()) };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The loopback interface starts down in a new network namespace. Bringing it
/// up also gives it `127.0.0.1` and `::1`, which the guest's proxy listens on.
#[cfg(target_os = "linux")]
fn bring_up_loopback() -> io::Result<()> {
    // SAFETY: a plain socket descriptor, owned by the OwnedFd below alone.
    let socket =
        check_fd(unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) })?;
    let fd = socket.as_raw_fd();
    // SAFETY: an all-zero ifreq is a valid request buffer.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    for (slot, byte) in request.ifr_name.iter_mut().zip(b"lo") {
        *slot = libc::c_char::from_ne_bytes([*byte]);
    }
    // SAFETY: the buffer is a struct ifreq for the lo interface.
    check(unsafe { libc::ioctl(fd, libc::SIOCGIFFLAGS, &raw mut request) })?;
    // SAFETY: the flags member is the one SIOCGIFFLAGS filled in above.
    unsafe { request.ifr_ifru.ifru_flags |= IFF_UP };
    // SAFETY: as above, the request carries the updated flags.
    check(unsafe { libc::ioctl(fd, libc::SIOCSIFFLAGS, &raw const request) })
}

#[cfg(target_os = "linux")]
fn check_fd(result: libc::c_int) -> io::Result<OwnedFd> {
    check(result)?;
    // SAFETY: a successful socket call returns a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(result) })
}

/// The name server is the loopback address, so the guest's resolver never
/// reaches the network. The file is bind-mounted over the system's copy in this
/// namespace only.
#[cfg(target_os = "linux")]
fn install_loopback_resolver() -> io::Result<()> {
    // The source is a plain file in the scratch tmpfs: a memfd was tried first
    // and the kernel refused the bind mount with EINVAL, and a read-only root
    // means the scratch tmpfs is the only writable filesystem in reach.
    let source =
        std::path::Path::new("/tmp").join(format!("cruise-resolver-{}", std::process::id()));
    std::fs::write(&source, LOOPBACK_RESOLVER)
        .map_err(|error| io::Error::other(format!("write {}: {error}", source.display())))?;
    // The bind mount needs a target file. Where the file exists, even on a
    // read-only root, the mount needs no write at all. Where it is missing and
    // cannot be created, the mount is simply skipped: the resolver then falls
    // back to the loopback default, which is the blackhole being installed.
    if std::fs::metadata(RESOLVER_FILE).is_err()
        && std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(RESOLVER_FILE)
            .is_err()
    {
        let _ = std::fs::remove_file(&source);
        return Ok(());
    }
    let mounted = std::ffi::CString::new(RESOLVER_FILE).map_err(io::Error::other)?;
    let from =
        std::ffi::CString::new(source.as_os_str().as_encoded_bytes()).map_err(io::Error::other)?;
    // SAFETY: both paths are valid C strings that outlive the call.
    let result = check(unsafe {
        libc::mount(
            from.as_ptr(),
            mounted.as_ptr(),
            std::ptr::null(),
            libc::MS_BIND,
            std::ptr::null(),
        )
    })
    .map_err(|error| io::Error::other(format!("bind the resolver: {error}")));
    let _ = std::fs::remove_file(&source);
    result
}
