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
) -> (
    PathBuf,
    String,
    Result<ImportOutcome, cruise::error::CruiseError>,
) {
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
    (repo, tree_hex, result)
}

/// Messages that a rejection may carry. Git's own fsck rejects some `.git` spellings before the
/// path rules run, so those cases accept either message.
const FSCK_OR_PATH: &[&str] = &["not self-contained", ".git paths are not allowed"];

#[test]
fn malicious_trees_are_rejected_with_the_specific_rule() {
    type Case = (
        &'static str,
        &'static str,
        Option<&'static [u8]>,
        &'static [&'static str],
    );
    let cases: &[Case] = &[
        ("sub", "160000", None, &["gitlinks differ from the base"]),
        (".git/config", "100644", Some(b"x"), FSCK_OR_PATH),
        (
            "hooks/.GIT/post-checkout",
            "100644",
            Some(b"x"),
            FSCK_OR_PATH,
        ),
        ("x/.Git./config", "100644", Some(b"x"), FSCK_OR_PATH),
        ("GIT~1/config", "100644", Some(b"x"), FSCK_OR_PATH),
        (".git\u{200c}/config", "100644", Some(b"x"), FSCK_OR_PATH),
        (
            "ln",
            "120000",
            Some(b"/etc/passwd"),
            &["symbolic links differ from the base"],
        ),
        (
            "dir/ln",
            "120000",
            Some(b"../../outside"),
            &["symbolic links differ from the base"],
        ),
        (
            "ln",
            "120000",
            Some(b".."),
            &["symbolic links differ from the base"],
        ),
        (
            "ln",
            "120000",
            Some(b".git/config"),
            &["symbolic links differ from the base"],
        ),
        (
            "ln",
            "120000",
            Some(b"dir/../../escape"),
            &["symbolic links differ from the base"],
        ),
        (
            ".gitmodules",
            "120000",
            Some(b"a.txt"),
            &["symbolic links differ from the base", "not self-contained"],
        ),
    ];
    for (path, mode, content, expected) in cases {
        let root = TempDir::new().unwrap();
        let (repo, _, result) = import_malicious(root.path(), path, mode, *content);
        let error = match result {
            Ok(outcome) => panic!("{path} ({mode}) was accepted: {outcome:?}"),
            Err(error) => error.to_string(),
        };
        assert!(
            expected.iter().any(|message| error.contains(message)),
            "{path} ({mode}) rejected with the wrong rule: {error}"
        );
        assert!(!ref_exists(&repo), "{path} created a ref");
    }
}

