//! Unit tests for the name, symbolic-link, and pack-header rules of guest packs.

use super::names;
use super::resolve::{self, Link, Node};
use super::scan;
use flate2::Compression;
use flate2::write::ZlibEncoder;
use std::collections::BTreeMap;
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
fn check_path_refuses_names_that_hide_or_spoof_text() {
    assert!(message(names::check_path("a\u{1b}[2Kb.txt")).contains("control or bidirectional"));
    assert!(message(names::check_path("a\u{202e}txt.exe")).contains("control or bidirectional"));
    assert!(message(names::check_path("x::$DATA")).contains("':'"));
    assert!(message(names::check_path("dir\\file")).contains("path is not allowed"));
    assert!(message(names::check_path("dir/../x")).contains("path is not allowed"));
    assert!(message(names::check_path("a/.git\u{202a}/config")).contains(".git paths"));
    assert!(names::check_path("ok/fine.txt").is_ok());
}

/// Build a node map and link list from `(path, target, changed)` triples. Paths are folded.
fn graph(entries: &[(&str, &str, bool)]) -> (BTreeMap<String, Node>, Vec<Link>) {
    let mut nodes = BTreeMap::new();
    let mut links = Vec::new();
    for (path, target, changed) in entries {
        let key = names::fold_path(path);
        nodes.insert(key.clone(), Node::Link(links.len()));
        links.push(Link {
            key,
            parent: names::parent_folded(path),
            target: target.as_bytes().to_vec(),
            changed: *changed,
        });
    }
    (nodes, links)
}

#[test]
fn chains_of_new_links_resolve_inside_the_tree() {
    let (nodes, links) = graph(&[
        ("skills", ".agents/skills", true),
        ("latest", "skills/foo", true),
        ("libx.so", "libx.so.1", true),
        ("libx.so.1", "libx.so.1.2", true),
    ]);
    assert!(resolve::check(&nodes, &links).is_ok());
}

#[test]
fn a_changed_link_that_resolves_outside_is_refused() {
    let (nodes, links) = graph(&[("a", ".", true), ("up", "a/../b", false)]);
    // `up` is unchanged but resolves through the changed `a`, so it is judged and escapes.
    let error = message(resolve::check(&nodes, &links));
    assert!(error.contains("points outside"), "{error}");
}

#[test]
fn a_new_link_through_an_unchanged_link_is_refused() {
    let (nodes, links) = graph(&[("ext", "../../etc", false), ("n", "ext/passwd", true)]);
    let error = message(resolve::check(&nodes, &links));
    assert!(error.contains("unchanged link or submodule"), "{error}");
}

#[test]
fn a_chain_through_changed_links_into_dot_git_is_refused() {
    let (nodes, links) = graph(&[("d", ".", true), ("n", "d/.git/config", true)]);
    let error = message(resolve::check(&nodes, &links));
    assert!(error.contains(".git paths"), "{error}");
}

#[test]
fn a_self_referencing_changed_link_is_refused_as_too_long() {
    let (nodes, links) = graph(&[("x", "x", true)]);
    let error = message(resolve::check(&nodes, &links));
    assert!(error.contains("too long"), "{error}");
}

#[test]
fn an_unchanged_link_resolving_through_no_change_is_not_judged() {
    let (nodes, links) = graph(&[("abs", "/etc/passwd", false), ("up", "a/../b", false)]);
    assert!(resolve::check(&nodes, &links).is_ok());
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
