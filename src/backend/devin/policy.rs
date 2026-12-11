//! Permission decisions and generated Devin configuration for `sdk: devin`.
//!
//! Devin asks the Cruise runner before running tools (ACP
//! `session/request_permission`) and reads a `--config` file at launch. Both
//! layers are deny-wins: anything the policy does not explicitly allow falls
//! back to rejection, because Cruise cannot audit what Devin does inside its
//! own process. [`decide`] answers live permission requests, while
//! [`launch_config`] writes the same restrictions into the generated config so
//! Devin never even attempts most denied operations.

use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use crate::config::PermissionMode;
use crate::tool_policy::{ToolPolicy, shell_command_violation};

/// MCP server name under which Cruise exposes its own tools to Devin.
pub(crate) const CRUISE_MCP_SERVER: &str = "cruise";

/// Outcome of a permission decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    Allow,
    Reject,
}

/// Everything [`decide`] needs that is fixed for the lifetime of a session.
pub(crate) struct PermissionContext<'a> {
    pub(crate) permission: PermissionMode,
    pub(crate) policy: &'a ToolPolicy,
    /// Absolute path of the session worktree.
    pub(crate) worktree: &'a Path,
    /// MCP server names actually passed to Devin (after policy filtering).
    pub(crate) user_mcp_servers: &'a [String],
}

/// Decide one ACP `session/request_permission` tool call, failing closed.
///
/// Cruise's own bridge tools (`mcp__cruise__*`) are always allowed because the
/// bridge itself enforces policy per tool. Everything else is allowed only when
/// both the permission mode and the [`ToolPolicy`] permit it; unknown or
/// malformed shapes are rejected rather than risk an unaudited mutation.
pub(crate) fn decide(ctx: &PermissionContext<'_>, tool_call: &Value) -> Decision {
    let identity = tool_call
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .or_else(|| tool_call.get("title").and_then(Value::as_str))
        .unwrap_or("");

    // Cruise's own MCP tools enforce policy inside the bridge; never block them.
    let cruise_prefix = format!("mcp__{CRUISE_MCP_SERVER}__");
    if identity.starts_with(&cruise_prefix) {
        return Decision::Allow;
    }

    if let Some(rest) = identity.strip_prefix("mcp__") {
        let Some((server, _)) = rest.split_once("__") else {
            return Decision::Reject;
        };
        if server.is_empty() {
            return Decision::Reject;
        }
        if ctx.permission == PermissionMode::ReadOnly
            || ctx.policy.deny_all_mcp
            || ctx.policy.denied_mcp_servers.contains(server)
            || !ctx.user_mcp_servers.iter().any(|name| name == server)
        {
            return Decision::Reject;
        }
        return Decision::Allow;
    }

    match tool_call.get("kind").and_then(Value::as_str) {
        Some("read" | "search" | "think") => Decision::Allow,
        Some("edit" | "delete" | "move") => match ctx.permission {
            PermissionMode::ReadOnly => Decision::Reject,
            PermissionMode::Edit => {
                if edit_locations_inside_worktree(ctx.worktree, tool_call) {
                    Decision::Allow
                } else {
                    Decision::Reject
                }
            }
            PermissionMode::Full => Decision::Allow,
        },
        Some("execute") => match ctx.permission {
            PermissionMode::ReadOnly | PermissionMode::Edit => Decision::Reject,
            PermissionMode::Full => decide_execute(ctx.policy, tool_call),
        },
        Some("fetch") => {
            if ctx.policy.deny_web {
                Decision::Reject
            } else {
                Decision::Allow
            }
        }
        _ => Decision::Reject,
    }
}

