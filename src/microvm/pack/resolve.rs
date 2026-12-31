//! One resolver over the final tree. Every symbolic link is expanded component by component: a
//! component that names a link is replaced by that link's target, and `..` applies to the path
//! resolved so far. The result is the same path the checkout would reach.
//!
//! A link is judged when it changed, or when it resolves through a changed link, directly or
//! transitively. A judged link is refused if its resolution passes through an unchanged link or
//! submodule, leaves the tree, enters `.git`, or cannot be resolved. An unchanged link that
//! resolves through no change keeps its exemption, because the base already contains it.

use super::names;
use crate::error::{CruiseError, Result};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const MAX_HOPS: usize = 64;

const OUTSIDE: &str = "symbolic link points outside the repository";
const DOT_GIT: &str = ".git paths are not allowed";
const UNCHANGED: &str = "symbolic link passes through an unchanged link or submodule";
const AMBIGUOUS: &str = "symbolic link resolves to an ambiguous name";
const TOO_LONG: &str = "symbolic link chain is too long";
const NOT_UTF8: &str = "symbolic link target is not UTF-8";

/// What a folded path names in the final tree.
pub(super) enum Node {
    Plain,
    Gitlink,
    /// Several entries share one folded name, so resolution through it is refused.
    Ambiguous,
    /// Index into the links slice.
    Link(usize),
}

pub(super) struct Link {
    /// Folded full path.
    pub(super) key: String,
    /// Folded directory components above the link.
    pub(super) parent: Vec<String>,
    pub(super) target: Vec<u8>,
    pub(super) changed: bool,
}

#[derive(Default)]
struct Trace {
    /// Folded keys of every node the resolution passed through.
    traversed: BTreeSet<String>,
    violation: Option<&'static str>,
}

fn invalid(message: &str) -> CruiseError {
    CruiseError::Other(format!("microVM pack: {message}"))
}

fn join_with(dir: &[String], name: &str) -> String {
    let mut key = dir.join("/");
    if !key.is_empty() {
        key.push('/');
    }
    key.push_str(name);
    key
}

/// Resolve `target` from directory `start`, expanding every link it passes through.
fn expand(
    nodes: &BTreeMap<String, Node>,
    links: &[Link],
    start: &[String],
    target: &[u8],
) -> Trace {
    let mut trace = Trace::default();
    let Ok(text) = std::str::from_utf8(target) else {
        trace.violation = Some(NOT_UTF8);
        return trace;
    };
    if text.starts_with('/') {
        trace.violation = Some(OUTSIDE);
        return trace;
    }
    let mut dir: Vec<String> = start.to_vec();
    let mut pending: VecDeque<String> = text.split('/').map(str::to_owned).collect();
    let mut hops = 0usize;
    while let Some(component) = pending.pop_front() {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            if dir.pop().is_none() {
                trace.violation = Some(OUTSIDE);
                return trace;
            }
            continue;
        }
        if names::is_dot_git(&component) {
            trace.violation = Some(DOT_GIT);
            return trace;
        }
        let folded = names::fold(&component);
        let key = join_with(&dir, &folded);
        match nodes.get(&key) {
            None | Some(Node::Plain) => dir.push(folded),
            Some(Node::Gitlink) => {
                trace.traversed.insert(key);
                dir.push(folded);
            }
            Some(Node::Ambiguous) => {
                trace.traversed.insert(key);
                trace.violation = Some(AMBIGUOUS);
                return trace;
            }
            Some(Node::Link(index)) => {
                trace.traversed.insert(key);
                hops += 1;
                if hops > MAX_HOPS {
                    trace.violation = Some(TOO_LONG);
                    return trace;
                }
                // A link resolves relative to the directory that holds it, which is `dir` here.
                let Ok(next) = std::str::from_utf8(&links[*index].target) else {
                    trace.violation = Some(NOT_UTF8);
                    return trace;
                };
                if next.starts_with('/') {
                    trace.violation = Some(OUTSIDE);
                    return trace;
                }
                for part in next.split('/').rev() {
                    pending.push_front(part.to_owned());
                }
            }
        }
    }
    trace
}

/// Judge every changed link and every link that resolves through one. Fails on the first refusal.
pub(super) fn check(nodes: &BTreeMap<String, Node>, links: &[Link]) -> Result<()> {
    let traces: Vec<Trace> = links
        .iter()
        .map(|link| expand(nodes, links, &link.parent, &link.target))
        .collect();

    // Links judged so far: every changed link, then every link that passes through one.
    let mut judged: BTreeSet<&str> = links
        .iter()
        .filter(|link| link.changed)
        .map(|link| link.key.as_str())
        .collect();
    loop {
        let mut grew = false;
        for (link, trace) in links.iter().zip(&traces) {
            if !judged.contains(link.key.as_str())
                && trace
                    .traversed
                    .iter()
                    .any(|key| judged.contains(key.as_str()))
            {
                judged.insert(link.key.as_str());
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }

    for (link, trace) in links.iter().zip(&traces) {
        if !judged.contains(link.key.as_str()) {
            continue;
        }
        let through_unchanged = trace.traversed.iter().any(|key| match nodes.get(key) {
            Some(Node::Gitlink) => true,
            Some(Node::Link(index)) => !judged.contains(links[*index].key.as_str()),
            _ => false,
        });
        if through_unchanged {
            return Err(invalid(UNCHANGED));
        }
        if let Some(violation) = trace.violation {
            return Err(invalid(violation));
        }
    }
    Ok(())
}
