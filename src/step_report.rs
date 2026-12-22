//! Reading the reports agents return as step output.
//!
//! A step's output is the text of the whole turn: every assistant message in
//! order, separated by blank lines (`backend::stream::TurnText`). A report may
//! therefore have narration before it and a closing remark after it, and a turn
//! that never produced the report still leaves nonempty text.

use std::path::Path;

use crate::error::Result;
use crate::trusted_git::session_artifacts_root;

const WORKLIST_HEADING: &str = "## Worklist";
const EMPTY_WORKLIST: &str = "EMPTY WORKLIST";
const NO_ACCEPTED_FINDINGS: &str = "NO ACCEPTED FINDINGS";
const SCOPE_HEADING: &str = "Baseline and Frozen Scope";
const NOTHING_TO_CUT: &[&str] = &["Lean already. Ship.", "Layout already fits. Ship."];

/// Mandatory shape of a report that later steps act on. Without the check, a
/// report that lost its content reads as "nothing to do" and the workflow
/// continues.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// One `## Worklist` section with `W<n>` items, or `EMPTY WORKLIST`.
    Worklist,
    /// Security triage: finding IDs with dispositions, or `NO ACCEPTED FINDINGS`.
    Triage,
    /// Refactor audit: a `Findings` heading, or its "nothing to cut" sentence.
    Audit,
    /// Refactor baseline: the frozen-scope heading.
    Scope,
    /// Test coverage plan: at least one `COV-<n>` or `GAP-<n>` record.
    Coverage,
}

/// Check the report `name` of the session `plan_path` belongs to. The inner
/// error is the feedback for the agent's next attempt.
///
/// # Errors
///
/// Returns an error when the plan path names no session or the report cannot be
/// read.
pub(crate) fn check(
    plan_path: &Path,
    shape: Shape,
    name: &str,
) -> Result<std::result::Result<(), String>> {
    let text = crate::artifacts::read(&session_artifacts_root(plan_path)?, name)?;
    Ok(problem(shape, &text).map_or(Ok(()), |problem| {
        Err(format!(
            "The report `{name}` is not usable: {problem}. The host saves the text of your whole \
             turn as this report and later steps act on it. Output the complete report again in \
             the required format; do not only confirm that it was delivered.\n"
        ))
    }))
}

fn problem(shape: Shape, text: &str) -> Option<String> {
    let missing = |what: &str| Some(format!("it has {what}"));
    match shape {
        Shape::Worklist => worklist_problem(text),
        Shape::Triage
            if !starts_a_line(text, NO_ACCEPTED_FINDINGS)
                && !has_id(text, &["CODE-", "DEP-", "DELIVERY-", "TRIAGE-"]) =>
        {
            missing(
                "neither a finding ID with its disposition nor a line that starts with `NO ACCEPTED FINDINGS`",
            )
        }
        Shape::Audit
            if !headings(text).any(|heading| heading.ends_with("Findings"))
                && !NOTHING_TO_CUT
                    .iter()
                    .any(|marker| starts_a_line(text, marker)) =>
        {
            missing("neither its `## ... Findings` section nor the sentence for no findings")
        }
        Shape::Scope if !headings(text).any(|heading| heading == SCOPE_HEADING) => {
            missing("no `## Baseline and Frozen Scope` section")
        }
        Shape::Coverage if !has_id(text, &["COV-", "GAP-"]) => {
            missing("no `COV-###` or `GAP-###` record")
        }
        Shape::Triage | Shape::Audit | Shape::Scope | Shape::Coverage => None,
    }
}

fn worklist_problem(text: &str) -> Option<String> {
    let mut sections = 0;
    let mut in_section = false;
    let mut has_item = false;
    for line in text.lines() {
        if line.trim_end() == WORKLIST_HEADING {
            sections += 1;
            in_section = true;
        } else if line.starts_with("# ") || line.starts_with("## ") {
            in_section = false;
        } else if in_section {
            has_item |= has_id(line, &["W"]);
        }
    }
    let empty = starts_a_line(text, EMPTY_WORKLIST);
    match sections {
        0 if !empty => Some(format!(
            "it has neither a `{WORKLIST_HEADING}` section nor a line that starts with \
             `{EMPTY_WORKLIST}`"
        )),
        0 | 1 if empty || has_item => None,
        // Which copy is current is ambiguous, and readers take the first one.
        2.. => Some(format!(
            "it has {sections} `{WORKLIST_HEADING}` sections; emit exactly one"
        )),
        _ => Some(format!(
            "its `{WORKLIST_HEADING}` section has no `W<n>` item and no line starts with \
             `{EMPTY_WORKLIST}`"
        )),
    }
}

/// Whether a line starts with `marker`, ignoring Markdown marks before it.
/// A marker inside a sentence ("this is not an EMPTY WORKLIST") is narration.
fn starts_a_line(text: &str, marker: &str) -> bool {
    text.lines().any(|line| {
        line.trim_start_matches(|c: char| c.is_whitespace() || "*_`#>-".contains(c))
            .starts_with(marker)
    })
}

/// Markdown heading texts, without the `#` marks.
fn headings(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .filter(|line| line.starts_with('#'))
        .map(|line| line.trim_start_matches('#').trim())
}

/// Whether a word of `text` is one of `prefixes` followed by a number.
fn has_id(text: &str, prefixes: &[&str]) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .any(|word| {
            prefixes.iter().any(|prefix| {
                word.strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
            })
        })
}

