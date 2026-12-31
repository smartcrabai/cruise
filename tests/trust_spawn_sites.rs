//! Every place that starts a process is listed here. A new one fails this test
//! until it either goes through the directory trust gate or is shown to be
//! Cruise's own plumbing.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Source file, enclosing function, number of launches in it.
type Site = (&'static str, &'static str, usize);

/// Workflow and backend launches: the function calls `trust::check` first.
const GATED: &[Site] = &[
    ("src/backend/devin/mod.rs", "launch", 1),
    ("src/backend/jcode.rs", "launch_client", 1),
    ("src/backend/jcode/credential_sync.rs", "run_auth_test", 1),
    ("src/manager_git.rs", "run_verification_check_inner", 1),
    ("src/step/command.rs", "spawn_command", 1),
    ("src/step/prompt.rs", "spawn_prompt_command", 1),
];

/// Cruise's own git, gh and glab plumbing (not gated by design).
const GIT_AND_FORGE: &[Site] = &[
    ("src/backend/jcode/linux_git.rs", "clean_git", 1),
    ("src/backend/jcode/linux_git.rs", "git", 1),
    ("src/base_ci.rs", "ensure_base_ci_not_failing", 1),
    ("src/branch_diff.rs", "append_patch", 1),
    ("src/branch_diff.rs", "git", 1),
    ("src/commit_guard.rs", "run_git", 1),
    ("src/engine.rs", "current_git_head", 1),
    ("src/evidence.rs", "candidates", 1),
    ("src/feature_evidence.rs", "hash_object", 1),
    ("src/feature_evidence.rs", "run_forge", 1),
    ("src/file_tracker.rs", "content_digest", 1),
    ("src/file_tracker.rs", "take_current_snapshot", 1),
    ("src/forge.rs", "ensure_forge_available", 1),
    ("src/forge.rs", "origin_url", 1),
    ("src/issue_input.rs", "auth_token", 1),
    ("src/issue_input.rs", "gh_api", 1),
    ("src/issue_publish.rs", "publish_plan_issue_and_delete", 2),
    ("src/local_merge.rs", "git", 1),
    ("src/manager.rs", "git_text", 1),
    ("src/manager.rs", "repository", 1),
    ("src/manager_coordinator.rs", "git_output", 1),
    (
        "src/manager_coordinator.rs",
        "validate_finalization_worktree",
        1,
    ),
    ("src/manager_coordinator.rs", "validate_resume_worktree", 1),
    ("src/manager_coordinator.rs", "validate_retry_phase", 2),
    (
        "src/manager_coordinator/corrections.rs",
        "worktree_state",
        1,
    ),
    ("src/manager_forge.rs", "run_inner", 1),
    ("src/manager_git.rs", "git", 1),
    ("src/manager_provider.rs", "run_proposal", 2),
    ("src/manager_publication.rs", "git", 1),
    ("src/pr_merge.rs", "run_gh", 1),
    ("src/pr_merge/automatic.rs", "run_process", 1),
    ("src/pr_review_fix.rs", "resolve_pr_target_in_dir", 2),
    ("src/pr_review_fix.rs", "validate_origin", 1),
    ("src/repo_clone.rs", "clone_repo", 1),
    ("src/session.rs", "fetch_pr_state", 2),
    (
        "src/step/command.rs",
        "run_process_output_cancelled_with_env",
        1,
    ),
    ("src/trusted_git.rs", "trusted_command", 1),
    ("src/workflow_call.rs", "fetch_github_file_once", 1),
    ("src/workflow_packages.rs", "gh_jq", 1),
    ("src/workspace.rs", "git_stdout", 1),
    ("src/worktree.rs", "add_session_worktree", 1),
    ("src/worktree.rs", "attached_branch", 1),
    (
        "src/worktree.rs",
        "branch_has_only_creation_reflog_entry",
        1,
    ),
    ("src/worktree.rs", "cleanup_git_command", 1),
    ("src/worktree.rs", "ensure_git_repo", 1),
    ("src/worktree.rs", "git_output", 1),
    ("src/worktree.rs", "git_status", 1),
    ("src/worktree.rs", "prepare_new_session_worktree", 1),
    ("src/worktree.rs", "ref_exists", 1),
    ("src/worktree.rs", "resolve_common_git_dir", 1),
    ("src/worktree.rs", "resolve_start_point", 1),
    ("src/worktree.rs", "setup_managed_worktree", 4),
    ("src/worktree.rs", "setup_pr_worktree", 1),
    ("src/worktree.rs", "validate_base_branch_name", 1),
    ("src/worktree_pr.rs", "ensure_gh_available", 1),
    ("src/worktree_pr.rs", "host_git_command", 1),
    ("src/worktree_pr.rs", "sync_command", 1),
    ("src/worktree_pr/ci_followup.rs", "run_capped", 1),
    ("src/worktree_pr/ci_followup.rs", "run_checked", 1),
    ("src/worktree_pr/host_sync.rs", "external", 1),
];

