//! Moves a repository's base commit into a VM and brings the guest's work back.
//!
//! Host-side Git runs only through `trusted_git`, so hooks and filters stay disabled.
//! Data from the guest is hostile: pack sizes and tree entries are capped, the pack digest is
//! checked before Git reads the pack, and paths and symlinks are checked before a commit is made.
//! Nothing here checks anything out. The guest stops its processes before it calls `export_workspace`.

use crate::error::{CruiseError, Result};
use crate::trusted_git::{
    diff_paths, git_output, git_output_with_input, parse_oid, valid_oid, worktree_tree,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

/// Largest pack accepted in either direction.
pub const MAX_PACK_BYTES: usize = 512 * 1024 * 1024;
const MAX_TREE_ENTRIES: usize = 200_000;
const MAX_PATH_BYTES: usize = 4096;
const MAX_SYMLINK_TARGET_BYTES: u64 = 4096;
const WORKFLOW_DIRECTORY: &str = ".github";
const EXPORT_MESSAGE: &str = "cruise microVM export";
const GUEST_BRANCH: &str = "refs/heads/cruise-base";

/// The base commit and its tree, pinned when the run starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaseSnapshot {
    pub commit: String,
    pub tree: String,
}

/// Guest output: the workspace tree, a pack of objects absent from the base, and the pack digest.
#[derive(Debug)]
pub struct Export {
    pub tree: String,
    pub pack: Vec<u8>,
    pub sha256: String,
}

/// Guest output as received by the host. Every field is untrusted until `import_export` checks it.
#[derive(Clone, Copy, Debug)]
pub struct Payload<'a> {
    pub tree: &'a str,
    pub pack: &'a [u8],
    pub sha256: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ImportOutcome {
    /// `reference` now points at a commit whose parent is the base commit. Nothing was checked out.
    Imported { reference: String, commit: String },
    /// The export changes `.github/`. No ref was created, so nothing is eligible for push.
    WorkflowChangesStopped { paths: Vec<String> },
}

/// Record the commit and tree that the run starts from.
///
/// # Errors
/// Returns an error when `HEAD` is not a commit.
pub fn pin_base(repo: &Path) -> Result<BaseSnapshot> {
    let commit = rev_parse(repo, "HEAD^{commit}")?;
    let tree = rev_parse(repo, &format!("{commit}^{{tree}}"))?;
    Ok(BaseSnapshot { commit, tree })
}

/// Pack holding exactly the base commit, its trees, and its blobs. No history, no working tree
/// files, and no repository configuration.
///
/// # Errors
/// Returns an error when Git fails or the pack exceeds `MAX_PACK_BYTES`.
pub fn build_base_pack(repo: &Path, base: &BaseSnapshot) -> Result<Vec<u8>> {
    let listing = git_output(repo, &["rev-list", "--objects", "--no-walk", &base.commit])?;
    let mut input = String::new();
    for line in listing.stdout.split(|byte| *byte == b'\n') {
        let Some(oid) = line.split(|byte| *byte == b' ').next() else {
            continue;
        };
        if oid.is_empty() {
            continue;
        }
        let oid = std::str::from_utf8(oid).map_err(|_| invalid("malformed object listing"))?;
        if !valid_oid(oid) {
            return Err(invalid("malformed object listing"));
        }
        input.push_str(oid);
        input.push('\n');
    }
    let pack = git_output_with_input(
        repo,
        &["pack-objects", "--stdout", "--quiet", "--no-reuse-delta"],
        input.as_bytes(),
    )?
    .stdout;
    check_pack_size(&pack)?;
    Ok(pack)
}

/// Guest side: create a repository with no history in `dest`, load the base pack, and check out
/// its tree. Returns `HEAD^{tree}` for the host to compare with `base.tree`.
///
/// # Errors
/// Returns an error when the pack is oversized or does not hold the base commit.
pub fn unpack_base(dest: &Path, base: &BaseSnapshot, pack: &[u8]) -> Result<String> {
    check_pack_size(pack)?;
    std::fs::create_dir_all(dest).map_err(|error| io_error("create guest repository", &error))?;
    git_output(dest, &["init", "--quiet", "--template="])?;
    // Not `--strict`: the base commit names its parent, which this repository deliberately lacks.
    // `--no-walk` checks the commit's own trees and blobs without following that parent.
    git_output_with_input(dest, &["index-pack", "--stdin"], pack)?;
    git_output(
        dest,
        &[
            "rev-list",
            "--objects",
            "--no-walk",
            "--missing=error",
            &base.commit,
        ],
    )?;
    let zeros = zero_oid(&base.commit);
    git_output(dest, &["update-ref", GUEST_BRANCH, &base.commit, &zeros])?;
    git_output(dest, &["symbolic-ref", "HEAD", GUEST_BRANCH])?;
    git_output(dest, &["read-tree", "--reset", "-u", "HEAD"])?;
    rev_parse(dest, "HEAD^{tree}")
}