/// The JSON object an agent returned as a message of its own.
///
/// Looks for objects that start after a blank line (or the start of the text)
/// and end before one, because that is how messages of a turn are joined, and
/// returns the last. Text that shares a paragraph with the object, including a
/// code fence, stays rejected: without such an object this returns the whole
/// trimmed text, so the caller's parser reports the error.
pub(crate) fn json_object(output: &str) -> &str {
    let mut found = None;
    let mut offset = 0;
    let mut next = 0;
    let mut after_blank = true;
    for line in output.split_inclusive('\n') {
        let start = offset + (line.len() - line.trim_start().len());
        offset += line.len();
        if after_blank && start >= next && output[start..].starts_with('{') {
            let mut values = serde_json::Deserializer::from_str(&output[start..])
                .into_iter::<serde::de::IgnoredAny>();
            if let Some(Ok(_)) = values.next() {
                let end = start + values.byte_offset();
                if ends_paragraph(&output[end..]) {
                    found = Some(&output[start..end]);
                    next = end;
                }
            }
        }
        after_blank = line.trim().is_empty();
    }
    found.unwrap_or_else(|| output.trim())
}

/// Whether only blanks follow up to the end of the text or the next blank line.
fn ends_paragraph(rest: &str) -> bool {
    let mut lines = rest.lines();
    lines.next().is_none_or(|line| line.trim().is_empty())
        && lines.next().is_none_or(|line| line.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ITEM: &str = "### W1 | major | src/a.rs:1\n- contributing findings: REV-1\n";
    const CLOSING: &str = "The worklist report was delivered and recorded as complete; the apply \
                           step can continue with the items it lists in order.";

    fn rejected(shape: Shape, text: &str) -> bool {
        problem(shape, text).is_some()
    }

    #[test]
    fn worklist_needs_items_or_the_empty_marker() {
        let report = format!("# Consolidated Findings\n\n## Worklist\n\n{ITEM}\n## Dropped\n\n");
        for accepted in [
            report.clone(),
            format!("I checked every finding.\n\n{report}\n\n{CLOSING}"),
            "## Worklist\n\n1. **W1** - major - src/a.rs:1\n".to_string(),
            "## Worklist\n\nEMPTY WORKLIST\n\n## Dropped\n- none\n".to_string(),
            "EMPTY WORKLIST - apply must change no workspace files.".to_string(),
            "## Worklist\n\n**`EMPTY WORKLIST`**\n".to_string(),
            "## Worklist\n\n- EMPTY WORKLIST\n".to_string(),
        ] {
            assert_eq!(problem(Shape::Worklist, &accepted), None, "{accepted}");
        }
        for bad in [
            String::new(),
            CLOSING.to_string(),
            "## Worklist\n\n## Dropped\n- `REV-1` - reason: duplicate of W1\n".to_string(),
            format!("{report}\n{report}"),
            "Findings remain, so this is not an EMPTY WORKLIST.\n\nReport delivered.".to_string(),
            "This is not an `EMPTY WORKLIST`.\n\n## Worklist\n\n## Dropped\n- none\n".to_string(),
        ] {
            assert!(rejected(Shape::Worklist, &bad), "{bad}");
        }
    }

    #[test]
    fn other_shapes_reject_a_closing_message_alone() {
        for (shape, good) in [
            (Shape::Triage, "- DEP-001: accepted, high\n"),
            (Shape::Triage, "NO ACCEPTED FINDINGS\n"),
            (Shape::Triage, "**NO ACCEPTED FINDINGS**: none reported\n"),
            (Shape::Audit, "## Test Findings\n- T1 tests/a.rs:3\n"),
            (
                Shape::Audit,
                "Lean already. Ship.\nNO_CHANGES_INTENTIONAL: none",
            ),
            (Shape::Audit, "Layout already fits. Ship."),
            (Shape::Scope, "## Baseline and Frozen Scope\n- request\n"),
            (Shape::Coverage, "| COV-001 | cli | Missing |\n"),
        ] {
            assert_eq!(problem(shape, good), None, "{good}");
            assert!(rejected(shape, CLOSING), "{shape:?}");
            assert_eq!(problem(shape, &format!("{good}\n\n{CLOSING}")), None);
        }
    }

    #[test]
    fn a_marker_inside_a_sentence_is_not_a_report() {
        for (shape, narration) in [
            (
                Shape::Triage,
                "I cannot say NO ACCEPTED FINDINGS yet; the report follows.",
            ),
            (Shape::Audit, "This is not a `Lean already. Ship.` case."),
        ] {
            assert!(rejected(shape, narration), "{narration}");
        }
    }

    #[test]
    fn json_object_is_found_among_the_messages_of_a_turn() {
        let object = "{\n  \"a\": {\n\n    \"b\": 1\n  }\n}";
        for text in [
            object.to_string(),
            format!("\n{object}\n"),
            format!("Checking the logs.\n\n{object}"),
            format!("{object}\n\nThe result was returned."),
            format!("{{\"a\":0}}\n\nCorrected:\n\n{object}\n\nDone."),
        ] {
            assert_eq!(json_object(&text), object, "{text}");
        }
    }

    #[test]
    fn json_object_does_not_loosen_a_single_message() {
        for text in [
            "not json",
            "```json\n{\"a\":1}\n```",
            "Result: {\"a\":1}",
            "Result:\n{\"a\":1}",
            "{\"a\":1} trailing",
            "{\"a\":1}\ntrailing",
            "{\"a\":",
            "{\"a\":1}{\"a\":2}",
        ] {
            assert_eq!(json_object(text), text);
        }
    }
}