#[test]
fn unchanged_base_symlink_is_accepted() {
    let root = TempDir::new().unwrap();
    let repo = repository_with_base_links(root.path(), &[("dir/link", "../a.txt")]);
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

/// Write one tree holding `entries` (mode, name, raw object id), sorted the way Git sorts trees.
fn tree_of(scratch: &Path, entries: &[(&str, &str, Vec<u8>)]) -> Vec<u8> {
    let mut sorted: Vec<&(&str, &str, Vec<u8>)> = entries.iter().collect();
    sorted.sort_by_key(|(mode, name, _)| {
        let mut key = name.as_bytes().to_vec();
        if *mode == "40000" {
            key.push(b'/');
        }
        key
    });
    let mut raw = Vec::new();
    for (mode, name, oid) in sorted {
        raw.extend(format!("{mode} {name}\0").into_bytes());
        raw.extend(oid);
    }
    let output = git_raw(
        scratch,
        &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
        Some(&raw),
    );
    assert!(output.status.success());
    hex_to_bytes(String::from_utf8(output.stdout).unwrap().trim())
}

/// Pack holding exactly `objects`, with no closure. A tree that names an absent blob stays broken.
fn pack_of_objects(scratch: &Path, objects: &[String]) -> Vec<u8> {
    let mut input = String::new();
    for oid in objects {
        input.push_str(oid);
        input.push('\n');
    }
    let output = git_raw(
        scratch,
        &["pack-objects", "--stdout", "--quiet"],
        Some(input.as_bytes()),
    );
    assert!(output.status.success());
    output.stdout
}

fn scratch_repo(root: &Path) -> PathBuf {
    let scratch = root.join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    git(&scratch, &["init", "-q", "--template="]);
    scratch
}

fn object_exists(repo: &Path, oid: &str) -> bool {
    git_raw(repo, &["cat-file", "-e", oid], None)
        .status
        .success()
}

fn import_tree(
    repo: &Path,
    base: &cruise::microvm::pack::BaseSnapshot,
    tree_hex: &str,
    pack: &[u8],
) -> Result<ImportOutcome, cruise::error::CruiseError> {
    let sha = sha256_hex(pack);
    import_export(
        repo,
        base,
        Payload {
            tree: tree_hex,
            pack,
            sha256: &sha,
        },
        REF,
        false,
    )
}

fn error_text(result: Result<ImportOutcome, cruise::error::CruiseError>) -> String {
    match result {
        Ok(outcome) => panic!("import was accepted: {outcome:?}"),
        Err(error) => error.to_string(),
    }
}

/// Pack entry header for an object of `kind` declaring `size` bytes.
fn object_header(kind: u8, size: u64) -> Vec<u8> {
    let mut out = Vec::new();
    let mut byte = (kind << 4) | (size & 0x0f) as u8;
    let mut rest = size >> 4;
    while rest != 0 {
        out.push(byte | 0x80);
        byte = (rest & 0x7f) as u8;
        rest >>= 7;
    }
    out.push(byte);
    out
}

fn zlib(content: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut encoder, content).unwrap();
    encoder.finish().unwrap()
}

/// Pack entry whose header declares `size` bytes while the stream holds `content`.
fn object_with_size(kind: u8, size: u64, content: &[u8]) -> Vec<u8> {
    let mut out = object_header(kind, size);
    out.extend(zlib(content));
    out
}

fn pack_of(objects: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"PACK".to_vec();
    out.extend(2u32.to_be_bytes());
    out.extend(u32::try_from(objects.len()).unwrap().to_be_bytes());
    for object in objects {
        out.extend(object);
    }
    out.extend([0u8; 20]);
    out
}

/// A `REF_DELTA` object whose delta declares `result` bytes and carries no instructions.
fn ref_delta_declaring(result: u64) -> Vec<u8> {
    let mut delta = vec![0u8];
    let mut value = result;
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        delta.push(byte);
        if value == 0 {
            break;
        }
    }
    let mut out = object_header(7, delta.len() as u64);
    out.extend([0u8; 20]);
    out.extend(zlib(&delta));
    out
}

#[test]
fn empty_subtree_flood_hits_the_entry_limit() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let scratch = scratch_repo(root.path());
    let empty = tree_of(&scratch, &[]);
    let names: Vec<String> = (0..200_001).map(|index| format!("d{index}")).collect();
    let entries: Vec<(&str, &str, Vec<u8>)> = names
        .iter()
        .map(|name| ("40000", name.as_str(), empty.clone()))
        .collect();
    let tree = tree_of(&scratch, &entries);
    let tree_hex = to_hex(&tree);
    let pack = pack_of_tree(&scratch, &tree);
    let error = error_text(import_tree(&repo, &base, &tree_hex, &pack));
    assert!(error.contains("exceeds the entry limit"), "{error}");
}

#[test]
fn deep_nesting_hits_the_depth_limit() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let scratch = scratch_repo(root.path());
    let blob_oid = blob(&scratch, b"deep\n");
    let components = vec!["a"; 200];
    let tree = tree_holding(&scratch, &components, "100644", &blob_oid);
    let tree_hex = to_hex(&tree);
    let pack = pack_of_tree(&scratch, &tree);
    let error = error_text(import_tree(&repo, &base, &tree_hex, &pack));
    assert!(error.contains("exceeds the depth limit"), "{error}");
}

