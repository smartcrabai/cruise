use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use walkdir::WalkDir;

use crate::error::Result;
use crate::step_workspace::Workspace;

/// Compute the SHA-256 digest of arbitrary bytes.
pub(crate) fn sha256_digest(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let result = hasher.finalize();
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&result);
    hash
}

/// SHA-256 digest of a single filesystem entry's evidence.
pub(crate) type FileHash = [u8; 32];

/// A snapshot of a directory tree: entry path -> evidence digest.
pub(crate) type Snapshot = HashMap<PathBuf, FileHash>;

/// Tracks file changes between workflow steps using SHA-256 snapshots.
#[derive(Debug)]
pub struct FileTracker {
    /// Root directory to scan.
    root: PathBuf,

    /// Per-step snapshots keyed by step name.
    snapshots: HashMap<String, Snapshot>,

    /// Where the evidence is read from.
    workspace: Workspace,

    /// Guest tree ids keyed by step name. Not persisted with the checkpoint yet.
    #[cfg(test)]
    tree_snapshots: HashMap<String, String>,
}

/// Directories excluded from scanning.
const EXCLUDED_DIRS: &[&str] = &[".git", "target", "node_modules"];

impl FileTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::with_root(PathBuf::from("."))
    }

    #[must_use]
    pub fn with_root(root: PathBuf) -> Self {
        Self::with_workspace(root, Workspace::Local)
    }

    #[must_use]
    pub(crate) fn with_workspace(root: PathBuf, workspace: Workspace) -> Self {
        Self {
            root,
            snapshots: HashMap::new(),
            workspace,
            #[cfg(test)]
            tree_snapshots: HashMap::new(),
        }
    }

    #[must_use]
    pub(crate) fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// Snapshot the evidence for `step_name` in the tracker's workspace.
    ///
    /// # Errors
    ///
    /// Returns an error if the local scan fails or the guest cannot report its tree.
    #[cfg_attr(
        not(test),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "only the guest arm awaits"
        )
    )]
    pub(crate) async fn snapshot_workspace(&mut self, step_name: &str) -> Result<()> {
        #[cfg(test)]
        if let Workspace::Guest(guest) = &self.workspace {
            let guest = guest.clone();
            let tree = guest.tree_id().await?;
            self.tree_snapshots.insert(step_name.to_string(), tree);
            return Ok(());
        }
        self.take_snapshot(step_name)
    }

    /// Whether the evidence in the tracker's workspace changed since
    /// [`Self::snapshot_workspace`] for `step_name`. `false` if there is none.
    ///
    /// # Errors
    ///
    /// Returns an error if the local scan fails or the guest cannot report its tree.
    #[cfg_attr(
        not(test),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "only the guest arm awaits"
        )
    )]
    pub(crate) async fn files_changed_since(&self, step_name: &str) -> Result<bool> {
        #[cfg(test)]
        if let Workspace::Guest(guest) = &self.workspace {
            let Some(before) = self.tree_snapshots.get(step_name) else {
                return Ok(false);
            };
            return Ok(*before != guest.tree_id().await?);
        }
        self.has_files_changed(step_name)
    }

    /// Capture a snapshot of the root directory and associate it with `step_name`.
    ///
    /// # Errors
    ///
    /// Returns an error if filesystem evidence or tracked paths cannot be read.
    pub fn take_snapshot(&mut self, step_name: &str) -> Result<()> {
        let snapshot = take_current_snapshot(&self.root)?;
        self.snapshots.insert(step_name.to_string(), snapshot);
        Ok(())
    }

    /// Compare the snapshot for `step_name` against the current state.
    /// Returns `false` if no snapshot exists for that step.
    ///
    /// # Errors
    ///
    /// Returns an error if filesystem evidence or tracked paths cannot be read.
    pub fn has_files_changed(&self, step_name: &str) -> Result<bool> {
        let Some(old_snapshot) = self.snapshots.get(step_name) else {
            return Ok(false);
        };

        Ok(old_snapshot != &take_current_snapshot(&self.root)?)
    }

    /// Return a clone of every per-step snapshot currently held.
    ///
    /// Used by the graph-driven engine to persist file-tracker state alongside
    /// an execution-graph checkpoint, so that a resumed session can detect file changes
    /// exactly as the original run would have.
    #[must_use]
    pub fn snapshots(&self) -> HashMap<String, Snapshot> {
        self.snapshots.clone()
    }

    /// Replace all snapshots with previously captured state (see [`Self::snapshots`]).
    ///
    /// Used when resuming a session to restore the exact file-tracker state
    /// that was in effect before the session was interrupted.
    pub fn restore_snapshots(&mut self, snapshots: HashMap<String, Snapshot>) {
        self.snapshots = snapshots;
    }
}

