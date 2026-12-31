//! Walks a guest tree object by object through `cat-file`, with caps on entries, depth, path bytes,
//! object sizes, and symbolic links. Every visited entry counts, including empty subtrees, so
//! repeated or empty subtrees cannot make the walk run unbounded.

use super::names;
use super::resolve::{self, Link, Node};
use crate::error::{CruiseError, Result};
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
const MAX_SYMLINK_TOTAL_BYTES: u64 = 8 << 20;

fn invalid(message: &str) -> CruiseError {
    CruiseError::Other(format!("microVM pack: {message}"))
}

#[derive(Clone, Copy)]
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

/// Check the guest `tree` against the path, link, and size rules. An entry whose path, mode and
/// object id all match `base` is unchanged, so it is exempt. Objects are read from `quarantine`.
pub(super) fn check_tree(quarantine: &Path, tree: &str, base: &str) -> Result<()> {
    let mut content = ObjectReader::open(quarantine, ObjectMode::Content, GUEST_LIMITS)?;
    let base_leaves = walk(&mut content, base)?;
    let leaves = walk(&mut content, tree)?;
    let base_entries: HashMap<&str, (&str, &str)> = base_leaves
        .iter()
        .map(|leaf| (leaf.path.as_str(), (leaf.mode.as_str(), leaf.oid.as_str())))
        .collect();
    let unchanged = |leaf: &Leaf| {
        base_entries.get(leaf.path.as_str()) == Some(&(leaf.mode.as_str(), leaf.oid.as_str()))
    };
    let mut headers = ObjectReader::open(quarantine, ObjectMode::Header, GUEST_LIMITS)?;
    check_leaves(&mut headers, &mut content, &leaves, &unchanged)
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

fn check_leaves(
    headers: &mut ObjectReader,
    content: &mut ObjectReader,
    leaves: &[Leaf],
    unchanged: &dyn Fn(&Leaf) -> bool,
) -> Result<()> {
    check_collisions(leaves, unchanged)?;
    let mut counts: HashMap<String, usize> = HashMap::new();
    for leaf in leaves {
        *counts.entry(names::fold_path(&leaf.path)).or_insert(0) += 1;
    }

    // Every entry, changed or not, becomes a node. Unchanged links are read too, because a
    // changed entry can change where they resolve.
    let mut nodes: BTreeMap<String, Node> = BTreeMap::new();
    let mut links: Vec<Link> = Vec::new();
    let mut blob_bytes = 0u64;
    let mut link_count = 0usize;
    let mut link_bytes = 0u64;
    for leaf in leaves {
        let key = names::fold_path(&leaf.path);
        let changed = !unchanged(leaf);
        if changed {
            names::check_path(&leaf.path)?;
        }
        let node = if counts[&key] > 1 {
            Node::Ambiguous
        } else {
            match leaf.kind {
                Kind::File => Node::Plain,
                Kind::Gitlink => Node::Gitlink,
                Kind::Symlink => Node::Link(links.len()),
            }
        };
        match leaf.kind {
            Kind::Gitlink => {
                if changed {
                    return Err(invalid("submodules are not supported"));
                }
            }
            Kind::File => {
                if changed {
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
            Kind::Symlink => {
                link_count += 1;
                if link_count > MAX_SYMLINKS {
                    return Err(invalid("guest tree has too many symbolic links"));
                }
                if changed {
                    names::check_gitmodules_not_symlink(&leaf.path)?;
                }
                let (kind, target) = content.object(&leaf.oid, names::MAX_SYMLINK_TARGET_BYTES)?;
                if kind != "blob" {
                    return Err(invalid("guest tree entry is not a blob"));
                }
                link_bytes += target.len() as u64;
                if link_bytes > MAX_SYMLINK_TOTAL_BYTES {
                    return Err(invalid("symbolic links exceed the total target size limit"));
                }
                if changed {
                    names::check_target(&target)?;
                }
                links.push(Link {
                    key: key.clone(),
                    parent: names::parent_folded(&leaf.path),
                    target,
                    changed,
                });
            }
        }
        nodes.insert(key, node);
    }
    resolve::check(&nodes, &links)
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