/// Cruise's verifiers on private artifact copies; the session entry already checked.
const VERIFIER: &[Site] = &[
    ("src/formal_verify/alloy.rs", "verify", 2),
    ("src/formal_verify/quint.rs", "verify", 1),
    ("src/formal_verify/tools.rs", "check_java", 1),
    ("src/formal_verify/tools.rs", "check_quint", 1),
    ("src/quint_workflow/tools.rs", "run", 1),
];

/// Reached only through `launch_client`, which checks first.
const SANDBOX: &[Site] = &[("src/backend/jcode/linux.rs", "launch", 1)];

/// The experimental microVM tool boundary. The bridge is started by the jcode
/// that `launch_client` checked, and its guest command comes from its own
/// arguments, not the repository. The guest agent starts the pinned worker
/// inside the guest, where no host trust record exists. Before that it runs the
/// guest system's own tool to add the certificate that the bridge sent. The
/// in-VM server starts that guest agent in new namespaces, from the image's own
/// entrypoint, which the host's trust record does not reach either. The host
/// starts the pinned connect client with a fixed argument list. The image
/// build runs the operator's own docker daemon on the repository's Dockerfile,
/// from a command the operator started themselves.
const MICROVM: &[Site] = &[
    ("src/microvm/bridge.rs", "start_guest", 1),
    ("src/microvm/driver.rs", "open", 1),
    ("src/microvm/guest.rs", "extend_trust_store", 1),
    ("src/microvm/guest.rs", "start_worker", 1),
    ("src/microvm/namespace.rs", "guest_command", 1),
    ("src/microvm/serve.rs", "spawn_guest", 1),
    ("src/microvm_cmd.rs", "build_in", 1),
];

/// Probes of the installed bubblewrap itself.
const SANDBOX_PROBE: &[Site] = &[
    ("src/backend/jcode/linux_sandbox.rs", "find_bwrap", 1),
    (
        "src/backend/jcode/linux_sandbox.rs",
        "make_bwrap_command",
        1,
    ),
    ("src/backend/jcode/linux_sandbox.rs", "probe_available", 1),
    (
        "src/backend/jcode/linux_sandbox.rs",
        "verify_ci_snapshot",
        1,
    ),
];

/// `ps`, to find Cruise's own jcode daemons.
const PROCESS_LIST: &[Site] = &[
    ("src/backend/jcode.rs", "private_daemon_matches", 2),
    ("src/backend/jcode.rs", "private_daemon_pids", 1),
];

/// Cruise itself and binaries it has just installed, not started for a workflow.
const SELF: &[Site] = &[
    ("src/daemon/lifecycle.rs", "spawn_daemon", 1),
    ("src/launcher.rs", "launch", 2),
    ("src/provider_install/fetch.rs", "probe_with_timeout", 1),
    ("src/update_cmd/transaction.rs", "probe", 1),
];

