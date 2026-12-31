//! Name and symbolic-link rules for guest trees. One folding function serves every comparison, so
//! `.git`, `.github` and their 8.3 short names are matched the same way everywhere.

use crate::error::{CruiseError, Result};
use std::collections::BTreeSet;

pub(super) const MAX_PATH_BYTES: usize = 4096;
pub(super) const MAX_SYMLINK_TARGET_BYTES: u64 = 4096;
const MAX_SYMLINK_COMPONENTS: usize = 64;

fn invalid(message: &str) -> CruiseError {
    CruiseError::Other(format!("microVM pack: {message}"))
}

/// Code points that HFS+ and NTFS comparisons skip.
fn ignorable(character: char) -> bool {
    matches!(
        character,
        '\u{00ad}'
            | '\u{200c}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{206a}'..='\u{206f}'
            | '\u{feff}'
    )
}

/// Control characters and bidirectional overrides that could hide text when a path is shown.
fn display_unsafe(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

/// Fold one component the way the host filesystem compares names: skip ignorable code points,
/// drop trailing dots and spaces (NTFS), and lowercase.
pub(super) fn fold(component: &str) -> String {
    let visible: String = component
        .chars()
        .filter(|character| !ignorable(*character))
        .collect();
    visible.trim_end_matches(['.', ' ']).to_lowercase()
}

/// Whether `folded` is `stem` itself or its 8.3 short name, such as `git~1` or `github~2`.
fn is_name(folded: &str, stem: &str) -> bool {
    if folded == stem {
        return true;
    }
    folded
        .strip_prefix(stem.trim_start_matches('.'))
        .and_then(|rest| rest.strip_prefix('~'))
        .is_some_and(|digits| {
            !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
        })
}

pub(super) fn is_dot_git(component: &str) -> bool {
    is_name(&fold(component), ".git")
}

pub(super) fn is_github(component: &str) -> bool {
    is_name(&fold(component), ".github")
}

fn is_gitmodules(component: &str) -> bool {
    fold(component) == ".gitmodules"
}

/// Path of a tree entry. Rejects names that a checkout could resolve to `.git`, and names that
/// do not display or compare the same everywhere.
pub(super) fn check_path(path: &str) -> Result<()> {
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
    if path.chars().any(display_unsafe) {
        return Err(invalid("path contains control or bidirectional characters"));
    }
    // Excludes NTFS alternate streams such as `name::$DATA` and drive-relative forms.
    if path.contains(':') {
        return Err(invalid("path contains ':'"));
    }
    Ok(())
}

pub(super) fn check_gitmodules_not_symlink(path: &str) -> Result<()> {
    let name = path.rsplit('/').next().unwrap_or(path);
    if is_gitmodules(name) {
        return Err(invalid("symbolic link .gitmodules is not allowed"));
    }
    Ok(())
}

/// Folded form of a whole path, for case-insensitive comparisons.
pub(super) fn fold_path(path: &str) -> String {
    path.split('/').map(fold).collect::<Vec<_>>().join("/")
}

/// Resolve a symbolic link lexically from its own directory. A target may climb with leading
/// `..` only, so it stays inside the tree. Each new link is checked on its own, so a chain of new
/// links is fine. Passing through an unchanged base link or submodule is refused, because those
/// were never checked by this import. Names compare case-insensitively.
pub(super) fn check_symlink(path: &str, target: &[u8], exempt: &BTreeSet<String>) -> Result<()> {
    let outside = || invalid("symbolic link points outside the repository");
    let target =
        std::str::from_utf8(target).map_err(|_| invalid("symbolic link target is not UTF-8"))?;
    if target.is_empty() || target.starts_with('/') || target.contains(':') {
        return Err(outside());
    }
    if target
        .chars()
        .any(|character| character == '\\' || character == '\0' || display_unsafe(character))
    {
        return Err(invalid(
            "symbolic link target contains disallowed characters",
        ));
    }
    let named = target
        .split('/')
        .filter(|component| !component.is_empty() && *component != ".")
        .count();
    if named > MAX_SYMLINK_COMPONENTS {
        return Err(invalid("symbolic link target has too many components"));
    }

    let parents: Vec<&str> = path.split('/').collect();
    let mut stack: Vec<String> = parents[..parents.len() - 1]
        .iter()
        .map(|component| fold(component))
        .collect();
    let mut seen_name = false;
    for component in target.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if seen_name {
                    return Err(invalid("symbolic link '..' must lead its target"));
                }
                if stack.pop().is_none() {
                    return Err(outside());
                }
            }
            name => {
                seen_name = true;
                if is_dot_git(name) {
                    return Err(invalid(".git paths are not allowed"));
                }
                stack.push(fold(name));
                if exempt.contains(&stack.join("/")) {
                    return Err(invalid(
                        "symbolic link passes through an unchanged link or submodule",
                    ));
                }
            }
        }
    }
    Ok(())
}
