//! Walks a guest tree object by object through `cat-file`, with caps on entries, depth, path bytes,
//! object sizes, and symbolic link count. Every visited entry counts, including empty subtrees, so
//! repeated or empty subtrees cannot make the walk run unbounded.

use super::names;
use crate::error::{CruiseError, PackRefusal, Result};
use crate::trusted_git::{GUEST_LIMITS, ObjectMode, ObjectReader};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::Path;

const MAX_ENTRIES: usize = 200_000;
const MAX_DEPTH: usize = 128;
const MAX_TOTAL_PATH_BYTES: usize = 16 << 20;
const MAX_TREE_OBJECT_BYTES: u64 = 16 << 20;
const MAX_BLOB_BYTES: u64 = 256 << 20;
const MAX_TOTAL_BLOB_BYTES: u64 = 1 << 30;
const MAX_SYMLINKS: usize = 50_000;

fn invalid(message: &str) -> CruiseError {
    CruiseError::Other(format!("microVM pack: {message}"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Symlink,
    Gitlink,
}

struct Leaf {
    path: String,
    kind: Kind,
    mode: String,
    oid: String,
}

/// Check the guest `tree` against `base`.
///
/// Symbolic links and gitlinks must equal the base set exactly: none added, changed, removed or
/// moved. Every other entry that is not in the base (same path, mode and object id) is checked
/// for its name, for collisions with base links, and for blob size.
///
/// Limitation: link targets are never analysed. Because links are frozen to the base set, a new
/// link is refused outright, and the targets are exactly those the base committed.
pub(super) fn check_tree(quarantine: &Path, tree: &str, base: &str) -> Result<()> {
    let mut content = ObjectReader::open(quarantine, ObjectMode::Content, GUEST_LIMITS)?;
    let base_leaves = walk(&mut content, base)?;
    let leaves = walk(&mut content, tree)?;
    let links = leaves
        .iter()
        .filter(|leaf| leaf.kind == Kind::Symlink)
        .count();
    if links > MAX_SYMLINKS {
        return Err(invalid("guest tree has too many symbolic links"));
    }
    exact_set(&base_leaves, &leaves, Kind::Symlink).map_err(PackRefusal::SymlinkSet)?;
    exact_set(&base_leaves, &leaves, Kind::Gitlink).map_err(PackRefusal::GitlinkSet)?;
    differing(&base_leaves, &leaves, |leaf| {
        !leaf.path.contains('/') && names::is_gitmodules(&leaf.path)
    })
    .map_err(PackRefusal::GitmodulesChanged)?;

    let base_entries: HashMap<&str, (&str, &str)> = base_leaves
        .iter()
        .map(|leaf| (leaf.path.as_str(), (leaf.mode.as_str(), leaf.oid.as_str())))
        .collect();
    let unchanged = |leaf: &Leaf| {
        base_entries.get(leaf.path.as_str()) == Some(&(leaf.mode.as_str(), leaf.oid.as_str()))
    };
    let mut headers = ObjectReader::open(quarantine, ObjectMode::Header, GUEST_LIMITS)?;
    check_new_entries(&mut headers, &base_leaves, &leaves, &unchanged)
}

/// Paths whose entry of `kind` differs between `base` and `export`, sorted. Empty when they match.
fn exact_set(base: &[Leaf], export: &[Leaf], kind: Kind) -> std::result::Result<(), Vec<String>> {
    differing(base, export, |leaf| leaf.kind == kind)
}

/// Paths selected by `select` whose (path, object id) differs between `base` and `export`, sorted.
/// Empty when they match. Covers added, changed, removed and moved entries.
fn differing(
    base: &[Leaf],
    export: &[Leaf],
    select: impl Fn(&Leaf) -> bool,
) -> std::result::Result<(), Vec<String>> {
    let entries = |leaves: &[Leaf]| -> BTreeMap<String, String> {
        leaves
            .iter()
            .filter(|leaf| select(leaf))
            .map(|leaf| (leaf.path.clone(), leaf.oid.clone()))
            .collect()
    };
    let before = entries(base);
    let after = entries(export);
    let mut differing: BTreeSet<String> = BTreeSet::new();
    for (path, oid) in &before {
        if after.get(path) != Some(oid) {
            differing.insert(path.clone());
        }
    }
    differing.extend(
        after
            .keys()
            .filter(|path| !before.contains_key(*path))
            .cloned(),
    );
    if differing.is_empty() {
        Ok(())
    } else {
        Err(differing.into_iter().collect())
    }
}

fn walk(objects: &mut ObjectReader, root: &str) -> Result<Vec<Leaf>> {
    let hash_len = root.len() / 2;
    let mut leaves = Vec::new();
    let mut entries = 0usize;
    let mut path_bytes = 0usize;
    let mut pending = vec![(root.to_string(), String::new(), 0usize)];
    while let Some((oid, prefix, depth)) = pending.pop() {
        let (kind, body) = objects.object(&oid, MAX_TREE_OBJECT_BYTES)?;
        if kind != "tree" {
            return Err(invalid("guest tree id does not name a tree"));
        }
        let mut rest = body.as_slice();
        while !rest.is_empty() {
            let space = rest
                .iter()
                .position(|byte| *byte == b' ')
                .ok_or_else(|| invalid("guest tree entry is malformed"))?;
            let nul = rest[space..]
                .iter()
                .position(|byte| *byte == 0)
                .map(|offset| space + offset)
                .ok_or_else(|| invalid("guest tree entry is malformed"))?;
            let end = nul + 1 + hash_len;
            if end > rest.len() {
                return Err(invalid("guest tree entry is malformed"));
            }
            let mode = &rest[..space];
            let name = std::str::from_utf8(&rest[space + 1..nul])
                .map_err(|_| invalid("path is not UTF-8"))?;
            let raw = &rest[nul + 1..end];
            rest = &rest[end..];

            entries += 1;
            if entries > MAX_ENTRIES {
                return Err(invalid("guest tree exceeds the entry limit"));
            }
            let path = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            path_bytes += path.len();
            if path_bytes > MAX_TOTAL_PATH_BYTES {
                return Err(invalid("guest tree exceeds the path byte limit"));
            }
            if path.len() > names::MAX_PATH_BYTES {
                return Err(invalid("guest path exceeds the length limit"));
            }
            let child_depth = depth + 1;
            if child_depth > MAX_DEPTH {
                return Err(invalid("guest tree exceeds the depth limit"));
            }
            let oid = raw
                .iter()
                .fold(String::with_capacity(hash_len * 2), |mut text, byte| {
                    let _ = write!(text, "{byte:02x}");
                    text
                });
            if matches!(mode, b"40000" | b"040000") {
                pending.push((oid, path, child_depth));
                continue;
            }
            let kind = match mode {
                b"100644" | b"100664" | b"100755" => Kind::File,
                b"120000" => Kind::Symlink,
                b"160000" => Kind::Gitlink,
                _ => return Err(invalid("guest tree entry mode is not allowed")),
            };
            leaves.push(Leaf {
                path,
                kind,
                mode: String::from_utf8_lossy(mode).into_owned(),
                oid,
            });
        }
    }
    Ok(leaves)
}

/// Name, collision and size checks for entries that are not in the base. Links and gitlinks were
/// already compared exactly, so only files remain to size-check.
fn check_new_entries(
    headers: &mut ObjectReader,
    base: &[Leaf],
    leaves: &[Leaf],
    unchanged: &dyn Fn(&Leaf) -> bool,
) -> Result<()> {
    let base_links: BTreeSet<String> = base
        .iter()
        .filter(|leaf| leaf.kind == Kind::Symlink)
        .map(|leaf| names::fold_path(&leaf.path))
        .collect();
    let base_has_links = base
        .iter()
        .any(|leaf| matches!(leaf.kind, Kind::Symlink | Kind::Gitlink));
    let mut blob_bytes = 0u64;
    for leaf in leaves.iter().filter(|leaf| !unchanged(leaf)) {
        names::check_path(&leaf.path)?;
        names::check_against_links(&leaf.path, &base_links, base_has_links)?;
        if leaf.kind == Kind::File {
            let (kind, size) = headers.header(&leaf.oid)?;
            if kind != "blob" {
                return Err(invalid("guest tree entry is not a blob"));
            }
            if size > MAX_BLOB_BYTES {
                return Err(invalid("guest blob exceeds the size limit"));
            }
            blob_bytes += size;
            if blob_bytes > MAX_TOTAL_BLOB_BYTES {
                return Err(invalid("guest blobs exceed the total size limit"));
            }
        }
    }
    check_collisions(leaves, unchanged)?;
    Ok(())
}

/// Case-insensitive collisions over the whole tree. A pair counts only when a new entry takes
/// part, so unchanged base entries that collide among themselves are left alone.
fn check_collisions(leaves: &[Leaf], unchanged: &dyn Fn(&Leaf) -> bool) -> Result<()> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    for leaf in leaves {
        let folded = names::fold_path(&leaf.path);
        dirs.extend(prefixes(&folded));
        *counts.entry(folded).or_insert(0) += 1;
    }
    for leaf in leaves.iter().filter(|leaf| !unchanged(leaf)) {
        let folded = names::fold_path(&leaf.path);
        let collides = counts.get(&folded).is_some_and(|count| *count > 1)
            || dirs.contains(&folded)
            || prefixes(&folded).any(|prefix| counts.contains_key(&prefix));
        if collides {
            return Err(invalid("guest entries collide case-insensitively"));
        }
    }
    Ok(())
}

/// Every proper directory prefix of a folded path.
fn prefixes(folded: &str) -> impl Iterator<Item = String> + '_ {
    let parts: Vec<&str> = folded.split('/').collect();
    (1..parts.len()).map(move |end| parts[..end].join("/"))
}
