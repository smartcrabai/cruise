//! Name rules for new guest entries. One folding function serves every comparison, so `.git`,
//! `.github` and their 8.3 short names are matched the same way everywhere. Symbolic links are not
//! analysed here: they must equal the base set exactly (see `walk`).

use crate::e2e_guard::{CI_FILES, CI_PREFIXES};
use crate::error::{CruiseError, PackRefusal, Result};
use std::collections::BTreeSet;

pub(super) const MAX_PATH_BYTES: usize = 4096;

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

/// Whether `folded` is the CI name `stem` or its 8.3 short name: up to six characters of the name
/// without its leading dot, `~N`, and up to three characters of the extension.
fn is_ci_name(folded: &str, stem: &str) -> bool {
    if folded.eq_ignore_ascii_case(stem) {
        return true;
    }
    let visible = stem.trim_start_matches('.');
    let (base, extension) = visible.rsplit_once('.').unwrap_or((visible, ""));
    let base = &base[..base.len().min(6)];
    let extension = &extension[..extension.len().min(3)];
    let (name, folded_extension) = folded.rsplit_once('.').unwrap_or((folded, ""));
    folded_extension == extension
        && name.rsplit_once('~').is_some_and(|(prefix, digits)| {
            prefix.eq_ignore_ascii_case(base)
                && !digits.is_empty()
                && digits.bytes().all(|byte| byte.is_ascii_digit())
        })
}

/// Whether a path is CI configuration that its forge or CI service may run. Like `.github`, it
/// counts in every directory, because a root configuration can include one from a subdirectory.
pub(super) fn is_ci_config(path: &str) -> bool {
    let folded: Vec<String> = path.split('/').map(fold).collect();
    (0..folded.len()).any(|start| {
        let tail = &folded[start..];
        let is_file = matches!(tail, [name] if CI_FILES.iter().any(|file| is_ci_name(name, file)));
        is_file
            || CI_PREFIXES.iter().any(|prefix| {
                let mut names = tail.iter();
                prefix
                    .split_terminator('/')
                    .all(|stem| names.next().is_some_and(|name| is_ci_name(name, stem)))
                    && names.next().is_some()
            })
    })
}

/// Path of a new tree entry. Rejects names that a checkout could resolve to `.git`, names that
/// fold to nothing, and names that do not display or compare the same everywhere.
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
        if fold(component).is_empty() {
            return Err(PackRefusal::EmptyName(path.to_string()).into());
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

/// Folded form of a whole path, for case-insensitive comparisons.
pub(super) fn fold_path(path: &str) -> String {
    path.split('/').map(fold).collect::<Vec<_>>().join("/")
}

/// Whether a component has an 8.3 short-name form, such as `EXTERN~1`.
fn has_short_name_form(component: &str) -> bool {
    component
        .match_indices('~')
        .any(|(index, _)| component[index + 1..].starts_with(|c: char| c.is_ascii_digit()))
}

/// Whether a root-level name is `.gitmodules` or one of its fold or 8.3 aliases.
pub(super) fn is_gitmodules(name: &str) -> bool {
    let folded = fold(name);
    is_name(&folded, ".gitmodules")
        || folded
            .strip_prefix("gitmod~")
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Refuse a new entry whose folded path, or any folded prefix of it, equals a base symbolic link.
/// While the base has any link or submodule, new non-ASCII names and `~N` short-name forms are
/// refused too, because they can alias a link without folding to it. No Unicode normalisation or
/// full case folding is attempted.
pub(super) fn check_against_links(
    path: &str,
    base_links: &BTreeSet<String>,
    base_has_links: bool,
) -> Result<()> {
    let mut folded: Vec<String> = Vec::new();
    let mut exact = String::new();
    for component in path.split('/') {
        if base_has_links {
            if !component.is_ascii() {
                return Err(PackRefusal::NonAsciiName(path.to_string()).into());
            }
            if has_short_name_form(component) {
                return Err(PackRefusal::ShortNameAlias(path.to_string()).into());
            }
        }
        folded.push(fold(component));
        if !exact.is_empty() {
            exact.push('/');
        }
        exact.push_str(component);
        if base_links.contains(&folded.join("/")) {
            return Err(PackRefusal::CollidesWithLink(exact).into());
        }
    }
    Ok(())
}