/// The user's desktop helpers: pager, notifications, opener, ssh.
const DESKTOP: &[Site] = &[
    ("src/diff_cmd.rs", "print_session_diff", 1),
    ("src/herdr.rs", "run_command", 1),
    ("src/notification_sound.rs", "play_with_commands", 2),
    ("src/platform.rs", "open_with_opener", 1),
    ("src/sleep_guard.rs", "spawn_caffeinate", 1),
    ("src/ssh_cmd.rs", "build_command", 1),
];

const LAUNCHES: &[&str] = &[
    "Command::new(",
    "CommandBuilder::new(",
    "JcodeClient::launch(",
    "Sandbox::launch(",
];

struct Found {
    count: usize,
    /// A `trust::check` appears in the function above every launch.
    checked: bool,
}

fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("{e}")) {
        let path = entry.unwrap_or_else(|e| panic!("{e}")).path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        if name.starts_with("test")
            || name.ends_with("tests")
            || name.ends_with("tests.rs")
            || name == "fixtures.rs"
        {
            continue;
        }
        if path.is_dir() {
            sources(&path, found);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            found.push(path);
        }
    }
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

fn function_name(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let at = line.find("fn ")?;
    let prefix = &line[..at];
    if !prefix
        .split_whitespace()
        .all(|word| word.starts_with("pub") || matches!(word, "async" | "unsafe" | "const"))
    {
        return None;
    }
    line[at + 3..]
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .next()
}

/// Launches outside `#[cfg(test)]` items.
fn scan(file: &str, text: &str, found: &mut BTreeMap<(String, String), Found>) {
    let lines: Vec<&str> = text.lines().collect();
    let mut index = 0;
    let mut function = "";
    let mut checked = false;
    while index < lines.len() {
        let line = lines[index].trim();
        if line.starts_with("#[cfg(test") || line.starts_with("#[cfg(all(test") {
            index += 1;
            while lines[index].trim().starts_with('#') {
                index += 1;
            }
            if lines[index].trim_end().ends_with('{') {
                let depth = indent(lines[index]);
                while !(lines[index].trim() == "}" && indent(lines[index]) == depth) {
                    index += 1;
                }
            }
            index += 1;
            continue;
        }
        if let Some(name) = function_name(lines[index]) {
            function = name;
            checked = false;
        }
        if !line.starts_with("//") {
            checked |= line.contains("trust::check");
            if LAUNCHES.iter().any(|launch| line.contains(launch)) {
                let site = found
                    .entry((file.to_owned(), function.to_owned()))
                    .or_insert(Found {
                        count: 0,
                        checked: true,
                    });
                site.count += 1;
                site.checked &= checked;
            }
        }
        index += 1;
    }
}

#[test]
fn every_process_launch_is_gated_or_listed_as_plumbing() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    sources(&root.join("src"), &mut files);
    let mut found = BTreeMap::new();
    for path in files {
        let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{e}"));
        let file = path
            .strip_prefix(root)
            .unwrap_or_else(|e| panic!("{e}"))
            .to_string_lossy()
            .replace('\\', "/");
        scan(&file, &text, &mut found);
    }
    let mut problems = Vec::new();
    for (file, function, count) in GATED {
        match found.remove(&((*file).to_owned(), (*function).to_owned())) {
            Some(site) if site.count == *count && site.checked => {}
            Some(site) if !site.checked => problems.push(format!(
                "{file} `{function}` starts a process without `trust::check` before it"
            )),
            _ => problems.push(format!("{file} `{function}`: launch count changed")),
        }
    }
    for (file, function, count) in [
        GIT_AND_FORGE,
        VERIFIER,
        SANDBOX,
        MICROVM,
        SANDBOX_PROBE,
        PROCESS_LIST,
        SELF,
        DESKTOP,
    ]
    .concat()
    {
        if found
            .remove(&(file.to_owned(), function.to_owned()))
            .is_none_or(|site| site.count != count)
        {
            problems.push(format!("{file} `{function}`: launch count changed"));
        }
    }
    for (file, function) in found.keys() {
        problems.push(format!(
            "{file} `{function}` starts a process: call `trust::check` and list it in GATED, \
             or list why it is Cruise's own plumbing"
        ));
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
