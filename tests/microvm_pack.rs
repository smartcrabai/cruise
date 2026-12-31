//! Contract tests for moving a repository into and out of a VM as a pack.
#![cfg(all(feature = "microvm-experimental", unix))]
#![expect(clippy::unwrap_used, reason = "isolated contract fixtures")]

use cruise::microvm::pack::{
    BaseSnapshot, ImportOutcome, Payload, build_base_pack, export_workspace, import_export,
    pin_base, sha256_hex, unpack_base, verify_unpacked_tree,
};
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

const REF: &str = "refs/cruise/test";

fn git_raw(dir: &Path, args: &[&str], input: Option<&[u8]>) -> Output {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    if let Some(input) = input {
        child.stdin.take().unwrap().write_all(input).unwrap();
    } else {
        drop(child.stdin.take());
    }
    child.wait_with_output().unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = git_raw(dir, args, None);
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// Repository whose HEAD has a parent commit, so tests can prove history stays out of packs.
fn source_repo(root: &Path) -> PathBuf {
    let repo = root.join("source");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "--template="]);
    write(&repo.join("old.txt"), "history only\n");
    git(&repo, &["add", "-A"]);
    git(
        &repo,
        &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "old"],
    );
    fs::remove_file(repo.join("old.txt")).unwrap();
    write(&repo.join("a.txt"), "alpha\n");
    write(&repo.join("dir/b.txt"), "beta\n");
    std::os::unix::fs::symlink("../a.txt", repo.join("dir/link")).unwrap();
    git(&repo, &["add", "-A"]);
    git(
        &repo,
        &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "base"],
    );
    repo
}

fn guest_dir(root: &Path) -> PathBuf {
    root.join("guest")
}

fn payload_of(export: &cruise::microvm::pack::Export) -> Payload<'_> {
    Payload {
        tree: &export.tree,
        pack: &export.pack,
        sha256: &export.sha256,
    }
}

fn ref_exists(repo: &Path) -> bool {
    git_raw(repo, &["rev-parse", "--verify", "--quiet", REF], None)
        .status
        .success()
}

#[test]
fn round_trip_keeps_the_tree_and_leaves_the_checkout_alone() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let pack = build_base_pack(&repo, &base).unwrap();

    let guest = guest_dir(root.path());
    let reported = unpack_base(&guest, &base, &pack).unwrap();
    verify_unpacked_tree(&reported, &base).unwrap();
    assert_eq!(git(&guest, &["status", "--porcelain"]), "");

    write(&guest.join("a.txt"), "changed\n");
    write(&guest.join("new/c.txt"), "gamma\n");
    fs::remove_file(guest.join("dir/b.txt")).unwrap();
    let export = export_workspace(&guest, &base).unwrap();
    assert_ne!(export.tree, base.tree);

    let outcome = import_export(&repo, &base, payload_of(&export), REF, false).unwrap();
    let ImportOutcome::Imported { commit, .. } = outcome else {
        panic!("expected import, got {outcome:?}");
    };
    assert_eq!(
        git(&repo, &["rev-parse", &format!("{REF}^{{tree}}")]),
        export.tree
    );
    assert_eq!(
        git(&repo, &["rev-parse", &format!("{commit}^")]),
        base.commit
    );
    assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "alpha\n");
    assert!(!repo.join("new/c.txt").exists());
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
}

#[test]
fn tree_equality_check_rejects_a_different_guest_tree() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let other = BaseSnapshot {
        commit: base.commit.clone(),
        tree: "0".repeat(base.tree.len()),
    };
    assert!(verify_unpacked_tree(&other.tree, &base).is_err());
}

#[test]
fn tampered_pack_is_rejected_by_digest_and_by_index_pack() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let guest = guest_dir(root.path());
    unpack_base(&guest, &base, &build_base_pack(&repo, &base).unwrap()).unwrap();
    write(&guest.join("a.txt"), "tampered target\n");
    let export = export_workspace(&guest, &base).unwrap();

    let mut flipped = export.pack.clone();
    let last = flipped.len() - 25;
    flipped[last] ^= 0x01;
    let digest_error = import_export(
        &repo,
        &base,
        Payload {
            tree: &export.tree,
            pack: &flipped,
            sha256: &export.sha256,
        },
        REF,
        false,
    );
    assert!(digest_error.is_err());

    // A pack whose digest was recomputed still has to pass index-pack.
    let corrupt_digest = sha256_hex(&flipped);
    let index_error = import_export(
        &repo,
        &base,
        Payload {
            tree: &export.tree,
            pack: &flipped,
            sha256: &corrupt_digest,
        },
        REF,
        false,
    );
    assert!(index_error.is_err());
    assert!(!ref_exists(&repo));
}