impl Default for FileTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Capture file and symlink evidence from one workspace scan.
pub(crate) fn take_current_snapshot(root: &Path) -> Result<Snapshot> {
    let mut snapshot = HashMap::new();

    for entry in WalkDir::new(root)
        .into_iter()
        // Only prune entries inside the scan root. A workspace beneath a
        // directory named `target` or `node_modules` still needs a snapshot.
        .filter_entry(|e| {
            e.depth() == 0 || !EXCLUDED_DIRS.iter().any(|name| e.file_name() == *name)
        })
    {
        let entry = entry.map_err(|e| io::Error::other(e.to_string()))?;

        if entry.file_type().is_file() || entry.file_type().is_symlink() {
            let path = entry.path();
            if let Some(digest) = hash_entry(path, &fs::symlink_metadata(path)?)? {
                snapshot.insert(path.to_path_buf(), digest);
            }
        }
    }

    // Include tracked files even beneath generated directories, without scanning
    // their untracked contents. Only Git's explicit non-repository result
    // permits a walk-only snapshot. Any enumeration failure is incomplete evidence.
    let output = Command::new("git")
        .current_dir(root)
        .env("LC_ALL", "C")
        .args(["ls-files", "--cached", "-z", "--", "."])
        .output()
        .map_err(|error| {
            io::Error::other(format!(
                "running git ls-files in {}: {error}",
                root.display()
            ))
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.starts_with("fatal: not a git repository (") {
            return Ok(snapshot);
        }
        return Err(io::Error::other(format!(
            "git ls-files failed in {} ({}): {}",
            root.display(),
            output.status,
            stderr.trim()
        ))
        .into());
    }

    if output.stdout.is_empty() {
        return Ok(snapshot);
    }
    let names = output.stdout.strip_suffix(&[0]).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "unterminated path from git ls-files",
        )
    })?;
    for name in names.split(|byte| *byte == 0) {
        #[cfg(unix)]
        let name = {
            use std::os::unix::ffi::OsStrExt as _;
            std::ffi::OsStr::from_bytes(name)
        };
        #[cfg(not(unix))]
        let name = std::ffi::OsStr::new(
            std::str::from_utf8(name)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
        );
        add_tracked_entry(root, Path::new(name), &mut snapshot)?;
    }
    Ok(snapshot)
}

/// Inspect each component so a tracked path beneath a replaced directory never
/// causes a symlink's referent to be read, even in a pruned subtree.
fn add_tracked_entry(root: &Path, relative: &Path, snapshot: &mut Snapshot) -> Result<()> {
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(
            io::Error::new(io::ErrorKind::InvalidData, "invalid path from git ls-files").into(),
        );
    }
    if relative
        .components()
        .any(|component| component.as_os_str() == ".git")
        || snapshot.contains_key(&root.join(relative))
    {
        return Ok(());
    }

    let mut path = root.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        path.push(component.as_os_str());
        if snapshot.contains_key(&path) {
            break;
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
        };
        if metadata.is_dir() && components.peek().is_some() {
            continue;
        }
        if let Some(digest) = hash_entry(&path, &metadata)? {
            snapshot.insert(path, digest);
        }
        break;
    }
    Ok(())
}

