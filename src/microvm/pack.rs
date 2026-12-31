//! Moves a repository's base commit into a VM and brings the guest's work back.
//!
//! Host-side Git runs only through `trusted_git`, so hooks and filters stay disabled.
//! Data from the guest is hostile. The pack's header and inflated sizes are scanned before Git
//! reads it, every guest-facing Git child has a deadline and resource limits, and guest objects
//! land in a quarantine repository that cannot see host objects. Only an accepted tree's objects
//! move into the host repository, and nothing is checked out.
//! The guest stops its processes before it calls `export_workspace`.

mod names;
mod scan;
mod walk;

use crate::error::{CruiseError, Result};
use crate::trusted_git::{
    GUEST_LIMITS, create_private_tempdir, ensure_no_repository_hook_config, git_output,
    git_output_with_input, limited_output, parse_oid, valid_oid, worktree_tree,
};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

#[cfg(test)]
#[path = "pack_tests.rs"]
#[expect(clippy::unwrap_used, reason = "isolated contract fixtures")]
mod tests;

/// Largest pack accepted in either direction.
pub const MAX_PACK_BYTES: usize = 512 * 1024 * 1024;
const MAX_CHILD_OUTPUT: usize = 1 << 20;
const MAX_LISTING_BYTES: usize = 64 << 20;
const EXPORT_MESSAGE: &str = "cruise microVM export";
const GUEST_BRANCH: &str = "refs/heads/cruise-base";

/// The branch that the guest's workspace has checked out.
pub(crate) fn guest_branch() -> &'static str {
    GUEST_BRANCH.trim_start_matches("refs/heads/")
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportOutcome {
    /// `reference` now points at a commit whose parent is the base commit. Nothing was checked out.
    Imported { reference: String, commit: String },
    /// The export changes CI configuration. No ref was created, so nothing is eligible for push.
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
    let format = object_format_flag(&base.commit)?;
    git_output(dest, &["init", "--quiet", "--template=", &format])?;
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
/// of `base`. Every check runs in a quarantine repository that cannot see host objects. Only the
/// accepted tree's objects reach `repo`, and nothing is checked out.
///
/// `allow_workflow_changes` is the user's explicit override for a CI configuration change.
///
/// Symbolic links and gitlinks must equal the base set exactly, so the guest cannot add, change,
/// remove or move a link. Link targets are never analysed. This is a deliberate limitation: a
/// legitimate new link is refused, and the rule is easier to audit than target analysis.
///
/// # Errors
/// Returns an error when any check fails. Nothing is referenced in that case.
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
    ensure_no_repository_hook_config(repo)?;
    scan::scan(payload.pack, base.commit.len() / 2)?;

    let quarantine = Quarantine::create(&base.commit)?;
    let dir = quarantine.path.as_path();
    // The base pack is host data. It is not indexed with `--strict` because the base commit names
    // a parent that the quarantine does not hold.
    let base_pack = build_base_pack(repo, base)?;
    limited(
        dir,
        &["index-pack", "--stdin"],
        &base_pack,
        MAX_CHILD_OUTPUT,
    )?;
    connectivity(dir, &base.commit)?;

    limited(
        dir,
        &["index-pack", "--stdin", "--strict"],
        payload.pack,
        MAX_CHILD_OUTPUT,
    )
    .map_err(|error| {
        invalid(&format!(
            "guest pack is not self-contained or is corrupt: {error}"
        ))
    })?;
    walk::check_tree(dir, payload.tree, &base.tree)?;

    let workflow = workflow_paths(&changed_paths(dir, &base.tree, payload.tree)?);
    if !workflow.is_empty() && !allow_workflow_changes {
        return Ok(ImportOutcome::WorkflowChangesStopped { paths: workflow });
    }

    connectivity(dir, payload.tree)?;
    let input = format!("{}\n^{}\n", payload.tree, base.tree);
    let pack = limited(
        dir,
        &[
            "pack-objects",
            "--revs",
            "--stdout",
            "--quiet",
            "--no-reuse-delta",
        ],
        input.as_bytes(),
        MAX_PACK_BYTES,
    )?;
    check_pack_size(&pack)?;

    // Accepted: only now do the tree's objects enter the host repository.
    git_output_with_input(repo, &["index-pack", "--stdin", "--strict"], &pack)?;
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
    connectivity_in(repo, &commit)?;
    let zeros = zero_oid(&base.commit);
    git_output(repo, &["update-ref", reference, &commit, &zeros])?;
    Ok(ImportOutcome::Imported {
        reference: reference.to_string(),
        commit,
    })
}

/// Every path that differs between two trees or commits. Reads guest-made trees
/// only, never a file of the working tree.
pub(crate) fn changed_paths(dir: &Path, before: &str, after: &str) -> Result<Vec<String>> {
    let listing = limited(
        dir,
        &[
            "diff-tree",
            "-r",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-relative",
            before,
            after,
        ],
        b"",
        MAX_LISTING_BYTES,
    )?;
    Ok(listing
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect())
}

/// The paths below a `.github/` directory and those of other CI services. A pushed
/// branch runs them with the repository's secrets, so these stop a publication.
pub(crate) fn workflow_paths(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .filter(|path| path.split('/').any(names::is_github) || names::is_ci_config(path))
        .cloned()
        .collect()
}

/// A bare repository in a private temporary directory, removed when dropped.
struct Quarantine {
    path: PathBuf,
}

impl Quarantine {
    fn create(base_commit: &str) -> Result<Self> {
        let quarantine = Self {
            path: create_private_tempdir()?,
        };
        let format = object_format_flag(base_commit)?;
        git_output(
            &quarantine.path,
            &["init", "--bare", "--quiet", "--template=", &format],
        )?;
        Ok(quarantine)
    }
}

impl Drop for Quarantine {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn limited(dir: &Path, args: &[&str], input: &[u8], max_output: usize) -> Result<Vec<u8>> {
    limited_output(dir, args, input, max_output, GUEST_LIMITS)
}

/// Every object reachable from `revision` is present, and none is missing.
fn connectivity(dir: &Path, revision: &str) -> Result<()> {
    limited(
        dir,
        &[
            "rev-list",
            "--count",
            "--objects",
            "--no-walk",
            "--missing=error",
            revision,
        ],
        b"",
        MAX_CHILD_OUTPUT,
    )
    .map(|_| ())
}

fn connectivity_in(repo: &Path, revision: &str) -> Result<()> {
    git_output(
        repo,
        &[
            "rev-list",
            "--count",
            "--objects",
            "--no-walk",
            "--missing=error",
            revision,
        ],
    )
    .map(|_| ())
}

/// Object format of the repository that `commit` belongs to, pinned so that no ambient
/// `GIT_DEFAULT_HASH` or Git default can change it.
fn object_format_flag(commit: &str) -> Result<String> {
    match commit.len() {
        40 => Ok("--object-format=sha1".to_string()),
        64 => Ok("--object-format=sha256".to_string()),
        _ => Err(invalid("base commit id has an unsupported length")),
    }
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