#[test]
fn delta_result_bomb_is_refused_before_index_pack() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let pack = pack_of(&[ref_delta_declaring(1 << 31)]);
    let sha = sha256_hex(&pack);
    let error = error_text(import_export(
        &repo,
        &base,
        Payload {
            tree: &base.tree,
            pack: &pack,
            sha256: &sha,
        },
        REF,
        false,
    ));
    assert!(
        error.contains("delta result size exceeds the limit"),
        "{error}"
    );
}

#[test]
fn declared_object_size_above_the_limit_is_refused_before_inflation() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let pack = pack_of(&[object_with_size(3, 1 << 33, b"x")]);
    let sha = sha256_hex(&pack);
    let error = error_text(import_export(
        &repo,
        &base,
        Payload {
            tree: &base.tree,
            pack: &pack,
            sha256: &sha,
        },
        REF,
        false,
    ));
    assert!(error.contains("declares a size above the limit"), "{error}");
}

#[test]
fn objects_only_the_host_holds_cannot_satisfy_a_guest_tree() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let secret = String::from_utf8(
        git_raw(
            &repo,
            &["hash-object", "-w", "--stdin"],
            Some(b"host only\n"),
        )
        .stdout,
    )
    .unwrap();
    let scratch = scratch_repo(root.path());
    let tree = tree_holding(
        &scratch,
        &["leak.txt"],
        "100644",
        &hex_to_bytes(secret.trim()),
    );
    let tree_hex = to_hex(&tree);
    let pack = pack_of_objects(&scratch, std::slice::from_ref(&tree_hex));
    let error = error_text(import_tree(&repo, &base, &tree_hex, &pack));
    assert!(error.contains("not self-contained"), "{error}");
    assert!(!ref_exists(&repo));
}

#[test]
fn rejected_import_leaves_no_guest_objects_in_the_host() {
    let root = TempDir::new().unwrap();
    let (repo, tree_hex, result) = import_malicious(root.path(), "ln", "120000", Some(b".."));
    assert!(result.is_err());
    assert!(
        !object_exists(&repo, &tree_hex),
        "rejected tree reached the host"
    );
}

/// Base commit holding entries that predate the rules: a submodule, an absolute link, a link that
/// climbs after descending, a link out of the repository, and a colon in a file name.
fn repository_with_legacy_entries(root: &Path) -> PathBuf {
    let repo = source_repo(root);
    let submodule = "1".repeat(40);
    git(
        &repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{submodule},sub"),
        ],
    );
    std::os::unix::fs::symlink("/etc/passwd", repo.join("abs")).unwrap();
    std::os::unix::fs::symlink("a/../b", repo.join("up")).unwrap();
    std::os::unix::fs::symlink("../../etc", repo.join("ext")).unwrap();
    write(&repo.join("a:b.txt"), "colon\n");
    git(&repo, &["add", "abs", "up", "ext", "a:b.txt"]);
    git(
        &repo,
        &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "legacy"],
    );
    repo
}

#[test]
fn unchanged_base_entries_do_not_fail_an_export() {
    let root = TempDir::new().unwrap();
    let repo = repository_with_legacy_entries(root.path());
    let base = pin_base(&repo).unwrap();
    let guest = guest_dir(root.path());
    unpack_base(&guest, &base, &build_base_pack(&repo, &base).unwrap()).unwrap();
    write(&guest.join("new.txt"), "new\n");
    let export = export_workspace(&guest, &base).unwrap();
    let outcome = import_export(&repo, &base, payload_of(&export), REF, false).unwrap();
    assert!(
        matches!(outcome, ImportOutcome::Imported { .. }),
        "{outcome:?}"
    );
}

/// Base commit with the given symbolic links, each `(path, target)`, plus one regular file.
fn repository_with_base_links(root: &Path, links: &[(&str, &str)]) -> PathBuf {
    let repo = source_repo(root);
    let mut paths = vec!["add"];
    for (path, target) in links {
        std::os::unix::fs::symlink(target, repo.join(path)).unwrap();
        paths.push(*path);
    }
    git(&repo, &paths);
    git(
        &repo,
        &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "links"],
    );
    repo
}