#[test]
fn digest_mismatch_with_matching_bytes_is_rejected() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let guest = guest_dir(root.path());
    unpack_base(&guest, &base, &build_base_pack(&repo, &base).unwrap()).unwrap();
    write(&guest.join("a.txt"), "changed\n");
    let export = export_workspace(&guest, &base).unwrap();
    let wrong = "0".repeat(64);
    let result = import_export(
        &repo,
        &base,
        Payload {
            tree: &export.tree,
            pack: &export.pack,
            sha256: &wrong,
        },
        REF,
        false,
    );
    assert!(result.is_err());
}

fn hex_to_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).unwrap())
        .collect()
}

/// Write one blob and return its object id bytes.
fn blob(scratch: &Path, content: &[u8]) -> Vec<u8> {
    let output = git_raw(scratch, &["hash-object", "-w", "--stdin"], Some(content));
    assert!(output.status.success());
    hex_to_bytes(String::from_utf8(output.stdout).unwrap().trim())
}

/// Write a tree that holds `path` (possibly nested) as a single entry, bypassing Git's own
/// path checks. Returns the raw object id.
fn tree_holding(scratch: &Path, components: &[&str], mode: &str, oid: &[u8]) -> Vec<u8> {
    let (mode, name, child) = if components.len() == 1 {
        (mode, components[0], oid.to_vec())
    } else {
        let inner = tree_holding(scratch, &components[1..], mode, oid);
        ("40000", components[0], inner)
    };
    let mut raw = format!("{mode} {name}\0").into_bytes();
    raw.extend_from_slice(&child);
    let output = git_raw(
        scratch,
        &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
        Some(&raw),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    hex_to_bytes(String::from_utf8(output.stdout).unwrap().trim())
}

fn pack_of_tree(scratch: &Path, tree: &[u8]) -> Vec<u8> {
    let tree_hex = to_hex(tree);
    let output = git_raw(
        scratch,
        &["pack-objects", "--revs", "--stdout", "--quiet"],
        Some(format!("{tree_hex}\n").as_bytes()),
    );
    assert!(output.status.success());
    output.stdout
}

/// Build a guest export whose tree holds one malicious entry, then try to import it.
fn import_malicious(
    root: &Path,
    path: &str,
    mode: &str,
    content: Option<&[u8]>,
) -> (PathBuf, Result<ImportOutcome, cruise::error::CruiseError>) {
    let repo = source_repo(root);
    let base = pin_base(&repo).unwrap();
    let scratch = root.join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    git(&scratch, &["init", "-q", "--template="]);
    let oid = match content {
        Some(content) => blob(&scratch, content),
        None => vec![0x11; 20],
    };
    let components: Vec<&str> = path.split('/').collect();
    let tree = tree_holding(&scratch, &components, mode, &oid);
    let pack = pack_of_tree(&scratch, &tree);
    let tree_hex = to_hex(&tree);
    let sha = sha256_hex(&pack);
    let result = import_export(
        &repo,
        &base,
        Payload {
            tree: &tree_hex,
            pack: &pack,
            sha256: &sha,
        },
        REF,
        false,
    );
    (repo, result)
}

#[test]
fn malicious_trees_are_rejected() {
    let cases: &[(&str, &str, Option<&[u8]>)] = &[
        ("sub", "160000", None),
        (".git/config", "100644", Some(b"x")),
        ("hooks/.GIT/post-checkout", "100644", Some(b"x")),
        ("x/.Git./config", "100644", Some(b"x")),
        ("GIT~1/config", "100644", Some(b"x")),
        (".git\u{200c}/config", "100644", Some(b"x")),
        ("ln", "120000", Some(b"/etc/passwd")),
        ("dir/ln", "120000", Some(b"../../outside")),
        ("ln", "120000", Some(b"..")),
        ("ln", "120000", Some(b".git/config")),
        ("ln", "120000", Some(b"dir/../../escape")),
        (".gitmodules", "120000", Some(b"a.txt")),
    ];
    for (path, mode, content) in cases {
        let root = TempDir::new().unwrap();
        let (repo, result) = import_malicious(root.path(), path, mode, *content);
        assert!(result.is_err(), "{path} ({mode}) was accepted: {result:?}");
        assert!(!ref_exists(&repo), "{path} created a ref");
    }
}

#[test]
fn in_tree_symlink_to_a_sibling_is_accepted() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let guest = guest_dir(root.path());
    unpack_base(&guest, &base, &build_base_pack(&repo, &base).unwrap()).unwrap();
    let export = export_workspace(&guest, &base).unwrap();
    let outcome = import_export(&repo, &base, payload_of(&export), REF, false).unwrap();
    assert!(matches!(outcome, ImportOutcome::Imported { .. }));
}