// Publication receipts depend on the original walk and raw file digests.
fn publication_snapshot(root: &Path) -> Result<Snapshot> {
    fn content_digest(path: &Path) -> Result<FileHash> {
        Ok(sha256_digest(&fs::read(path)?))
    }

    let mut snapshot = HashMap::new();
    for entry in WalkDir::new(root).into_iter().filter_entry(|entry| {
        !entry.path().components().any(|component| match component {
            Component::Normal(name) => EXCLUDED_DIRS.contains(&name.to_str().unwrap_or("")),
            _ => false,
        })
    }) {
        let entry = entry.map_err(|e| io::Error::other(e.to_string()))?;
        if entry.file_type().is_file() {
            snapshot.insert(entry.path().to_path_buf(), content_digest(entry.path())?);
        }
    }

    // Supplement pruned directories with tracked files, best effort as before.
    if let Ok(output) = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "--cached", "-z", "--", "."])
        .output()
        && output.status.success()
    {
        for name in output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
        {
            #[cfg(unix)]
            let name = {
                use std::os::unix::ffi::OsStrExt as _;
                std::ffi::OsStr::from_bytes(name)
            };
            #[cfg(not(unix))]
            let name = std::ffi::OsString::from(String::from_utf8_lossy(name).into_owned());
            let path = root.join(name);
            if path.components().any(|c| c.as_os_str() == ".git") {
                continue;
            }
            if path.is_file() && !snapshot.contains_key(&path) {
                let digest = content_digest(&path)?;
                snapshot.insert(path, digest);
            }
        }
    }
    Ok(snapshot)
}

pub(crate) fn fingerprint(root: &Path) -> Result<String> {
    let mut files: Vec<_> = publication_snapshot(root)?.into_iter().collect();
    files.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    let mut hash = Sha256::new();
    for (path, digest) in files {
        let path_bytes = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .as_os_str()
            .as_encoded_bytes();
        hash.update((path_bytes.len() as u64).to_le_bytes());
        hash.update(path_bytes);
        hash.update(digest);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            hash.update(
                fs::symlink_metadata(&path)?
                    .permissions()
                    .mode()
                    .to_le_bytes(),
            );
        }
    }
    Ok(crate::http_download::hex_digest(&hash.finalize()))
}