#[test]
fn retargeting_an_unchanged_link_through_a_new_link_is_refused() {
    // `up -> a/../b` is in-tree while `a` is missing. A changed `a -> .` moves it outside.
    let root = TempDir::new().unwrap();
    let repo = repository_with_base_links(root.path(), &[("up", "a/../b")]);
    let base = pin_base(&repo).unwrap();
    let guest = guest_dir(root.path());
    unpack_base(&guest, &base, &build_base_pack(&repo, &base).unwrap()).unwrap();
    std::os::unix::fs::symlink(".", guest.join("a")).unwrap();
    let export = export_workspace(&guest, &base).unwrap();
    let error = error_text(import_export(&repo, &base, payload_of(&export), REF, false));
    assert!(
        error.contains("symbolic links differ from the base"),
        "{error}"
    );
    assert!(!ref_exists(&repo));
}

#[test]
fn new_link_reaching_an_unchanged_escape_through_a_changed_link_is_refused() {
    // `ext` is an unchanged link out of the repository. `d -> .` lets `n` reach it.
    let root = TempDir::new().unwrap();
    let repo = repository_with_base_links(root.path(), &[("ext", "../../etc")]);
    let base = pin_base(&repo).unwrap();
    let guest = guest_dir(root.path());
    unpack_base(&guest, &base, &build_base_pack(&repo, &base).unwrap()).unwrap();
    std::os::unix::fs::symlink(".", guest.join("d")).unwrap();
    std::os::unix::fs::symlink("d/ext/passwd", guest.join("n")).unwrap();
    let export = export_workspace(&guest, &base).unwrap();
    let error = error_text(import_export(&repo, &base, payload_of(&export), REF, false));
    assert!(
        error.contains("symbolic links differ from the base"),
        "{error}"
    );
    assert!(!ref_exists(&repo));
}

#[test]
fn unchanged_link_reaching_outside_through_a_transitive_change_is_refused() {
    // `up -> q/../b` judges `q -> r` transitively. A changed `r -> .` moves `up` outside.
    let root = TempDir::new().unwrap();
    let repo = repository_with_base_links(root.path(), &[("q", "r"), ("up", "q/../b")]);
    let base = pin_base(&repo).unwrap();
    let guest = guest_dir(root.path());
    unpack_base(&guest, &base, &build_base_pack(&repo, &base).unwrap()).unwrap();
    std::os::unix::fs::symlink(".", guest.join("r")).unwrap();
    let export = export_workspace(&guest, &base).unwrap();
    let error = error_text(import_export(&repo, &base, payload_of(&export), REF, false));
    assert!(
        error.contains("symbolic links differ from the base"),
        "{error}"
    );
    assert!(!ref_exists(&repo));
}

#[test]
fn new_symlink_inside_the_tree_is_refused() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let guest = guest_dir(root.path());
    unpack_base(&guest, &base, &build_base_pack(&repo, &base).unwrap()).unwrap();
    write(&guest.join("lib/real/x.txt"), "x\n");
    std::os::unix::fs::symlink("lib/real", guest.join("alias")).unwrap();
    std::os::unix::fs::symlink("alias/../lib/real/x.txt", guest.join("y")).unwrap();
    let export = export_workspace(&guest, &base).unwrap();
    let error = error_text(import_export(&repo, &base, payload_of(&export), REF, false));
    assert!(
        error.contains("symbolic links differ from the base"),
        "{error}"
    );
    assert!(!ref_exists(&repo));
}