#[test]
fn hooks_and_filters_in_the_repository_do_not_fire() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let marker = root.path().join("fired");
    let script = format!("#!/bin/sh\necho fired >> '{}'\n", marker.display());
    for hook in [
        "pre-commit",
        "post-checkout",
        "reference-transaction",
        "post-update",
        "post-index-change",
    ] {
        let path = repo.join(".git/hooks").join(hook);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, &script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let base = pin_base(&repo).unwrap();
    let pack = build_base_pack(&repo, &base).unwrap();
    let guest = guest_dir(root.path());
    unpack_base(&guest, &base, &pack).unwrap();
    write(&guest.join("new.txt"), "new\n");
    let export = export_workspace(&guest, &base).unwrap();
    import_export(&repo, &base, payload_of(&export), REF, false).unwrap();
    assert!(!marker.exists(), "a repository hook ran");
}

#[test]
fn repository_filters_do_not_run_and_block_the_export() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let marker = root.path().join("filter-fired");
    let clean = format!("sh -c 'echo fired >> {}; cat'", marker.display());
    git(&repo, &["config", "filter.marker.clean", &clean]);
    git(&repo, &["config", "filter.marker.smudge", &clean]);
    write(&repo.join(".gitattributes"), "* filter=marker\n");
    let base = pin_base(&repo).unwrap();
    build_base_pack(&repo, &base).unwrap();
    assert!(export_workspace(&repo, &base).is_err());
    assert!(!marker.exists(), "a repository filter ran");
}

#[test]
fn outgoing_pack_holds_only_the_base_commit_trees_and_blobs() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let pack = build_base_pack(&repo, &base).unwrap();

    let target_repo = root.path().join("receiver");
    fs::create_dir_all(&target_repo).unwrap();
    git(&target_repo, &["init", "-q", "--template="]);
    let output = git_raw(&target_repo, &["index-pack", "--stdin"], Some(&pack));
    assert!(output.status.success());
    let listing = git(
        &target_repo,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    );
    let mut received: Vec<&str> = listing.lines().collect();
    received.sort_unstable();

    let mut expected: Vec<String> =
        git(&repo, &["rev-list", "--objects", "--no-walk", &base.commit])
            .lines()
            .filter_map(|line| line.split(' ').next().map(str::to_string))
            .collect();
    expected.sort_unstable();
    assert_eq!(received, expected);

    let old_blob = git(&repo, &["rev-parse", "HEAD~1:old.txt"]);
    let parent = git(&repo, &["rev-parse", "HEAD~1"]);
    assert!(!received.contains(&old_blob.as_str()));
    assert!(!received.contains(&parent.as_str()));
    assert_eq!(received.len(), expected.len());
}

#[test]
fn github_changes_stop_without_a_ref_until_overridden() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let guest = guest_dir(root.path());
    unpack_base(&guest, &base, &build_base_pack(&repo, &base).unwrap()).unwrap();
    write(&guest.join(".github/workflows/ci.yml"), "on: push\n");
    let export = export_workspace(&guest, &base).unwrap();

    let stopped = import_export(&repo, &base, payload_of(&export), REF, false).unwrap();
    assert_eq!(
        stopped,
        ImportOutcome::WorkflowChangesStopped {
            paths: vec![".github/workflows/ci.yml".to_string()],
        }
    );
    assert!(!ref_exists(&repo));

    let overridden = import_export(&repo, &base, payload_of(&export), REF, true).unwrap();
    assert!(matches!(overridden, ImportOutcome::Imported { .. }));
    assert!(ref_exists(&repo));
}

#[test]
fn export_with_a_missing_blob_is_rejected() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let scratch = root.path().join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    git(&scratch, &["init", "-q", "--template="]);
    let oid = vec![0x22; 20];
    let tree = tree_holding(&scratch, &["missing.txt"], "100644", &oid);
    let tree_hex = to_hex(&tree);
    let output = git_raw(
        &scratch,
        &["pack-objects", "--stdout", "--quiet"],
        Some(format!("{tree_hex}\n").as_bytes()),
    );
    assert!(output.status.success());
    let pack = output.stdout;
    let sha = sha256_hex(&pack);
    let result = import_export(
        &repo,
        &base,
        Payload {
            tree: &tree_hex,
            pack: &pack,
            sha256: &sha,
        },
        REF,
        false,
    );
    assert!(result.is_err());
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        write!(text, "{byte:02x}").unwrap();
        text
    })
}
