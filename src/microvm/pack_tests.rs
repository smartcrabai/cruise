//! Unit tests for the name, symbolic-link, and pack-header rules of guest packs.

use super::names;
use super::scan;
use crate::error::PackRefusal;
use flate2::Compression;
use flate2::write::ZlibEncoder;
use std::collections::BTreeSet;
use std::io::Write as _;

fn message(result: crate::error::Result<()>) -> String {
    match result {
        Ok(()) => panic!("expected an error"),
        Err(error) => error.to_string(),
    }
}

#[test]
fn dot_git_aliases_are_matched_in_every_form() {
    for name in [
        ".git",
        ".GIT",
        ".git.",
        ".git ",
        ".g\u{200c}it",
        ".git\u{202a}",
        ".git\u{206a}",
        "GIT~1",
        "git~12",
        ".Git\u{feff}",
    ] {
        assert!(names::is_dot_git(name), "{name:?} should alias .git");
    }
    for name in ["git", ".gitignore", ".github", "gitx~", "git~", "git~a"] {
        assert!(!names::is_dot_git(name), "{name:?} should not alias .git");
    }
}

#[test]
fn github_aliases_are_matched_in_every_form() {
    for name in [
        ".github",
        ".GitHub",
        ".github.",
        ".github ",
        "GITHUB~1",
        "github~2",
        ".git\u{200c}hub",
    ] {
        assert!(names::is_github(name), "{name:?} should alias .github");
    }
    for name in ["github", ".githubx", "github~", ".github~"] {
        assert!(!names::is_github(name), "{name:?} should not alias .github");
    }
}

#[test]
fn ci_configuration_is_matched_in_every_form() {
    for prefix in crate::e2e_guard::CI_PREFIXES {
        let path = format!("{prefix}deploy.yml");
        assert!(names::is_ci_config(&path), "{path:?}");
        assert!(names::is_ci_config(&path.to_uppercase()), "{path:?}");
    }
    for path in crate::e2e_guard::CI_FILES {
        assert!(names::is_ci_config(path), "{path:?}");
        assert!(names::is_ci_config(&path.to_uppercase()), "{path:?}");
    }
    for path in [
        ".gitlab-ci.yml.",
        ".gitlab-ci.yml ",
        ".git\u{200c}lab-ci.yml",
        "GITLAB~1.YML",
        "JENKIN~1",
        "services/api/.gitlab-ci.yml",
        ".gitlab./ci /build.yml",
        "GITLAB~2/ci/build.yml",
        "CIRCLE~1/config.yml",
        "BUILDK~1/pipeline.yml",
    ] {
        assert!(names::is_ci_config(path), "{path:?}");
    }
    for path in [
        "gitlab-ci.yml",
        ".gitlab-ci.yml.md",
        ".gitlab/issue_templates/bug.md",
        ".gitlab/ci",
        ".circleci",
        "circleci/config.yml",
        "docs/Jenkinsfile.md",
        "jenkin~a",
        "gitlab~.yml",
    ] {
        assert!(!names::is_ci_config(path), "{path:?}");
    }
}

#[test]
fn check_path_refuses_names_that_hide_or_spoof_text() {
    assert!(message(names::check_path("a\u{1b}[2Kb.txt")).contains("control or bidirectional"));
    assert!(message(names::check_path("a\u{202e}txt.exe")).contains("control or bidirectional"));
    assert!(message(names::check_path("x::$DATA")).contains("':'"));
    assert!(message(names::check_path("dir\\file")).contains("path is not allowed"));
    assert!(message(names::check_path("dir/../x")).contains("path is not allowed"));
    assert!(message(names::check_path("a/.git\u{202a}/config")).contains(".git paths"));
    assert!(names::check_path("ok/fine.txt").is_ok());
}

#[test]
fn empty_folded_names_are_refused() {
    let error = message(names::check_path("dir/.../x"));
    assert!(error.contains("folds to an empty name"), "{error}");
}