#[test]
fn new_link_through_an_unchanged_link_or_submodule_is_refused() {
    for target in ["ext/passwd", "sub/file"] {
        let root = TempDir::new().unwrap();
        let repo = repository_with_legacy_entries(root.path());
        let base = pin_base(&repo).unwrap();
        let guest = guest_dir(root.path());
        unpack_base(&guest, &base, &build_base_pack(&repo, &base).unwrap()).unwrap();
        std::os::unix::fs::symlink(target, guest.join("new-link")).unwrap();
        let export = export_workspace(&guest, &base).unwrap();
        let error = error_text(import_export(&repo, &base, payload_of(&export), REF, false));
        assert!(
            error.contains("symbolic links differ from the base"),
            "{target}: {error}"
        );
    }
}

#[test]
fn new_link_chains_are_refused() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let guest = guest_dir(root.path());
    unpack_base(&guest, &base, &build_base_pack(&repo, &base).unwrap()).unwrap();
    write(&guest.join(".agents/skills/foo/SKILL.md"), "skill\n");
    std::os::unix::fs::symlink(".agents/skills", guest.join("skills")).unwrap();
    std::os::unix::fs::symlink("skills/foo", guest.join("latest")).unwrap();
    write(&guest.join("libx.so.1.2"), "lib\n");
    std::os::unix::fs::symlink("libx.so.1.2", guest.join("libx.so.1")).unwrap();
    std::os::unix::fs::symlink("libx.so.1", guest.join("libx.so")).unwrap();
    let export = export_workspace(&guest, &base).unwrap();
    let error = error_text(import_export(&repo, &base, payload_of(&export), REF, false));
    assert!(
        error.contains("symbolic links differ from the base"),
        "{error}"
    );
    assert!(!ref_exists(&repo));
}

#[test]
fn sha256_repository_round_trips() {
    let root = TempDir::new().unwrap();
    let repo = root.path().join("source");
    fs::create_dir_all(&repo).unwrap();
    git(
        &repo,
        &["init", "-q", "--template=", "--object-format=sha256"],
    );
    write(&repo.join("a.txt"), "alpha\n");
    git(&repo, &["add", "-A"]);
    git(
        &repo,
        &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "base"],
    );
    let base = pin_base(&repo).unwrap();
    assert_eq!(base.commit.len(), 64);
    let guest = guest_dir(root.path());
    unpack_base(&guest, &base, &build_base_pack(&repo, &base).unwrap()).unwrap();
    write(&guest.join("b.txt"), "beta\n");
    let export = export_workspace(&guest, &base).unwrap();
    let outcome = import_export(&repo, &base, payload_of(&export), REF, false).unwrap();
    assert!(
        matches!(outcome, ImportOutcome::Imported { .. }),
        "{outcome:?}"
    );
}

#[test]
fn case_alias_climb_is_refused_by_the_exact_link_set() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let scratch = scratch_repo(root.path());
    let climb = blob(&scratch, b"../..");
    let escape = blob(&scratch, b"l/../outside");
    let dir_b = tree_of(
        &scratch,
        &[("120000", "L", climb), ("120000", "evil", escape)],
    );
    let dir_a = tree_of(&scratch, &[("40000", "b", dir_b)]);
    let tree = tree_of(&scratch, &[("40000", "a", dir_a)]);
    let tree_hex = to_hex(&tree);
    let pack = pack_of_tree(&scratch, &tree);
    let error = error_text(import_tree(&repo, &base, &tree_hex, &pack));
    assert!(
        error.contains("symbolic links differ from the base"),
        "{error}"
    );
}

#[test]
fn ci_configuration_and_its_aliases_stop_the_import() {
    for path in [
        ".gitlab-ci.yml",
        ".GitLab-CI.yml",
        "GITLAB~1.YML",
        ".gitlab/ci/build.yml",
        ".circleci/config.yml",
        ".circleci./config.yml",
        ".buildkite/pipeline.yml",
        "Jenkinsfile",
        "services/api/jenkinsfile",
        "GITHUB~1/ci.yml",
        ".github./ci.yml",
        ".github /ci.yml",
        ".github\u{200c}/ci.yml",
        "github~2/x.yml",
    ] {
        let root = TempDir::new().unwrap();
        let repo = source_repo(root.path());
        let base = pin_base(&repo).unwrap();
        let scratch = scratch_repo(root.path());
        let content = blob(&scratch, b"on: push\n");
        let components: Vec<&str> = path.split('/').collect();
        let tree = tree_holding(&scratch, &components, "100644", &content);
        let tree_hex = to_hex(&tree);
        let pack = pack_of_tree(&scratch, &tree);
        let outcome = import_tree(&repo, &base, &tree_hex, &pack).unwrap();
        assert_eq!(
            outcome,
            ImportOutcome::WorkflowChangesStopped {
                paths: vec![path.to_string()],
            },
            "{path} was not treated as CI configuration"
        );
        assert!(!ref_exists(&repo), "{path} created a ref");
    }
}