/// In `Edit` mode a mutation is safe only if Devin declares non-empty
/// `locations` and every path resolves inside the worktree. The check is purely
/// lexical: no filesystem access, `.`/`..` normalized, and any path escaping
/// via `..` counts as outside.
fn edit_locations_inside_worktree(worktree: &Path, tool_call: &Value) -> bool {
    let Some(locations) = tool_call.get("locations").and_then(Value::as_array) else {
        return false;
    };
    if locations.is_empty() {
        return false;
    }
    let root = normalize_lexically(worktree);
    locations.iter().all(|location| {
        let Some(path) = location.get("path").and_then(Value::as_str) else {
            return false;
        };
        let candidate = Path::new(path);
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            worktree.join(candidate)
        };
        normalize_lexically(&joined).starts_with(&root)
    })
}

/// Lexically normalize `.` and `..` without touching the filesystem. A `..`
/// at the root is a no-op, matching filesystem semantics where `/..` is `/`.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Shell execution in `Full` mode is gated on the same rules as the Cruise
/// shell wrapper. When no command can be extracted we cannot audit the call:
/// reject if there is any rule it could violate, otherwise allow.
fn decide_execute(policy: &ToolPolicy, tool_call: &Value) -> Decision {
    let raw_input = tool_call.get("rawInput");
    let command = raw_input
        .and_then(|raw| raw.get("command"))
        .and_then(|command| {
            command.as_str().map(str::to_owned).or_else(|| {
                command.as_array().and_then(|words| {
                    words
                        .iter()
                        .map(Value::as_str)
                        .collect::<Option<Vec<_>>>()
                        .map(|words| words.join(" "))
                })
            })
        })
        .or_else(|| {
            raw_input
                .and_then(|raw| raw.get("cmd"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    match command {
        None => {
            if policy.shell_rules.is_empty() {
                Decision::Allow
            } else {
                Decision::Reject
            }
        }
        Some(command) => {
            if shell_command_violation(&command, &policy.shell_rules).is_some() {
                Decision::Reject
            } else {
                Decision::Allow
            }
        }
    }
}

/// Build the `session/request_permission` response.
///
/// Only one-shot options are selected: Devin persists "always" answers into its
/// own configuration, where they would outlive the Cruise step and its policy.
/// A missing one-shot option cancels the request, which also rejects it.
pub(crate) fn permission_response(decision: Decision, options: &[Value]) -> Value {
    let kind = match decision {
        Decision::Allow => "allow_once",
        Decision::Reject => "reject_once",
    };
    options
        .iter()
        .find_map(|option| {
            (option.get("kind").and_then(Value::as_str) == Some(kind))
                .then(|| option.get("optionId").and_then(Value::as_str))
                .flatten()
        })
        .map_or_else(
            || json!({"outcome": {"outcome": "cancelled"}}),
            |id| json!({"outcome": {"outcome": "selected", "optionId": id}}),
        )
}

/// ACP session mode pinned by Cruise per permission mode. `ReadOnly` stays in
/// `ask` so every non-read tool round-trips through [`decide`]; the edit modes
/// use `accept-edits` so file edits do not double-prompt after passing policy.
pub(crate) fn session_mode(permission: PermissionMode) -> &'static str {
    match permission {
        PermissionMode::ReadOnly => "ask",
        PermissionMode::Edit | PermissionMode::Full => "accept-edits",
    }
}

/// Generate the Devin `--config` document for one attempt.
///
/// Devin's `--config` replaces the user config file rather than merging with
/// it, so the user's own settings are seeded in first (plain JSON, or JSONC
/// with comments and trailing commas stripped). `permission_mode` is dropped
/// because Cruise pins modes itself. Deny rules are layered on top of the
/// user's entries — deny always wins over allow in Devin, so appending never
/// weakens the user's configuration.
pub(crate) fn launch_config(
    user_config: Option<&str>,
    permission: PermissionMode,
    policy: &ToolPolicy,
    user_mcp_servers: &[String],
) -> Value {
    let mut config = user_config
        .and_then(|raw| {
            serde_json::from_str::<Value>(raw)
                .ok()
                .or_else(|| serde_json::from_str::<Value>(&strip_jsonc(raw)).ok())
        })
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));

    let object = config.as_object_mut().unwrap_or_else(|| unreachable!());
    object.remove("permission_mode");

    if !object.get("permissions").is_some_and(Value::is_object) {
        object.insert("permissions".to_owned(), json!({}));
    }
    let permissions = object
        .get_mut("permissions")
        .and_then(Value::as_object_mut)
        .unwrap_or_else(|| unreachable!());

    let string_entries = |key: &str| -> Vec<String> {
        permissions
            .get(key)
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut allow = string_entries("allow");
    let mut deny = string_entries("deny");

    allow.push(format!("mcp__{CRUISE_MCP_SERVER}__*"));

    match permission {
        PermissionMode::ReadOnly => {
            for rule in ["exec", "edit", "Write(**)"] {
                deny.push(rule.to_owned());
            }
            for name in user_mcp_servers {
                deny.push(format!("mcp__{name}__*"));
            }
        }
        PermissionMode::Edit => deny.push("exec".to_owned()),
        PermissionMode::Full => {
            for rule in &policy.shell_rules {
                deny.push(format!("Exec({})", rule.prefix));
            }
        }
    }
    if policy.deny_web {
        deny.push("Fetch(**)".to_owned());
    }
    for name in &policy.denied_mcp_servers {
        deny.push(format!("mcp__{name}__*"));
    }
    if policy.deny_all_mcp {
        for name in user_mcp_servers {
            deny.push(format!("mcp__{name}__*"));
        }
    }

    dedupe(&mut allow);
    dedupe(&mut deny);
    permissions.insert("allow".to_owned(), json!(allow));
    permissions.insert("deny".to_owned(), json!(deny));

    if policy.deny_subagent {
        object.insert("subagents_enabled".to_owned(), json!(false));
    }
    config
}

/// Remove duplicates in place, keeping the first occurrence of each entry.
fn dedupe(entries: &mut Vec<String>) {
    let mut seen = std::collections::BTreeSet::new();
    entries.retain(|entry| seen.insert(entry.clone()));
}

/// Strip JSONC `//` and `/* */` comments outside strings and trailing commas
/// before `}`/`]`, so user config files written as JSONC still seed correctly.
fn strip_jsonc(input: &str) -> String {
    let mut without_comments = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            without_comments.push(c);
            if c == '\\' {
                if let Some(escaped) = chars.next() {
                    without_comments.push(escaped);
                }
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                without_comments.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                for next in chars.by_ref() {
                    if next == '\n' {
                        without_comments.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut previous = '\0';
                for next in chars.by_ref() {
                    let closed = previous == '*' && next == '/';
                    previous = next;
                    if closed {
                        break;
                    }
                }
            }
            _ => without_comments.push(c),
        }
    }

    let mut out = String::with_capacity(without_comments.len());
    let mut chars = without_comments.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if c == '\\' {
                if let Some(escaped) = chars.next() {
                    out.push(escaped);
                }
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if c == '"' {
            in_string = true;
            out.push(c);
            continue;
        }
        if c == ',' {
            let mut lookahead = chars.clone();
            let trailing = loop {
                match lookahead.peek() {
                    Some(next) if next.is_whitespace() => {
                        lookahead.next();
                    }
                    Some('}' | ']') => break true,
                    _ => break false,
                }
            };
            if trailing {
                continue;
            }
        }
        out.push(c);
    }
    out
}

/// Path of the user-level Devin config, following Devin's own resolution:
/// `%APPDATA%\devin\config.json` on Windows, otherwise
/// `$XDG_CONFIG_HOME/devin/config.json` when set and absolute, else
/// `~/.config/devin/config.json`.
#[cfg(windows)]
pub(crate) fn user_config_path() -> Option<PathBuf> {
    if let Ok(appdata) = std::env::var("APPDATA") {
        let base = PathBuf::from(appdata);
        if !base.as_os_str().is_empty() {
            return Some(base.join("devin").join("config.json"));
        }
    }
    home::home_dir().map(|home| {
        home.join("AppData")
            .join("Roaming")
            .join("devin")
            .join("config.json")
    })
}

/// Path of the user-level Devin config; see the Windows implementation.
#[cfg(not(windows))]
pub(crate) fn user_config_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let base = PathBuf::from(xdg);
        if base.is_absolute() {
            return Some(base.join("devin").join("config.json"));
        }
    }
    home::home_dir().map(|home| home.join(".config").join("devin").join("config.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_policy::ToolRestriction;

    fn default_policy() -> ToolPolicy {
        ToolPolicy::default()
    }

    fn ctx<'a>(
        permission: PermissionMode,
        policy: &'a ToolPolicy,
        worktree: &'a Path,
        servers: &'a [String],
    ) -> PermissionContext<'a> {
        PermissionContext {
            permission,
            policy,
            worktree,
            user_mcp_servers: servers,
        }
    }

    fn worktree() -> PathBuf {
        PathBuf::from("/repo/wt")
    }

    fn tool_call(kind: Option<&str>, extra: Value) -> Value {
        let mut call = json!({"toolCallId": "1"});
        if let Some(kind) = kind {
            call["kind"] = json!(kind);
        }
        merge(&mut call, extra);
        call
    }

    fn merge(target: &mut Value, extra: Value) {
        if let (Some(target), Value::Object(extra)) = (target.as_object_mut(), extra) {
            for (key, value) in extra {
                target.insert(key, value);
            }
        }
    }

    fn decide_in(
        permission: PermissionMode,
        policy: &ToolPolicy,
        servers: &[String],
        call: &Value,
    ) -> Decision {
        let worktree = worktree();
        decide(&ctx(permission, policy, &worktree, servers), call)
    }

    #[test]
    fn cruise_mcp_tools_allowed_in_every_mode() {
        let policy = default_policy();
        let servers: Vec<String> = vec![];
        for permission in [
            PermissionMode::ReadOnly,
            PermissionMode::Edit,
            PermissionMode::Full,
        ] {
            let call = tool_call(Some("execute"), json!({"name": "mcp__cruise__shell"}));
            assert_eq!(
                decide_in(permission, &policy, &servers, &call),
                Decision::Allow
            );
        }
    }

    #[test]
    fn identity_falls_back_to_title_and_empty_name_is_ignored() {
        let policy = default_policy();
        let servers: Vec<String> = vec![];
        let call = tool_call(
            Some("execute"),
            json!({"name": "", "title": "mcp__cruise__shell"}),
        );
        assert_eq!(
            decide_in(PermissionMode::ReadOnly, &policy, &servers, &call),
            Decision::Allow
        );
        let call = tool_call(Some("execute"), json!({"title": "mcp__cruise__shell"}));
        assert_eq!(
            decide_in(PermissionMode::ReadOnly, &policy, &servers, &call),
            Decision::Allow
        );
    }

    #[test]
    fn user_mcp_tools() {
        let policy = default_policy();
        let servers = vec!["slack".to_owned()];
        let call = tool_call(None, json!({"name": "mcp__slack__post"}));

        // ReadOnly rejects user MCP tools outright.
        assert_eq!(
            decide_in(PermissionMode::ReadOnly, &policy, &servers, &call),
            Decision::Reject
        );
        // Edit/Full allow a configured, non-denied server.
        for permission in [PermissionMode::Edit, PermissionMode::Full] {
            assert_eq!(
                decide_in(permission, &policy, &servers, &call),
                Decision::Allow
            );
        }
        // A server not passed to Devin is rejected.
        let foreign = tool_call(None, json!({"name": "mcp__github__create_issue"}));
        assert_eq!(
            decide_in(PermissionMode::Full, &policy, &servers, &foreign),
            Decision::Reject
        );
        for malformed in ["mcp__slack", "mcp____post"] {
            let call = tool_call(None, json!({"name": malformed}));
            assert_eq!(
                decide_in(PermissionMode::Full, &policy, &servers, &call),
                Decision::Reject
            );
        }
        // deny_all_mcp rejects even configured servers.
        let mut deny_all = default_policy();
        deny_all.deny_all_mcp = true;
        assert_eq!(
            decide_in(PermissionMode::Full, &deny_all, &servers, &call),
            Decision::Reject
        );
        // A specifically denied server is rejected.
        let mut denied = default_policy();
        denied.denied_mcp_servers.insert("slack".to_owned());
        assert_eq!(
            decide_in(PermissionMode::Full, &denied, &servers, &call),
            Decision::Reject
        );
    }

    #[test]
    fn read_search_think_allowed_in_every_mode() {
        let policy = default_policy();
        let servers: Vec<String> = vec![];
        for permission in [
            PermissionMode::ReadOnly,
            PermissionMode::Edit,
            PermissionMode::Full,
        ] {
            for kind in ["read", "search", "think"] {
                let call = tool_call(Some(kind), json!({}));
                assert_eq!(
                    decide_in(permission, &policy, &servers, &call),
                    Decision::Allow,
                    "{permission:?}/{kind}"
                );
            }
        }
    }

    #[test]
    fn edit_delete_move_by_mode() {
        let policy = default_policy();
        let servers: Vec<String> = vec![];
        let inside = json!({"locations": [{"path": "/repo/wt/src/main.rs"}]});
        for kind in ["edit", "delete", "move"] {
            let call = tool_call(Some(kind), inside.clone());
            assert_eq!(
                decide_in(PermissionMode::ReadOnly, &policy, &servers, &call),
                Decision::Reject,
                "{kind} must be rejected in ReadOnly"
            );
            assert_eq!(
                decide_in(PermissionMode::Edit, &policy, &servers, &call),
                Decision::Allow,
                "{kind} inside worktree must be allowed in Edit"
            );
            assert_eq!(
                decide_in(PermissionMode::Full, &policy, &servers, &call),
                Decision::Allow
            );
        }
    }

    #[test]
    fn edit_mode_location_rules() {
        let policy = default_policy();
        let servers: Vec<String> = vec![];
        let cases: &[(&str, Value, bool)] = &[
            ("empty locations", json!({"locations": []}), false),
            ("missing locations", json!({}), false),
            (
                "relative inside",
                json!({"locations": [{"path": "src/main.rs"}]}),
                true,
            ),
            (
                "relative with dot segments",
                json!({"locations": [{"path": "./a/../src/main.rs"}]}),
                true,
            ),
            (
                "escape via ..",
                json!({"locations": [{"path": "../outside.rs"}]}),
                false,
            ),
            (
                "deep escape via ..",
                json!({"locations": [{"path": "/repo/wt/../../outside.rs"}]}),
                false,
            ),
            (
                "escape hidden by ..",
                json!({"locations": [{"path": "a/../../outside.rs"}]}),
                false,
            ),
            (
                "absolute outside",
                json!({"locations": [{"path": "/etc/passwd"}]}),
                false,
            ),
            (
                "absolute inside with ..",
                json!({"locations": [{"path": "/repo/wt/sub/../main.rs"}]}),
                true,
            ),
            (
                "prefix sibling is outside",
                json!({"locations": [{"path": "/repo/wt-other/x.rs"}]}),
                false,
            ),
            (
                "worktree root itself",
                json!({"locations": [{"path": "/repo/wt"}]}),
                true,
            ),
            (
                "one bad among good",
                json!({"locations": [{"path": "ok.rs"}, {"path": "../bad.rs"}]}),
                false,
            ),
            (
                "location without path",
                json!({"locations": [{"line": 3}]}),
                false,
            ),
        ];
        for (name, extra, expected) in cases {
            let call = tool_call(Some("edit"), extra.clone());
            let decision = decide_in(PermissionMode::Edit, &policy, &servers, &call);
            assert_eq!(
                decision == Decision::Allow,
                *expected,
                "{name}: got {decision:?}"
            );
        }
    }

    #[test]
    fn execute_modes() {
        let policy = default_policy();
        let servers: Vec<String> = vec![];
        let call = tool_call(Some("execute"), json!({"rawInput": {"command": "ls"}}));
        assert_eq!(
            decide_in(PermissionMode::ReadOnly, &policy, &servers, &call),
            Decision::Reject
        );
        assert_eq!(
            decide_in(PermissionMode::Edit, &policy, &servers, &call),
            Decision::Reject
        );
        assert_eq!(
            decide_in(PermissionMode::Full, &policy, &servers, &call),
            Decision::Allow
        );
    }

    #[test]
    fn execute_full_shell_rules() {
        // for_prompt_step seeds implicit git denials when allow_commit is false.
        let policy = ToolPolicy::for_prompt_step(&[], &[], false, PermissionMode::Full);
        assert_ne!(policy.shell_rules.len(), 0);
        let servers: Vec<String> = vec![];

        // Violating command (implicit git push deny) is rejected.
        let call = tool_call(
            Some("execute"),
            json!({"rawInput": {"command": "git push"}}),
        );
        assert_eq!(
            decide_in(PermissionMode::Full, &policy, &servers, &call),
            Decision::Reject
        );
        // Non-violating command is allowed.
        let call = tool_call(
            Some("execute"),
            json!({"rawInput": {"command": "git status"}}),
        );
        assert_eq!(
            decide_in(PermissionMode::Full, &policy, &servers, &call),
            Decision::Allow
        );
        // Array command joined with spaces is also matched.
        let call = tool_call(
            Some("execute"),
            json!({"rawInput": {"command": ["git", "push", "origin"]}}),
        );
        assert_eq!(
            decide_in(PermissionMode::Full, &policy, &servers, &call),
            Decision::Reject
        );
        // cmd string is a fallback source.
        let call = tool_call(Some("execute"), json!({"rawInput": {"cmd": "git push"}}));
        assert_eq!(
            decide_in(PermissionMode::Full, &policy, &servers, &call),
            Decision::Reject
        );
        // No command extractable: fail closed when rules exist.
        let call = tool_call(Some("execute"), json!({"rawInput": {}}));
        assert_eq!(
            decide_in(PermissionMode::Full, &policy, &servers, &call),
            Decision::Reject
        );

        // With no rules at all, a missing command is allowed (nothing to violate).
        let empty = default_policy();
        let call = tool_call(Some("execute"), json!({}));
        assert_eq!(
            decide_in(PermissionMode::Full, &empty, &servers, &call),
            Decision::Allow
        );
    }

    #[test]
    fn fetch_respects_deny_web() {
        let servers: Vec<String> = vec![];
        let call = tool_call(Some("fetch"), json!({}));
        let open = default_policy();
        for permission in [
            PermissionMode::ReadOnly,
            PermissionMode::Edit,
            PermissionMode::Full,
        ] {
            assert_eq!(
                decide_in(permission, &open, &servers, &call),
                Decision::Allow
            );
        }
        let mut denied = default_policy();
        denied.deny_web = true;
        for permission in [
            PermissionMode::ReadOnly,
            PermissionMode::Edit,
            PermissionMode::Full,
        ] {
            assert_eq!(
                decide_in(permission, &denied, &servers, &call),
                Decision::Reject
            );
        }
    }

    #[test]
    fn switch_mode_other_unknown_and_missing_kinds_rejected() {
        let policy = default_policy();
        let servers: Vec<String> = vec![];
        for permission in [
            PermissionMode::ReadOnly,
            PermissionMode::Edit,
            PermissionMode::Full,
        ] {
            for call in [
                tool_call(Some("switch_mode"), json!({})),
                tool_call(Some("other"), json!({})),
                tool_call(Some("teleport"), json!({})),
                tool_call(None, json!({})),
            ] {
                assert_eq!(
                    decide_in(permission, &policy, &servers, &call),
                    Decision::Reject,
                    "{call}"
                );
            }
        }
    }

    fn option(id: &str, kind: &str) -> Value {
        json!({"optionId": id, "name": id, "kind": kind})
    }

    #[test]
    fn permission_response_selects_allow_once_never_allow_always() {
        let options = [
            option("aa", "allow_always"),
            option("ao", "allow_once"),
            option("ro", "reject_once"),
        ];
        let response = permission_response(Decision::Allow, &options);
        assert_eq!(
            response,
            json!({"outcome": {"outcome": "selected", "optionId": "ao"}})
        );

        // Even when allow_always is the only allow option, it is never picked.
        let options = [option("aa", "allow_always")];
        assert_eq!(
            permission_response(Decision::Allow, &options),
            json!({"outcome": {"outcome": "cancelled"}})
        );
    }

    #[test]
    fn permission_response_reject_prefers_reject_once() {
        let options = [option("ra", "reject_always"), option("ro", "reject_once")];
        assert_eq!(
            permission_response(Decision::Reject, &options),
            json!({"outcome": {"outcome": "selected", "optionId": "ro"}})
        );
        // Never persists a rejection: without reject_once the request is cancelled.
        let options = [option("ra", "reject_always")];
        assert_eq!(
            permission_response(Decision::Reject, &options),
            json!({"outcome": {"outcome": "cancelled"}})
        );
        // No suitable option cancels.
        let options = [option("ao", "allow_once")];
        assert_eq!(
            permission_response(Decision::Reject, &options),
            json!({"outcome": {"outcome": "cancelled"}})
        );
        assert_eq!(
            permission_response(Decision::Allow, &[]),
            json!({"outcome": {"outcome": "cancelled"}})
        );
    }

    #[test]
    fn session_modes() {
        assert_eq!(session_mode(PermissionMode::ReadOnly), "ask");
        assert_eq!(session_mode(PermissionMode::Edit), "accept-edits");
        assert_eq!(session_mode(PermissionMode::Full), "accept-edits");
    }

    fn permissions(config: &Value) -> (Vec<String>, Vec<String>) {
        let get = |key: &str| {
            config["permissions"][key]
                .as_array()
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        (get("allow"), get("deny"))
    }

    #[test]
    fn launch_config_read_only() {
        let servers = vec!["slack".to_owned()];
        let config = launch_config(None, PermissionMode::ReadOnly, &default_policy(), &servers);
        let (allow, deny) = permissions(&config);
        assert_eq!(allow, ["mcp__cruise__*"]);
        assert_eq!(deny, ["exec", "edit", "Write(**)", "mcp__slack__*"]);
    }

    #[test]
    fn launch_config_edit() {
        let servers: Vec<String> = vec![];
        let config = launch_config(None, PermissionMode::Edit, &default_policy(), &servers);
        let (_, deny) = permissions(&config);
        assert_eq!(deny, ["exec"]);
    }

    #[test]
    fn launch_config_full_exec_prefixes() {
        let restrictions = vec![ToolRestriction::ShellPrefix("git push".into())];
        let policy = ToolPolicy::for_prompt_step(&restrictions, &[], true, PermissionMode::Full);
        let servers: Vec<String> = vec![];
        let config = launch_config(None, PermissionMode::Full, &policy, &servers);
        let (_, deny) = permissions(&config);
        assert!(deny.contains(&"Exec(git push)".to_owned()), "{deny:?}");
        // allow_commit = true, so no implicit git denies.
        assert_eq!(deny.len(), 1);
    }

    #[test]
    fn launch_config_policy_layers() {
        let mut policy = default_policy();
        policy.deny_web = true;
        policy.deny_all_mcp = true;
        policy.denied_mcp_servers.insert("github".to_owned());
        policy.deny_subagent = true;
        let servers = vec!["slack".to_owned(), "github".to_owned()];
        let config = launch_config(None, PermissionMode::Full, &policy, &servers);
        let (_, deny) = permissions(&config);
        assert!(deny.contains(&"Fetch(**)".to_owned()));
        assert!(deny.contains(&"mcp__github__*".to_owned()));
        assert!(deny.contains(&"mcp__slack__*".to_owned()));
        // deny_all_mcp and the explicit server deny overlap on github; dedupe wins.
        assert_eq!(
            deny.iter().filter(|rule| *rule == "mcp__github__*").count(),
            1
        );
        assert_eq!(config["subagents_enabled"], json!(false));
    }

    #[test]
    fn launch_config_seeds_jsonc_and_removes_permission_mode() {
        let user = r#"{
            // line comment
            "permission_mode": "yolo",
            "theme": "dark", /* block comment */
            "permissions": {
                "allow": ["read", 42, "read"],
                "deny": ["exec", true,],
            },
            "trailing": [1, 2,],
        }"#;
        let servers = vec!["slack".to_owned()];
        let config = launch_config(
            Some(user),
            PermissionMode::ReadOnly,
            &default_policy(),
            &servers,
        );
        // User entries survive; non-strings dropped.
        assert_eq!(config["theme"], json!("dark"));
        assert_eq!(config["trailing"], json!([1, 2]));
        // permission_mode is pinned by Cruise, never inherited.
        assert!(config.get("permission_mode").is_none());
        let (allow, deny) = permissions(&config);
        assert_eq!(allow, ["read", "mcp__cruise__*"]);
        // User's own "exec" deny dedupes with the ReadOnly one.
        assert_eq!(deny, ["exec", "edit", "Write(**)", "mcp__slack__*"]);
    }

    #[test]
    fn launch_config_unparsable_or_non_object_seed_is_empty() {
        let servers: Vec<String> = vec![];
        for raw in ["not json at all {", "[1,2]", "\"string\"", ""] {
            let config =
                launch_config(Some(raw), PermissionMode::Edit, &default_policy(), &servers);
            let (allow, deny) = permissions(&config);
            assert_eq!(allow, ["mcp__cruise__*"], "seed {raw:?}");
            assert_eq!(deny, ["exec"], "seed {raw:?}");
        }
    }

    #[test]
    fn launch_config_permissions_overwritten_when_malformed() {
        let user = r#"{"permissions": "nope", "subagents_enabled": true}"#;
        let mut policy = default_policy();
        policy.deny_subagent = true;
        let servers: Vec<String> = vec![];
        let config = launch_config(Some(user), PermissionMode::Edit, &policy, &servers);
        assert!(config["permissions"].is_object());
        let (_, deny) = permissions(&config);
        assert_eq!(deny, ["exec"]);
        // deny_subagent forces the flag off even if the user enabled it.
        assert_eq!(config["subagents_enabled"], json!(false));
    }

    #[test]
    fn strip_jsonc_handles_strings() {
        let input = r#"{"url": "http://x//y", "b": "/*not comment*/",}"#;
        let parsed: Value = serde_json::from_str(&strip_jsonc(input))
            .unwrap_or_else(|e| panic!("jsonc parse failed: {e}"));
        assert_eq!(parsed["url"], json!("http://x//y"));
        assert_eq!(parsed["b"], json!("/*not comment*/"));
    }

    #[test]
    fn user_config_path_resolves() {
        // On this platform some path must resolve (HOME is set in tests).
        let path = user_config_path().unwrap_or_else(|| panic!("no user config path"));
        assert!(path.ends_with("devin/config.json") || path.ends_with("devin\\config.json"));
    }
}