#[test]
fn new_entries_colliding_with_a_base_link_are_refused_at_any_depth() {
    let links: BTreeSet<String> = ["dir/ext".to_string()].into();
    assert!(names::check_against_links("EXT/x", &links, false).is_ok());
    let error = message(names::check_against_links("DIR/Ext/y", &links, false));
    assert!(
        error.contains("collides with a base symbolic link"),
        "{error}"
    );
    assert!(error.contains("DIR/Ext"), "{error}");
    assert!(names::check_against_links("dir/ext2/y", &links, false).is_ok());
}

#[test]
fn non_ascii_new_names_are_refused_only_while_base_links_are_non_ascii() {
    let links: BTreeSet<String> = BTreeSet::new();
    assert!(names::check_against_links("caf\u{e9}", &links, false).is_ok());
    let error = message(names::check_against_links("caf\u{e9}", &links, true));
    assert!(error.contains("non-ASCII"), "{error}");
}

#[test]
fn short_name_forms_are_refused_only_while_the_base_has_links() {
    let links: BTreeSet<String> = BTreeSet::new();
    assert!(names::check_against_links("EXTERN~1/x", &links, false).is_ok());
    let error = message(names::check_against_links("EXTERN~1/x", &links, true));
    assert!(error.contains("short-name"), "{error}");
    assert!(names::check_against_links("a~b/x", &links, true).is_ok());
}

#[test]
fn gitmodules_aliases_are_recognised() {
    for name in [
        ".gitmodules",
        ".GitModules",
        ".gitmodules.",
        "GITMOD~1",
        "gitmodules~2",
    ] {
        assert!(
            names::is_gitmodules(name),
            "{name:?} should alias .gitmodules"
        );
    }
    for name in ["gitmodules", ".gitignore", "gitmod~", "gitmodules.bak"] {
        assert!(
            !names::is_gitmodules(name),
            "{name:?} should not alias .gitmodules"
        );
    }
}

#[test]
fn pack_refusal_names_the_paths() {
    let refusal = PackRefusal::SymlinkSet(vec!["up".into(), "ext".into()]);
    assert_eq!(
        refusal.to_string(),
        "symbolic links differ from the base: up, ext"
    );
}

#[test]
fn pack_scan_accepts_a_plain_pack() {
    assert!(scan::scan(&pack(&[object(3, b"hello")]), 20).is_ok());
}

#[test]
fn pack_scan_refuses_a_delta_result_above_the_limit() {
    let result = message(scan::scan(&pack(&[ref_delta(1 << 31)]), 20));
    assert!(result.contains("delta result size exceeds"), "{result}");
}

#[test]
fn pack_scan_refuses_a_declared_size_above_the_limit() {
    let result = message(scan::scan(&pack(&[object_with_size(3, 1 << 33, b"x")]), 20));
    assert!(result.contains("declares a size above"), "{result}");
}

#[test]
fn pack_scan_refuses_output_beyond_the_declared_size() {
    let result = message(scan::scan(&pack(&[object_with_size(3, 1, b"hello")]), 20));
    assert!(
        result.contains("inflates beyond its declared size"),
        "{result}"
    );
}

fn encode_header(kind: u8, size: u64) -> Vec<u8> {
    let mut byte = (kind << 4) | (size & 0x0f) as u8;
    let mut rest = size >> 4;
    let mut out = Vec::new();
    while rest != 0 {
        out.push(byte | 0x80);
        byte = (rest & 0x7f) as u8;
        rest >>= 7;
    }
    out.push(byte);
    out
}

fn zlib(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

fn object(kind: u8, content: &[u8]) -> Vec<u8> {
    object_with_size(kind, content.len() as u64, content)
}

fn object_with_size(kind: u8, size: u64, content: &[u8]) -> Vec<u8> {
    let mut out = encode_header(kind, size);
    out.extend(zlib(content));
    out
}

/// A `REF_DELTA` whose delta declares `result` bytes and carries no instructions.
fn ref_delta(result: u64) -> Vec<u8> {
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
    let mut out = encode_header(7, delta.len() as u64);
    out.extend([0u8; 20]);
    out.extend(zlib(&delta));
    out
}

fn pack(objects: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"PACK".to_vec();
    out.extend(2u32.to_be_bytes());
    out.extend(u32::try_from(objects.len()).unwrap().to_be_bytes());
    for object in objects {
        out.extend(object);
    }
    out.extend([0u8; 20]);
    out
}