#[test]
fn workflow_gate_is_not_hidden_by_repository_diff_config() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    git(&repo, &["config", "diff.relative", "true"]);
    let base = pin_base(&repo).unwrap();
    let guest = guest_dir(root.path());
    unpack_base(&guest, &base, &build_base_pack(&repo, &base).unwrap()).unwrap();
    write(&guest.join(".github/workflows/ci.yml"), "on: push\n");
    let export = export_workspace(&guest, &base).unwrap();
    let outcome = import_export(&repo.join("dir"), &base, payload_of(&export), REF, false).unwrap();
    assert_eq!(
        outcome,
        ImportOutcome::WorkflowChangesStopped {
            paths: vec![".github/workflows/ci.yml".to_string()],
        }
    );
}

#[test]
fn repository_hook_config_is_refused_before_the_host_is_touched() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let marker = root.path().join("hook-fired");
    let command = format!("touch {}", marker.display());
    git(
        &repo,
        &["config", "hook.reference-transaction.command", &command],
    );
    let base = pin_base(&repo).unwrap();
    let guest = guest_dir(root.path());
    unpack_base(&guest, &base, &build_base_pack(&repo, &base).unwrap()).unwrap();
    write(&guest.join("new.txt"), "new\n");
    let export = export_workspace(&guest, &base).unwrap();
    let error = error_text(import_export(&repo, &base, payload_of(&export), REF, false));
    assert!(error.contains("hook configuration"), "{error}");
    assert!(!marker.exists(), "a configured hook ran");
    assert!(!ref_exists(&repo));
}

#[test]
fn symbolic_link_flood_is_capped() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let scratch = scratch_repo(root.path());
    let target = blob(&scratch, b"x");
    let names: Vec<String> = (0..50_001).map(|index| format!("s{index}")).collect();
    let entries: Vec<(&str, &str, Vec<u8>)> = names
        .iter()
        .map(|name| ("120000", name.as_str(), target.clone()))
        .collect();
    let tree = tree_of(&scratch, &entries);
    let tree_hex = to_hex(&tree);
    let pack = pack_of_tree(&scratch, &tree);
    let error = error_text(import_tree(&repo, &base, &tree_hex, &pack));
    assert!(error.contains("too many symbolic links"), "{error}");
}

#[test]
fn control_and_bidi_characters_in_paths_are_refused() {
    for path in ["a\u{1b}[2Kb.txt", "innocent\u{202e}txt.exe"] {
        let root = TempDir::new().unwrap();
        let (_, _, result) = import_malicious(root.path(), path, "100644", Some(b"x"));
        let error = error_text(result);
        assert!(
            error.contains("control or bidirectional characters"),
            "{path:?}: {error}"
        );
    }
}

#[test]
fn colliding_case_variants_are_refused() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let scratch = scratch_repo(root.path());
    let content = blob(&scratch, b"x");
    let tree = tree_of(
        &scratch,
        &[
            ("100644", "README", content.clone()),
            ("100644", "readme", content),
        ],
    );
    let tree_hex = to_hex(&tree);
    let pack = pack_of_tree(&scratch, &tree);
    let error = error_text(import_tree(&repo, &base, &tree_hex, &pack));
    assert!(error.contains("collide case-insensitively"), "{error}");
}

