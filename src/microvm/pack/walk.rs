//! Walks a guest tree object by object through `cat-file`, with caps on entries, depth, path bytes,
//! object sizes, and symbolic links. Every visited entry counts, including empty subtrees, so
//! repeated or empty subtrees cannot make the walk run unbounded.

use super::names;
use crate::error::{CruiseError, Result};
use crate::trusted_git::{GUEST_LIMITS, ObjectMode, ObjectReader};
use std::collections::BTreeSet;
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
}

struct Leaf {
    path: String,
    kind: Kind,
    oid: String,
}

/// Check every entry of the guest `tree` against the path, link, and size rules. Objects are read
/// from `quarantine` only.
pub(super) fn check_tree(quarantine: &Path, tree: &str) -> Result<()> {
    let mut content = ObjectReader::open(quarantine, ObjectMode::Content, GUEST_LIMITS)?;
    let leaves = walk(&mut content, tree)?;
    let mut headers = ObjectReader::open(quarantine, ObjectMode::Header, GUEST_LIMITS)?;
    check_leaves(&mut headers, &mut content, &leaves)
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
            match mode {
                b"40000" | b"040000" => pending.push((oid, path, child_depth)),
                b"100644" | b"100664" | b"100755" => leaves.push(Leaf {
                    path,
                    kind: Kind::File,
                    oid,
                }),
                b"120000" => leaves.push(Leaf {
                    path,
                    kind: Kind::Symlink,
                    oid,
                }),
                b"160000" => return Err(invalid("submodules are not supported")),
                _ => return Err(invalid("guest tree entry mode is not allowed")),
            }
        }
    }
    Ok(leaves)
}

fn check_leaves(
    headers: &mut ObjectReader,
    content: &mut ObjectReader,
    leaves: &[Leaf],
) -> Result<()> {
    // Case-insensitive collisions and directory/link aliasing are refused before any link is read.
    let mut folded_leaves = BTreeSet::new();
    let mut folded_dirs = BTreeSet::new();
    let mut symlinks = BTreeSet::new();
    for leaf in leaves {
        let folded = names::fold_path(&leaf.path);
        if !folded_leaves.insert(folded.clone()) {
            return Err(invalid("guest entries collide case-insensitively"));
        }
        let parts: Vec<&str> = folded.split('/').collect();
        for end in 1..parts.len() {
            folded_dirs.insert(parts[..end].join("/"));
        }
        if matches!(leaf.kind, Kind::Symlink) {
            symlinks.insert(folded);
        }
    }
    if folded_leaves
        .iter()
        .any(|folded| folded_dirs.contains(folded))
    {
        return Err(invalid(
            "guest entry collides with a directory case-insensitively",
        ));
    }

    let mut blob_bytes = 0u64;
    let mut link_count = 0usize;
    let mut link_bytes = 0u64;
    for leaf in leaves {
        names::check_path(&leaf.path)?;
        match leaf.kind {
            Kind::File => {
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
            Kind::Symlink => {
                link_count += 1;
                if link_count > MAX_SYMLINKS {
                    return Err(invalid("guest tree has too many symbolic links"));
                }
                names::check_gitmodules_not_symlink(&leaf.path)?;
                let (kind, size) = headers.header(&leaf.oid)?;
                if kind != "blob" {
                    return Err(invalid("guest tree entry is not a blob"));
                }
                if size > names::MAX_SYMLINK_TARGET_BYTES {
                    return Err(invalid("symbolic link target exceeds the length limit"));
                }
                link_bytes += size;
                if link_bytes > MAX_SYMLINK_TOTAL_BYTES {
                    return Err(invalid("symbolic links exceed the total target size limit"));
                }
                let (_, target) = content.object(&leaf.oid, names::MAX_SYMLINK_TARGET_BYTES)?;
                names::check_symlink(&leaf.path, &target, &symlinks)?;
            }
        }
    }
    Ok(())
}
