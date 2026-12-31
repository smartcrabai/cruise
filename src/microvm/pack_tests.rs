//! Unit tests for the name, symbolic-link, and pack-header rules of guest packs.

use super::names;
use super::scan;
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

fn links(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|path| names::fold_path(path)).collect()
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
fn symlink_targets_stay_inside_and_climb_only_first() {
    let none = BTreeSet::new();
    assert!(names::check_symlink("dir/link", b"../a.txt", &none).is_ok());
    assert!(names::check_symlink("link", b"./a/b", &none).is_ok());
    assert!(names::check_symlink("a/b/L", b"../..", &none).is_ok());
    assert!(message(names::check_symlink("link", b"/etc/passwd", &none)).contains("outside"));
    assert!(message(names::check_symlink("link", b"C:/x", &none)).contains("outside"));
    assert!(message(names::check_symlink("link", b"../x", &none)).contains("outside"));
    assert!(message(names::check_symlink("a/link", b"../../x", &none)).contains("outside"));
    assert!(message(names::check_symlink("d/link", b"x/../y", &none)).contains("must lead"));
    assert!(message(names::check_symlink("d/x", b".git/config", &none)).contains(".git paths"));
    assert!(message(names::check_symlink("d/x", b"..\\x", &none)).contains("disallowed"));
}

#[test]
fn symlink_passing_through_an_unchanged_link_is_refused_even_by_case_alias() {
    // `a/b/L` is an unchanged base link; `l` names the same entry on a case-insensitive host.
    let set = links(&["a/b/L"]);
    assert!(
        message(names::check_symlink("a/b/evil", b"l/../outside", &set)).contains("passes through")
    );
    assert!(message(names::check_symlink("a/b/evil", b"l/x", &set)).contains("passes through"));
    assert!(
        message(names::check_symlink("a/b/evil", b"../b/L/x", &set)).contains("passes through")
    );
}

#[test]
fn chains_of_new_links_are_allowed_and_leading_dots_are_the_only_climb() {
    let none = BTreeSet::new();
    assert!(names::check_symlink("libx.so", b"libx.so.1", &none).is_ok());
    assert!(names::check_symlink("latest", b"skills/foo", &none).is_ok());
    assert!(
        message(names::check_symlink("a/b/evil", b"l/../outside", &none)).contains("must lead")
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