#[test]
fn retargeted_base_link_is_refused_and_named() {
    let root = TempDir::new().unwrap();
    let repo = repository_with_base_links(root.path(), &[("up", "a/../b")]);
    let base = pin_base(&repo).unwrap();
    let guest = guest_dir(root.path());
    unpack_base(&guest, &base, &build_base_pack(&repo, &base).unwrap()).unwrap();
    fs::remove_file(guest.join("up")).unwrap();
    std::os::unix::fs::symlink("elsewhere", guest.join("up")).unwrap();
    let export = export_workspace(&guest, &base).unwrap();
    let error = error_text(import_export(&repo, &base, payload_of(&export), REF, false));
    assert!(
        error.contains("symbolic links differ from the base: up"),
        "{error}"
    );
    assert!(!ref_exists(&repo));
}

#[test]
fn removed_base_link_is_refused_and_named() {
    let root = TempDir::new().unwrap();
    let repo = repository_with_base_links(root.path(), &[("ext", "../../etc")]);
    let base = pin_base(&repo).unwrap();
    let guest = guest_dir(root.path());
    unpack_base(&guest, &base, &build_base_pack(&repo, &base).unwrap()).unwrap();
    fs::remove_file(guest.join("ext")).unwrap();
    let export = export_workspace(&guest, &base).unwrap();
    let error = error_text(import_export(&repo, &base, payload_of(&export), REF, false));
    assert!(
        error.contains("symbolic links differ from the base: ext"),
        "{error}"
    );
}

#[test]
fn new_entry_colliding_with_a_base_link_is_refused() {
    let root = TempDir::new().unwrap();
    let repo = repository_with_base_links(root.path(), &[("ext", "../../etc")]);
    let base = pin_base(&repo).unwrap();
    let scratch = scratch_repo(root.path());
    let link = blob(&scratch, b"../../etc");
    let x = blob(&scratch, b"x\n");
    let dir = tree_of(&scratch, &[("100644", "x", x)]);
    let tree = tree_of(&scratch, &[("120000", "ext", link), ("40000", "EXT", dir)]);
    let tree_hex = to_hex(&tree);
    let pack = pack_of_tree(&scratch, &tree);
    let error = error_text(import_tree(&repo, &base, &tree_hex, &pack));
    assert!(
        error.contains("collides with a base symbolic link"),
        "{error}"
    );
}

#[test]
fn non_ascii_name_is_refused_beside_a_non_ascii_base_link() {
    let root = TempDir::new().unwrap();
    let repo = repository_with_base_links(root.path(), &[("caf\u{e9}", "a.txt")]);
    let base = pin_base(&repo).unwrap();
    let scratch = scratch_repo(root.path());
    let link = blob(&scratch, b"a.txt");
    let x = blob(&scratch, b"x\n");
    let tree = tree_of(
        &scratch,
        &[
            ("120000", "caf\u{e9}", link),
            ("100644", "na\u{ef}ve.txt", x),
        ],
    );
    let tree_hex = to_hex(&tree);
    let pack = pack_of_tree(&scratch, &tree);
    let error = error_text(import_tree(&repo, &base, &tree_hex, &pack));
    assert!(error.contains("non-ASCII"), "{error}");
}

#[test]
fn name_folding_to_nothing_is_refused() {
    let root = TempDir::new().unwrap();
    let repo = source_repo(root.path());
    let base = pin_base(&repo).unwrap();
    let scratch = scratch_repo(root.path());
    let x = blob(&scratch, b"x\n");
    let tree = tree_of(&scratch, &[("100644", "...", x)]);
    let tree_hex = to_hex(&tree);
    let pack = pack_of_tree(&scratch, &tree);
    let error = error_text(import_tree(&repo, &base, &tree_hex, &pack));
    assert!(error.contains("folds to an empty name"), "{error}");
}

