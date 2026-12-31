use super::*;
use std::io::Write as _;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Processes this test started, by pid, so it can stop exactly those.
#[derive(Default)]
struct Started {
    children: Vec<Child>,
    pids: Vec<u32>,
}

impl Drop for Started {
    fn drop(&mut self) {
        let alive = live();
        for pid in &self.pids {
            if alive.iter().any(|process| process.identity.pid == *pid)
                && let Ok(pid) = i32::try_from(*pid)
            {
                // SAFETY: a positive pid recorded by a process this test started.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn live() -> Vec<Process> {
    platform::list(&OsString::from("unused=")).unwrap_or_else(|error| panic!("{error}"))
}

fn is_alive(pid: u32) -> bool {
    live().iter().any(|process| process.identity.pid == pid)
}

fn read_pid(path: &Path) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && text.ends_with('\n')
            && let Ok(pid) = text.trim().parse()
        {
            return pid;
        }
        assert!(Instant::now() < deadline, "no pid in {}", path.display());
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A stand-in for a private runtime: it starts its commands only once told to.
fn runtime(started: &mut Started, dir: &Path, home: &Path, script: &str) -> u32 {
    let mut child = Command::new("sh")
        .args(["-c", &format!("read go; {script}\nwait; read stop")])
        .current_dir(dir)
        .env(JCODE_HOME_ENV, home)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap_or_else(|error| panic!("{error}"));
    let pid = child.id();
    child
        .stdin
        .as_mut()
        .unwrap_or_else(|| panic!("piped stdin"))
        .flush()
        .unwrap_or_else(|error| panic!("{error}"));
    started.children.push(child);
    pid
}

fn go(started: &mut Started, index: usize) {
    started.children[index]
        .stdin
        .as_mut()
        .unwrap_or_else(|| panic!("piped stdin"))
        .write_all(b"go\n")
        .unwrap_or_else(|error| panic!("{error}"));
}

fn record(started: &mut Started, dir: &Path, name: &str) -> u32 {
    let pid = read_pid(&dir.join(name));
    started.pids.push(pid);
    pid
}

#[test]
fn stops_this_conversations_commands_and_nothing_else() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let dir = temp.path();
    let home = dir.join("home");
    let longer = dir.join("home-2");
    let other = dir.join("other");
    let mut started = Started::default();

    let own = runtime(
        &mut started,
        dir,
        &home,
        // A plain child, one that dropped the environment, and one that left
        // the process tree and kept it.
        "sleep 300 & echo $! > child\n\
         env -u JCODE_HOME sleep 300 & echo $! > stripped\n\
         sh -c 'setsid sleep 300 & echo $! > detached'",
    );
    let neighbor = runtime(
        &mut started,
        dir,
        &other,
        "sleep 300 & echo $! > neighbor-child",
    );
    let prefixed = runtime(
        &mut started,
        dir,
        &longer,
        "sleep 300 & echo $! > prefixed-child",
    );
    let unrelated = Command::new("sleep")
        .arg("300")
        .env_remove(JCODE_HOME_ENV)
        .spawn()
        .unwrap_or_else(|error| panic!("{error}"));
    let unrelated_pid = unrelated.id();
    started.children.push(unrelated);

    // `exec` has finished once the environment is visible.
    let deadline = Instant::now() + Duration::from_secs(10);
    let baseline = loop {
        let baseline = runtime_processes(&home);
        if baseline.iter().any(|identity| identity.pid == own) {
            break baseline;
        }
        assert!(Instant::now() < deadline, "runtime never appeared");
        std::thread::sleep(Duration::from_millis(10));
    };
    for index in 0..3 {
        go(&mut started, index);
    }
    let child = record(&mut started, dir, "child");
    let stripped = record(&mut started, dir, "stripped");
    let detached = record(&mut started, dir, "detached");
    let neighbor_child = record(&mut started, dir, "neighbor-child");
    let prefixed_child = record(&mut started, dir, "prefixed-child");

    // Listed now, so the child without the environment is still found after its
    // parent is gone.
    let listed = commands(&home, &baseline);
    for pid in [child, stripped, detached] {
        assert!(
            listed.iter().any(|identity| identity.pid == pid),
            "command {pid} was not listed"
        );
    }

    stop_commands(&home, &baseline, &[]).unwrap_or_else(|error| panic!("{error}"));

    for pid in [child, stripped, detached] {
        assert!(!is_alive(pid), "command {pid} survived");
    }
    for pid in [
        own,
        neighbor,
        neighbor_child,
        prefixed,
        prefixed_child,
        unrelated_pid,
    ] {
        assert!(is_alive(pid), "process {pid} was stopped");
    }

    // With no runtime to spare, whatever still carries the home is stopped.
    stop_commands(&home, &[], &[]).unwrap_or_else(|error| panic!("{error}"));
    assert!(!is_alive(own));
    assert!(is_alive(neighbor) && is_alive(prefixed) && is_alive(unrelated_pid));
}

#[test]
fn cruise_its_ancestors_and_init_are_never_targets() {
    let marked = |pid, parent| Process {
        identity: Identity { pid, start: 1 },
        parent,
        marked: true,
    };
    let own = std::process::id();
    let processes = [marked(1, 0), marked(own - 1, 1), marked(own, own - 1)];

    assert_eq!(targets(&processes, &[], &[], &HashSet::new()), Vec::new());
}

#[test]
fn a_reused_pid_is_a_different_process() {
    let processes = [Process {
        identity: Identity {
            pid: u32::MAX - 1,
            start: 2,
        },
        parent: 1,
        marked: false,
    }];
    let earlier = Identity {
        pid: u32::MAX - 1,
        start: 1,
    };

    // The runtime is spared and followed by identity, not by pid alone.
    assert_eq!(
        targets(&processes, &[earlier], &[], &HashSet::new()),
        Vec::new()
    );
}

#[test]
fn a_listed_command_is_stopped_after_its_parent_is_gone() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let dir = temp.path();
    let home = dir.join("home");
    let mut started = Started::default();
    runtime(
        &mut started,
        dir,
        &home,
        "env -u JCODE_HOME sleep 300 & echo $! > stripped",
    );
    go(&mut started, 0);
    let stripped = record(&mut started, dir, "stripped");
    let parent = started.children[0].id();
    let daemon = Identity {
        pid: parent,
        start: live()
            .iter()
            .find(|process| process.identity.pid == parent)
            .unwrap_or_else(|| panic!("runtime is running"))
            .identity
            .start,
    };
    let listed = commands(&home, &[daemon]);
    started.children[0]
        .kill()
        .and_then(|()| started.children[0].wait())
        .unwrap_or_else(|error| panic!("{error}"));

    stop_commands(&home, &[], &listed).unwrap_or_else(|error| panic!("{error}"));

    assert!(!is_alive(stripped));
}

#[test]
fn a_runtime_that_has_exited_is_not_running() {
    let dir = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let mut started = Started::default();
    let pid = runtime(&mut started, dir.path(), dir.path(), "read line");
    let processes = runtime_processes(dir.path());
    assert!(processes.iter().any(|process| process.pid == pid));
    assert!(all_running(dir.path(), &processes));

    started.children[0]
        .kill()
        .unwrap_or_else(|error| panic!("{error}"));

    // Not reaped yet, so it is still listed as a zombie.
    let deadline = Instant::now() + Duration::from_secs(5);
    while all_running(dir.path(), &processes) {
        assert!(Instant::now() < deadline, "still running");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!all_running(dir.path(), &[]));
}

#[test]
fn a_failed_stop_leaves_nothing_frozen() {
    const RUNTIME: [Identity; 2] = [
        Identity {
            pid: 900_001,
            start: 1,
        },
        Identity {
            pid: 900_002,
            start: 1,
        },
    ];
    const FIRST: Identity = Identity {
        pid: 900_003,
        start: 1,
    };
    const SECOND: Identity = Identity {
        pid: 900_004,
        start: 1,
    };
    let marked = |identity| Process {
        identity,
        parent: 1,
        marked: true,
    };
    // What fails: the second listing, a command's SIGSTOP or a runtime's SIGSTOP.
    for failing in ["list", "freeze", "runtime"] {
        let lists = std::cell::Cell::new(0);
        let sent = std::cell::RefCell::new(Vec::new());

        let result = unix::stop(
            &RUNTIME,
            &[],
            &HashSet::new(),
            || {
                lists.set(lists.get() + 1);
                if failing == "list" && lists.get() > 1 {
                    return Err(std::io::Error::other("list failed"));
                }
                Ok(vec![marked(FIRST), marked(SECOND)])
            },
            |identity, signal| {
                sent.borrow_mut().push((identity, signal));
                let refused = match failing {
                    "freeze" => identity == SECOND,
                    "runtime" => identity == RUNTIME[1],
                    _ => false,
                };
                if refused && signal == libc::SIGSTOP {
                    return Err(std::io::Error::other("signal failed"));
                }
                Ok(())
            },
        );

        assert!(result.is_err(), "{failing}");
        let sent = sent.into_inner();
        for (identity, signal) in &sent {
            if *signal != libc::SIGSTOP {
                continue;
            }
            let release = if RUNTIME.contains(identity) {
                libc::SIGCONT
            } else {
                libc::SIGKILL
            };
            assert!(sent.contains(&(*identity, release)), "{failing}: {sent:?}");
        }
    }
}

#[test]
fn a_command_inside_execve_is_still_listed() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let dir = temp.path();
    let home = dir.join("home");
    std::fs::write(dir.join("loop.sh"), "echo $$ > pid\nexec sh ./loop.sh\n")
        .unwrap_or_else(|error| panic!("{error}"));
    let mut started = Started::default();
    // Detached, so only its environment ties it to the home.
    let status = Command::new("sh")
        .args(["-c", "setsid sh ./loop.sh >/dev/null 2>&1 &"])
        .current_dir(dir)
        .env(JCODE_HOME_ENV, &home)
        .status()
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(status.success());
    let pid = record(&mut started, dir, "pid");

    for listing in 0..1000 {
        assert!(
            commands(&home, &[])
                .iter()
                .any(|identity| identity.pid == pid),
            "missed on listing {listing}"
        );
    }
}
