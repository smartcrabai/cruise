use super::*;
use crate::test_support::{EnvGuard, ProcessLock, lock_process};

struct Fixture {
    // Dropped in declaration order: the environment is restored under the lock.
    _state: EnvGuard,
    _lock: ProcessLock,
    temp: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let lock = lock_process();
        let temp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let state = EnvGuard::set("XDG_STATE_HOME", temp.path().join("state"));
        Self {
            _state: state,
            _lock: lock,
            temp,
        }
    }

    fn dir(&self, name: &str) -> PathBuf {
        let path = self.temp.path().join(name);
        fs::create_dir_all(&path).unwrap_or_else(|e| panic!("{e}"));
        path.canonicalize().unwrap_or_else(|e| panic!("{e}"))
    }

    fn record(&self) -> PathBuf {
        self.temp.path().join("state/cruise").join(RECORD_FILE)
    }
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap_or_else(|e| panic!("{e}"));
    }
    fs::write(path, text).unwrap_or_else(|e| panic!("{e}"));
}

fn blocked(dir: &Path) -> Option<Untrusted> {
    inspect(Some(dir)).unwrap_or_else(|e| panic!("{e}"))
}

fn trust(dir: &Path) {
    add(dir).unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn every_listed_file_needs_trust() {
    let fixture = Fixture::new();
    for (index, name) in AI_SETTINGS_FILES.iter().enumerate() {
        let dir = fixture.dir(&format!("p{index}"));
        assert_eq!(blocked(&dir), None);
        write(&dir.join(name), "not even parsed");
        let untrusted = blocked(&dir).unwrap_or_else(|| panic!("{name} was not found"));
        assert_eq!(untrusted.files, [(*name).to_string()]);
        assert_eq!(untrusted.path, dir);
    }
}

#[test]
fn files_from_the_git_root_down_count_and_only_cwd_outside_a_repository() {
    let fixture = Fixture::new();
    let outer = fixture.dir("outer");
    write(&outer.join(".mcp.json"), "{}");
    let plain = fixture.dir("outer/plain");
    assert_eq!(blocked(&plain), None);

    let repo = fixture.dir("outer/repo");
    let nested = fixture.dir("outer/repo/a/b");
    fs::create_dir(repo.join(".git")).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(blocked(&nested), None);
    write(&repo.join("a/.claude/settings.json"), "{}");
    let untrusted = blocked(&nested).unwrap_or_else(|| panic!("parent file was not found"));
    assert_eq!(untrusted.files, ["a/.claude/settings.json"]);
    assert_eq!(untrusted.path, repo);
}

#[test]
fn trust_covers_descendants_and_is_not_asked_again() {
    let fixture = Fixture::new();
    let parent = fixture.dir("parent");
    let child = fixture.dir("parent/child");
    write(&child.join(".mcp.json"), "{}");
    trust(&parent);
    assert_eq!(blocked(&child), None);
    write(&child.join(".mcp.json"), "{\"mcpServers\":{}}");
    write(&child.join(".jcode/config.toml"), "");
    assert_eq!(blocked(&child), None);

    let (_, removed) = remove(&parent).unwrap_or_else(|e| panic!("{e}"));
    assert!(removed);
    assert!(blocked(&child).is_some());
}

#[test]
fn a_moved_or_recreated_directory_is_blocked() {
    let fixture = Fixture::new();
    let first = fixture.dir("first");
    write(&first.join(".mcp.json"), "{}");
    trust(&first);

    let moved = fixture.temp.path().join("moved");
    fs::rename(&first, &moved).unwrap_or_else(|e| panic!("{e}"));
    assert!(blocked(&moved).is_some(), "a new path is not trusted");

    // Another directory at the trusted path is a different directory.
    let replacement = fixture.dir("first");
    write(&replacement.join(".mcp.json"), "{}");
    assert!(blocked(&replacement).is_some());
}

#[cfg(unix)]
#[test]
fn a_symlink_out_of_a_trusted_tree_is_blocked() {
    let fixture = Fixture::new();
    let trusted = fixture.dir("trusted");
    let outside = fixture.dir("outside");
    write(&outside.join(".mcp.json"), "{}");
    trust(&trusted);
    std::os::unix::fs::symlink(&outside, trusted.join("link")).unwrap_or_else(|e| panic!("{e}"));
    assert!(blocked(&trusted.join("link")).is_some());
}

#[test]
fn only_a_back_linked_worktree_inherits_trust() {
    let fixture = Fixture::new();
    let main = fixture.dir("main");
    let worktree = fixture.dir("worktree");
    let admin = fixture.dir("main/.git/worktrees/w");
    write(
        &worktree.join(".git"),
        &format!("gitdir: {}\n", admin.display()),
    );
    write(&worktree.join(".mcp.json"), "{}");
    write(&admin.join("commondir"), "../..\n");
    trust(&main);

    let untrusted = blocked(&worktree).unwrap_or_else(|| panic!("no back link must block"));
    assert_eq!(untrusted.path, worktree);

    write(
        &admin.join("gitdir"),
        &format!("{}\n", worktree.join(".git").display()),
    );
    assert_eq!(blocked(&worktree), None);

    // A copy pointing at the same admin directory is not the linked worktree.
    let forged = fixture.dir("forged");
    write(
        &forged.join(".git"),
        &format!("gitdir: {}\n", admin.display()),
    );
    write(&forged.join(".mcp.json"), "{}");
    assert!(blocked(&forged).is_some());
}

#[test]
fn a_damaged_record_blocks_everything_and_is_not_overwritten() {
    let fixture = Fixture::new();
    let project = fixture.dir("project");
    write(&project.join(".mcp.json"), "{}");
    trust(&project);
    write(&fixture.record(), "not json");

    let untrusted = blocked(&project).unwrap_or_else(|| panic!("damaged record must block"));
    assert!(untrusted.record_error.is_some());
    assert!(add(&project).is_err());
    assert_eq!(
        fs::read_to_string(fixture.record()).unwrap_or_else(|e| panic!("{e}")),
        "not json"
    );
}

#[cfg(unix)]
#[test]
fn a_readable_by_others_or_symlinked_record_blocks_everything() {
    use std::os::unix::fs::PermissionsExt as _;
    let fixture = Fixture::new();
    let project = fixture.dir("project");
    write(&project.join(".mcp.json"), "{}");
    trust(&project);
    let record = fixture.record();
    let mode = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .unwrap_or_else(|e| panic!("{e}"));
    };
    assert_eq!(
        record
            .metadata()
            .unwrap_or_else(|e| panic!("{e}"))
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    mode(&record, 0o644);
    assert!(blocked(&project).is_some_and(|u| u.record_error.is_some()));
    assert!(add(&project).is_err());
    mode(&record, 0o600);
    assert_eq!(blocked(&project), None);

    let elsewhere = fixture.temp.path().join("elsewhere.json");
    fs::rename(&record, &elsewhere).unwrap_or_else(|e| panic!("{e}"));
    std::os::unix::fs::symlink(&elsewhere, &record).unwrap_or_else(|e| panic!("{e}"));
    assert!(blocked(&project).is_some_and(|u| u.record_error.is_some()));
    assert!(add(&project).is_err());
}

#[test]
fn the_record_may_not_live_inside_the_directory_it_trusts() {
    let fixture = Fixture::new();
    let project = fixture.dir("state");
    write(&project.join(".mcp.json"), "{}");
    assert!(add(&project).is_err());
    assert!(blocked(&project).is_some_and(|u| u.record_error.is_some()));
}

#[test]
fn trust_workspace_skips_the_record() {
    let fixture = Fixture::new();
    let project = fixture.dir("project");
    write(&project.join(".mcp.json"), "{}");
    assert!(check_with(Some(&project), false).is_err());
    assert!(check_with(Some(&project), true).is_ok());
    assert!(!fixture.record().exists());
}

#[test]
fn a_blocked_reason_is_recognized_whatever_language_wrote_it() {
    let untrusted = Untrusted {
        path: PathBuf::from("/work/my repo"),
        files: vec![".mcp.json".to_owned()],
        record_error: None,
        session_id: None,
    };
    for locale in crate::i18n::Locale::ALL {
        let message = untrusted.message(locale);
        assert!(reports_untrusted(&message), "{locale:?}: {message}");
    }
    assert!(!reports_untrusted(
        "Managed child failure: the docs mention `cruise trust <path>`"
    ));
}