/// Hash entry kind, symlink target bytes or regular-file contents, and Unix
/// regular-file executable bits, without reading symlink referents.
fn hash_entry(path: &Path, metadata: &Metadata) -> Result<Option<FileHash>> {
    let mut hash = Sha256::new();
    if metadata.is_symlink() {
        hash.update(b"symlink\0");
        hash.update(fs::read_link(path)?.as_os_str().as_encoded_bytes());
    } else if metadata.is_file() {
        hash.update(b"file\0");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            hash.update((metadata.permissions().mode() & 0o111).to_le_bytes());
        }
        hash.update(fs::read(path)?);
    } else {
        return Ok(None);
    }
    Ok(Some(hash.finalize().into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn setup_test_dir() -> TempDir {
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(dir.path().join("file1.txt"), "content1")
            .unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(dir.path().join("file2.txt"), "content2")
            .unwrap_or_else(|e| panic!("{e:?}"));
        dir
    }

    fn git(root: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn test_snapshot_captures_files() {
        let dir = setup_test_dir();
        let snapshot = take_current_snapshot(dir.path()).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(snapshot.len(), 2);
    }

    #[test]
    fn test_excluded_dirs() {
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::create_dir(dir.path().join(".git")).unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(dir.path().join(".git/config"), "git config")
            .unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(dir.path().join("main.rs"), "fn main() {}")
            .unwrap_or_else(|e| panic!("{e:?}"));

        let snapshot = take_current_snapshot(dir.path()).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(snapshot.len(), 1);
    }

    #[test]
    fn test_no_changes_detected() {
        let dir = setup_test_dir();
        let mut tracker = FileTracker::with_root(dir.path().to_path_buf());
        tracker
            .take_snapshot("step1")
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            !tracker
                .has_files_changed("step1")
                .unwrap_or_else(|e| panic!("{e:?}"))
        );
    }

    #[test]
    fn test_file_modification_detected() {
        let dir = setup_test_dir();
        let mut tracker = FileTracker::with_root(dir.path().to_path_buf());
        tracker
            .take_snapshot("step1")
            .unwrap_or_else(|e| panic!("{e:?}"));

        std::fs::write(dir.path().join("file1.txt"), "modified content")
            .unwrap_or_else(|e| panic!("{e:?}"));

        assert!(
            tracker
                .has_files_changed("step1")
                .unwrap_or_else(|e| panic!("{e:?}"))
        );
    }

    #[test]
    fn test_file_addition_detected() {
        let dir = setup_test_dir();
        let mut tracker = FileTracker::with_root(dir.path().to_path_buf());
        tracker
            .take_snapshot("step1")
            .unwrap_or_else(|e| panic!("{e:?}"));

        std::fs::write(dir.path().join("new_file.txt"), "new content")
            .unwrap_or_else(|e| panic!("{e:?}"));

        assert!(
            tracker
                .has_files_changed("step1")
                .unwrap_or_else(|e| panic!("{e:?}"))
        );
    }

    #[test]
    fn test_file_deletion_detected() {
        let dir = setup_test_dir();
        let mut tracker = FileTracker::with_root(dir.path().to_path_buf());
        tracker
            .take_snapshot("step1")
            .unwrap_or_else(|e| panic!("{e:?}"));

        std::fs::remove_file(dir.path().join("file1.txt")).unwrap_or_else(|e| panic!("{e:?}"));

        assert!(
            tracker
                .has_files_changed("step1")
                .unwrap_or_else(|e| panic!("{e:?}"))
        );
    }

    #[test]
    fn test_rename_detected_when_snapshot_size_is_unchanged() {
        let dir = setup_test_dir();
        let mut tracker = FileTracker::with_root(dir.path().to_path_buf());
        tracker
            .take_snapshot("step1")
            .unwrap_or_else(|e| panic!("{e:?}"));
        fs::rename(dir.path().join("file1.txt"), dir.path().join("renamed.txt"))
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            tracker
                .has_files_changed("step1")
                .unwrap_or_else(|e| panic!("{e:?}"))
        );
    }

    #[test]
    fn test_snapshots_roundtrip_via_restore() {
        // Given: a tracker with a snapshot taken for one step
        let dir = setup_test_dir();
        let mut tracker = FileTracker::with_root(dir.path().to_path_buf());
        tracker
            .take_snapshot("step1")
            .unwrap_or_else(|e| panic!("{e:?}"));

        // When: the snapshots are exported and files change, then a *new*
        // tracker restores the exported snapshots
        let exported = tracker.snapshots();
        std::fs::write(dir.path().join("file1.txt"), "modified content")
            .unwrap_or_else(|e| panic!("{e:?}"));
        let mut restored_tracker = FileTracker::with_root(dir.path().to_path_buf());
        restored_tracker.restore_snapshots(exported);

        // Then: the restored tracker detects the change against the original snapshot
        assert!(
            restored_tracker
                .has_files_changed("step1")
                .unwrap_or_else(|e| panic!("{e:?}")),
            "restored snapshot should still reflect pre-modification state"
        );
    }

    #[test]
    fn test_snapshots_empty_by_default() {
        // Given: a fresh tracker with no snapshots taken
        let tracker = FileTracker::new();
        // Then: snapshots() returns an empty map
        assert!(tracker.snapshots().is_empty());
    }

    #[test]
    fn test_no_snapshot_returns_false() {
        let tracker = FileTracker::new();
        assert!(
            !tracker
                .has_files_changed("nonexistent")
                .unwrap_or_else(|e| panic!("{e:?}"))
        );
    }

    #[test]
    fn test_excluded_dirs_target() {
        // Given: directory containing a file inside `target/`
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::create_dir(dir.path().join("target")).unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(dir.path().join("target/app.out"), "binary")
            .unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(dir.path().join("main.rs"), "fn main() {}")
            .unwrap_or_else(|e| panic!("{e:?}"));

        // When: snapshot taken
        let snapshot = take_current_snapshot(dir.path()).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: only main.rs is captured; target/ is excluded
        assert_eq!(snapshot.len(), 1, "target/ should be excluded");
        let paths: Vec<_> = snapshot.keys().collect();
        assert!(
            paths[0].ends_with("main.rs"),
            "expected main.rs, got: {:?}",
            paths[0]
        );
    }

    #[test]
    fn test_excluded_dirs_node_modules() {
        // Given: directory containing a file inside `node_modules/`
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::create_dir(dir.path().join("node_modules")).unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(dir.path().join("node_modules/lib.js"), "module.exports={}")
            .unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(dir.path().join("index.js"), "console.log('hi')")
            .unwrap_or_else(|e| panic!("{e:?}"));

        // When: snapshot taken
        let snapshot = take_current_snapshot(dir.path()).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: only index.js is captured; node_modules/ is excluded
        assert_eq!(snapshot.len(), 1, "node_modules/ should be excluded");
        let paths: Vec<_> = snapshot.keys().collect();
        assert!(
            paths[0].ends_with("index.js"),
            "expected index.js, got: {:?}",
            paths[0]
        );
    }

    #[test]
    fn tracked_generated_file_is_captured_and_untracked_neighbor_is_ignored() {
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let root = dir.path();
        git(root, &["init", "--quiet"]);
        fs::create_dir(root.join("target")).unwrap_or_else(|e| panic!("{e:?}"));
        fs::write(root.join("target/tracked"), "before").unwrap_or_else(|e| panic!("{e:?}"));
        fs::write(root.join("target/untracked"), "before").unwrap_or_else(|e| panic!("{e:?}"));
        git(root, &["add", "-f", "--", "target/tracked"]);

        let before = take_current_snapshot(root).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(before.len(), 1);
        assert!(before.contains_key(&root.join("target/tracked")));
        fs::write(root.join("target/untracked"), "after").unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            before,
            take_current_snapshot(root).unwrap_or_else(|e| panic!("{e:?}"))
        );

        fs::remove_file(root.join("target/tracked")).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            take_current_snapshot(root)
                .unwrap_or_else(|e| panic!("{e:?}"))
                .is_empty()
        );
    }

    #[test]
    fn corrupt_git_index_is_not_a_walk_only_snapshot() {
        let dir = setup_test_dir();
        let root = dir.path();
        git(root, &["init", "--quiet"]);
        assert!(take_current_snapshot(root).is_ok());
        fs::write(root.join(".git/index"), b"this is not a valid Git index\n")
            .unwrap_or_else(|e| panic!("{e:?}"));
        let result = take_current_snapshot(root);
        assert!(
            result.is_err_and(|error| error.to_string().contains("git ls-files")),
            "expected an enumeration error"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_capture_kind_and_target_without_reading_referents() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let outside = setup_test_dir();
        let root = dir.path();
        let link = root.join("entry");
        symlink(outside.path(), &link).unwrap_or_else(|e| panic!("{e:?}"));
        let before = take_current_snapshot(root).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(before.len(), 1);
        assert!(before.contains_key(&link));

        fs::write(outside.path().join("file1.txt"), "changed").unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            before,
            take_current_snapshot(root).unwrap_or_else(|e| panic!("{e:?}"))
        );

        fs::remove_file(&link).unwrap_or_else(|e| panic!("{e:?}"));
        symlink("missing", &link).unwrap_or_else(|e| panic!("{e:?}"));
        let dangling = take_current_snapshot(root).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(dangling.len(), 1);
        assert_ne!(before, dangling);

        fs::remove_file(&link).unwrap_or_else(|e| panic!("{e:?}"));
        fs::write(&link, "missing").unwrap_or_else(|e| panic!("{e:?}"));
        assert_ne!(
            dangling,
            take_current_snapshot(root).unwrap_or_else(|e| panic!("{e:?}"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn tracked_symlink_and_symlink_ancestor_are_not_followed() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let outside = setup_test_dir();
        let root = dir.path();
        git(root, &["init", "--quiet"]);
        let generated = root.join("target");
        fs::create_dir(&generated).unwrap_or_else(|e| panic!("{e:?}"));
        let link = generated.join("file1.txt");
        symlink("missing", &link).unwrap_or_else(|e| panic!("{e:?}"));
        git(root, &["add", "-f", "--", "target/file1.txt"]);
        let before = take_current_snapshot(root).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(before.len(), 1);
        assert!(before.contains_key(&link));

        fs::remove_dir_all(&generated).unwrap_or_else(|e| panic!("{e:?}"));
        symlink(outside.path(), &generated).unwrap_or_else(|e| panic!("{e:?}"));
        let after = take_current_snapshot(root).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(after.len(), 1);
        assert!(after.contains_key(&generated));
    }

    #[cfg(unix)]
    #[test]
    fn executable_bit_changes_are_visible_to_tracker_and_fingerprint() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = setup_test_dir();
        let root = dir.path();
        let file = root.join("file1.txt");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644))
            .unwrap_or_else(|e| panic!("{e:?}"));
        let mut tracker = FileTracker::with_root(root.to_path_buf());
        tracker
            .take_snapshot("step")
            .unwrap_or_else(|e| panic!("{e:?}"));
        let before = fingerprint(root).unwrap_or_else(|e| panic!("{e:?}"));

        fs::set_permissions(&file, fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            tracker
                .has_files_changed("step")
                .unwrap_or_else(|e| panic!("{e:?}"))
        );
        assert_ne!(
            before,
            fingerprint(root).unwrap_or_else(|e| panic!("{e:?}"))
        );
    }
}