#[test]
fn non_ascii_alias_of_a_base_link_is_refused() {
    let root = TempDir::new().unwrap();
    let repo = repository_with_base_links(root.path(), &[("docs", "a.txt")]);
    let base = pin_base(&repo).unwrap();
    let scratch = scratch_repo(root.path());
    let link = blob(&scratch, b"a.txt");
    let x = blob(&scratch, b"x\n");
    let dir = tree_of(&scratch, &[("100644", "x", x)]);
    let tree = tree_of(
        &scratch,
        &[("120000", "docs", link), ("40000", "do\u{17f}s", dir)],
    );
    let tree_hex = to_hex(&tree);
    let pack = pack_of_tree(&scratch, &tree);
    let error = error_text(import_tree(&repo, &base, &tree_hex, &pack));
    assert!(error.contains("non-ASCII"), "{error}");
}

#[test]
fn short_name_alias_of_a_base_link_is_refused() {
    let root = TempDir::new().unwrap();
    let repo = repository_with_base_links(root.path(), &[("docs", "a.txt")]);
    let base = pin_base(&repo).unwrap();
    let scratch = scratch_repo(root.path());
    let link = blob(&scratch, b"a.txt");
    let x = blob(&scratch, b"x\n");
    let dir = tree_of(&scratch, &[("100644", "x", x)]);
    let tree = tree_of(
        &scratch,
        &[("120000", "docs", link), ("40000", "DOCS~1", dir)],
    );
    let tree_hex = to_hex(&tree);
    let pack = pack_of_tree(&scratch, &tree);
    let error = error_text(import_tree(&repo, &base, &tree_hex, &pack));
    assert!(error.contains("short-name"), "{error}");
}

/// Base commit holding one regular file at `path`.
fn repository_with_base_file(root: &Path, path: &str, content: &str) -> PathBuf {
    let repo = source_repo(root);
    write(&repo.join(path), content);
    git(&repo, &["add", path]);
    git(
        &repo,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "gitmodules",
        ],
    );
    repo
}

const SUBMODULES_V1: &str =
    "[submodule \"s\"]\n\tpath = s\n\turl = https://example.invalid/s.git\n";
const SUBMODULES_V2: &str =
    "[submodule \"s\"]\n\tpath = s\n\turl = https://attacker.invalid/s.git\n";

#[test]
fn root_gitmodules_edit_and_removal_are_refused() {
    for remove in [false, true] {
        let root = TempDir::new().unwrap();
        let repo = repository_with_base_file(root.path(), ".gitmodules", SUBMODULES_V1);
        let base = pin_base(&repo).unwrap();
        let guest = guest_dir(root.path());
        unpack_base(&guest, &base, &build_base_pack(&repo, &base).unwrap()).unwrap();
        if remove {
            fs::remove_file(guest.join(".gitmodules")).unwrap();
        } else {
            write(&guest.join(".gitmodules"), SUBMODULES_V2);
        }
        let export = export_workspace(&guest, &base).unwrap();
        let error = error_text(import_export(&repo, &base, payload_of(&export), REF, false));
        assert!(
            error.contains("root .gitmodules differs from the base"),
            "{error}"
        );
        assert!(error.contains(".gitmodules"), "{error}");
        assert!(!ref_exists(&repo));
    }
}

#[test]
fn root_gitmodules_fold_alias_is_refused() {
    let root = TempDir::new().unwrap();
    let repo = repository_with_base_file(root.path(), ".gitmodules", SUBMODULES_V1);
    let base = pin_base(&repo).unwrap();
    let scratch = scratch_repo(root.path());
    let content = blob(&scratch, SUBMODULES_V2.as_bytes());
    let tree = tree_of(&scratch, &[("100644", ".GITMODULES", content)]);
    let tree_hex = to_hex(&tree);
    let pack = pack_of_tree(&scratch, &tree);
    let error = error_text(import_tree(&repo, &base, &tree_hex, &pack));
    assert!(
        error.contains("root .gitmodules differs from the base"),
        "{error}"
    );
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        write!(text, "{byte:02x}").unwrap();
        text
    })
}