/// Host side: abort when the guest's reported base tree is not the pinned one.
///
/// # Errors
/// Returns an error on any mismatch.
pub fn verify_unpacked_tree(reported: &str, base: &BaseSnapshot) -> Result<()> {
    if reported == base.tree {
        Ok(())
    } else {
        Err(invalid("guest base tree does not match the pinned base"))
    }
}

/// Guest side: record the final workspace as a tree and pack the objects it adds to `base`.
/// Callers stop every guest process before calling this.
///
/// # Errors
/// Returns an error when Git fails, the pack exceeds `MAX_PACK_BYTES`, or the filter check fails.
pub fn export_workspace(workspace: &Path, base: &BaseSnapshot) -> Result<Export> {
    let tree = worktree_tree(workspace)?;
    let input = format!("{tree}\n^{}\n", base.tree);
    let pack = git_output_with_input(
        workspace,
        &[
            "pack-objects",
            "--revs",
            "--stdout",
            "--quiet",
            "--no-reuse-delta",
        ],
        input.as_bytes(),
    )?
    .stdout;
    check_pack_size(&pack)?;
    let sha256 = sha256_hex(&pack);
    Ok(Export { tree, pack, sha256 })
}

/// Host side: verify the guest's export and, if it is clean, create `reference` as a commit on top
/// of `base`. The working tree and index are never touched.
///
/// `allow_workflow_changes` is the user's explicit override for a `.github/` change.
///
/// # Errors
/// Returns an error when the payload fails any check. Nothing is referenced in that case.
pub fn import_export(
    repo: &Path,
    base: &BaseSnapshot,
    payload: Payload<'_>,
    reference: &str,
    allow_workflow_changes: bool,
) -> Result<ImportOutcome> {
    check_pack_size(payload.pack)?;
    if !valid_oid(payload.tree) {
        return Err(invalid("guest tree id is malformed"));
    }
    if sha256_hex(payload.pack) != payload.sha256 {
        return Err(invalid("pack digest does not match"));
    }
    git_output_with_input(repo, &["index-pack", "--stdin", "--strict"], payload.pack)?;
    let kind = git_output(repo, &["cat-file", "-t", payload.tree])?;
    if kind.stdout != b"tree\n" {
        return Err(invalid("guest tree id does not name a tree"));
    }
    check_tree_paths(repo, payload.tree)?;

    let changed = diff_paths(repo, &base.tree, payload.tree)?;
    let workflow: Vec<String> = changed
        .into_iter()
        .filter(|path| {
            path.split('/')
                .any(|part| part.eq_ignore_ascii_case(WORKFLOW_DIRECTORY))
        })
        .collect();
    if !workflow.is_empty() && !allow_workflow_changes {
        return Ok(ImportOutcome::WorkflowChangesStopped { paths: workflow });
    }

    let commit = parse_oid(
        "git commit-tree",
        &git_output(
            repo,
            &[
                "commit-tree",
                payload.tree,
                "-p",
                &base.commit,
                "--no-gpg-sign",
                "-m",
                EXPORT_MESSAGE,
            ],
        )?
        .stdout,
    )?;
    git_output(
        repo,
        &[
            "rev-list",
            "--objects",
            "--no-walk",
            "--missing=error",
            &commit,
        ],
    )?;
    let zeros = zero_oid(&base.commit);
    git_output(repo, &["update-ref", reference, &commit, &zeros])?;
    Ok(ImportOutcome::Imported {
        reference: reference.to_string(),
        commit,
    })
}

struct Entry<'a> {
    mode: &'a [u8],
    kind: &'a [u8],
    oid: &'a [u8],
    path: &'a str,
}

