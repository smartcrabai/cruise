//! Keeps the guest agent and everything it starts out of reach of ptrace-style
//! access. The model's commands run as the same user as the agent, so without
//! this a command could attach to PID 1 and take over the tunnel.
//!
//! Two layers, both inherited by every process the agent starts:
//! - the agent is non-dumpable. Reading its `/proc/<pid>/mem`, or attaching to
//!   it, then needs `CAP_SYS_PTRACE`, which the guest no longer has. The jcode
//!   worker is made non-dumpable the same way, by its executable being unreadable
//!   to the guest user (root-owned, mode 0711). Model commands are readable
//!   programs, so they are dumpable, but they cannot reach the agent or the worker.
//! - a seccomp filter denies `ptrace`, `process_vm_readv`, `process_vm_writev`
//!   and `pidfd_getfd`, whatever the dumpable state.

use std::io;

#[cfg(target_os = "linux")]
mod filter {
    use std::io;

    #[repr(C)]
    pub(super) struct SockFilter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }

    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    const LOAD_WORD: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
    const JUMP_EQUAL: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
    const RETURN: u16 = 0x06; // BPF_RET | BPF_K
    /// `struct seccomp_data` offsets of the syscall number and the audit architecture.
    const NUMBER_OFFSET: u32 = 0;
    const ARCH_OFFSET: u32 = 4;
    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xC000_003E;
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xC000_00B7;
    const RET_ALLOW: u32 = 0x7fff_0000;
    const RET_EPERM: u32 = 0x0005_0000 | 1;
    const RET_KILL_PROCESS: u32 = 0x8000_0000;
    const SECCOMP_SET_MODE_FILTER: libc::c_long = 1;

    /// Syscall numbers for the audit architecture above.
    #[cfg(target_arch = "x86_64")]
    pub(super) const DENIED: [u32; 4] = [101, 310, 311, 438];
    #[cfg(target_arch = "aarch64")]
    pub(super) const DENIED: [u32; 4] = [117, 270, 271, 438];

    fn instruction(code: u16, jt: u8, jf: u8, k: u32) -> SockFilter {
        SockFilter { code, jt, jf, k }
    }

    /// Kills on a foreign architecture, where the numbers above mean other calls.
    /// Denies the listed calls with EPERM and allows everything else.
    pub(super) fn program() -> io::Result<Vec<SockFilter>> {
        let mut program = vec![
            instruction(LOAD_WORD, 0, 0, ARCH_OFFSET),
            instruction(JUMP_EQUAL, 1, 0, AUDIT_ARCH),
            instruction(RETURN, 0, 0, RET_KILL_PROCESS),
            instruction(LOAD_WORD, 0, 0, NUMBER_OFFSET),
        ];
        for (index, number) in DENIED.iter().enumerate() {
            // A match skips the remaining comparisons and the ALLOW return, to EPERM.
            let jump = u8::try_from(DENIED.len() - index).map_err(io::Error::other)?;
            program.push(instruction(JUMP_EQUAL, jump, 0, *number));
        }
        // Anything not listed falls through to here and is allowed.
        program.push(instruction(RETURN, 0, 0, RET_ALLOW));
        program.push(instruction(RETURN, 0, 0, RET_EPERM));
        Ok(program)
    }

    pub(super) fn install() -> io::Result<()> {
        let program = program()?;
        let fprog = SockFprog {
            len: u16::try_from(program.len()).map_err(io::Error::other)?,
            filter: program.as_ptr(),
        };
        // SAFETY: the program and the fprog it points to live across the call.
        let result = unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                SECCOMP_SET_MODE_FILTER,
                0,
                &raw const fprog,
            )
        };
        if result == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_denied_numbers_are_the_kernel_numbers_for_this_architecture() {
            let names = [
                libc::SYS_ptrace,
                libc::SYS_process_vm_readv,
                libc::SYS_process_vm_writev,
                libc::SYS_pidfd_getfd,
            ];
            for (number, name) in DENIED.iter().zip(names) {
                assert_eq!(i64::from(*number), name);
            }
        }
    }
}

/// Makes this process non-dumpable and installs the filter. Called first by the
/// guest agent, so that the worker and every command it starts inherit both.
#[cfg(target_os = "linux")]
pub(crate) fn harden_agent() -> io::Result<()> {
    // SAFETY: prctl takes integers only.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: prctl takes integers only. The filter below needs it to be unprivileged.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } == -1 {
        return Err(io::Error::last_os_error());
    }
    filter::install()
}

/// The guest agent refuses to run off Linux, except under its test flag.
#[cfg(not(target_os = "linux"))]
pub(crate) fn harden_agent() -> io::Result<()> {
    Ok(())
}