fn check_tree_paths(repo: &Path, tree: &str) -> Result<()> {
    let listing = git_output(repo, &["ls-tree", "-r", "-z", "--full-tree", tree])?;
    let mut entries = Vec::new();
    for record in listing.stdout.split(|byte| *byte == 0) {
        if record.is_empty() {
            continue;
        }
        if entries.len() == MAX_TREE_ENTRIES {
            return Err(invalid("guest tree has too many entries"));
        }
        let tab = record
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or_else(|| invalid("malformed tree listing"))?;
        let (meta, path) = record.split_at(tab);
        let path = std::str::from_utf8(&path[1..]).map_err(|_| invalid("path is not UTF-8"))?;
        let mut fields = meta.split(|byte| *byte == b' ');
        let (Some(mode), Some(kind), Some(oid)) = (fields.next(), fields.next(), fields.next())
        else {
            return Err(invalid("malformed tree listing"));
        };
        entries.push(Entry {
            mode,
            kind,
            oid,
            path,
        });
    }

    let symlinks: BTreeSet<&str> = entries
        .iter()
        .filter(|entry| entry.mode == b"120000")
        .map(|entry| entry.path)
        .collect();
    for entry in &entries {
        check_path(entry.path)?;
        match entry.mode {
            b"100644" | b"100664" | b"100755" if entry.kind == b"blob" => {}
            b"120000" if entry.kind == b"blob" => {
                if last_component(entry.path).eq_ignore_ascii_case(".gitmodules") {
                    return Err(invalid(".gitmodules must not be a symbolic link"));
                }
                let target = symlink_target(repo, entry)?;
                check_symlink(entry.path, &target, &symlinks)?;
            }
            b"160000" => return Err(invalid("submodules are not supported")),
            _ => return Err(invalid("tree contains an unsupported entry type")),
        }
    }
    Ok(())
}

fn check_path(path: &str) -> Result<()> {
    if path.is_empty() || path.len() > MAX_PATH_BYTES || path.contains('\\') {
        return Err(invalid("path is not allowed"));
    }
    for component in path.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(invalid("path is not allowed"));
        }
        if is_dot_git(component) {
            return Err(invalid(".git paths are not allowed"));
        }
    }
    Ok(())
}

/// Matches `.git` as Git protects it: any case, trailing dots or spaces (NTFS), ignorable code
/// points (HFS+), and the 8.3 short name `GIT~1` (NTFS).
fn is_dot_git(component: &str) -> bool {
    let visible: String = component
        .chars()
        .filter(|character| {
            !matches!(
                character,
                '\u{00ad}' | '\u{200c}' | '\u{200d}' | '\u{200e}' | '\u{200f}' | '\u{feff}'
            )
        })
        .collect();
    let folded = visible.trim_end_matches(['.', ' ']).to_lowercase();
    folded == ".git" || folded == "git~1"
}

fn last_component(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn symlink_target(repo: &Path, entry: &Entry<'_>) -> Result<Vec<u8>> {
    let oid = std::str::from_utf8(entry.oid).map_err(|_| invalid("malformed blob id"))?;
    let size = git_output(repo, &["cat-file", "-s", oid])?;
    let size: u64 = std::str::from_utf8(&size.stdout)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .ok_or_else(|| invalid("malformed blob size"))?;
    if size > MAX_SYMLINK_TARGET_BYTES {
        return Err(invalid("symbolic link target is too long"));
    }
    Ok(git_output(repo, &["cat-file", "blob", oid])?.stdout)
}

/// Resolve a symbolic link lexically from its own directory. The target must stay inside the
/// tree, must not reach `.git`, and must not pass through another symbolic link.
fn check_symlink(path: &str, target: &[u8], symlinks: &BTreeSet<&str>) -> Result<()> {
    let outside = || invalid("symbolic link points outside the repository");
    let target = std::str::from_utf8(target).map_err(|_| outside())?;
    if target.is_empty() || target.starts_with('/') || target.contains(['\\', '\0']) {
        return Err(outside());
    }
    let mut resolved: Vec<&str> = path.split('/').collect();
    resolved.pop();
    for component in target.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if resolved.pop().is_none() {
                    return Err(outside());
                }
            }
            name => {
                if is_dot_git(name) {
                    return Err(invalid(".git paths are not allowed"));
                }
                resolved.push(name);
                if symlinks.contains(resolved.join("/").as_str()) {
                    return Err(outside());
                }
            }
        }
    }
    Ok(())
}

fn check_pack_size(pack: &[u8]) -> Result<()> {
    if pack.len() > MAX_PACK_BYTES {
        return Err(invalid("pack exceeds the size limit"));
    }
    Ok(())
}

fn rev_parse(repo: &Path, revision: &str) -> Result<String> {
    let output = git_output(repo, &["rev-parse", "--verify", revision])?;
    parse_oid("git rev-parse", &output.stdout)
}

fn zero_oid(like: &str) -> String {
    "0".repeat(like.len())
}

/// Lowercase hex SHA-256 of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest
        .iter()
        .fold(String::with_capacity(64), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

fn invalid(message: &str) -> CruiseError {
    CruiseError::Other(format!("microVM pack: {message}"))
}

fn io_error(action: &str, error: &std::io::Error) -> CruiseError {
    CruiseError::Other(format!("microVM pack: cannot {action}: {error}"))
}
