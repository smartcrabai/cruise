use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Source for workflow environment overrides.
#[derive(Debug, Clone, Copy)]
pub enum ConfigEnv<'a> {
    /// Read overrides from the current process environment.
    Process,
    /// Read only values captured by a request; missing keys remain unset.
    Snapshot(&'a std::collections::BTreeMap<String, String>),
}

impl<'a> ConfigEnv<'a> {
    fn get(self, var: &str) -> Option<std::borrow::Cow<'a, str>> {
        match self {
            Self::Process => std::env::var(var).ok().map(std::borrow::Cow::Owned),
            Self::Snapshot(values) => values
                .get(var)
                .map(|value| std::borrow::Cow::Borrowed(value.as_str())),
        }
    }
}

pub const DEFAULT_PR_LANGUAGE: &str = "English";

fn deserialize_input_names<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Vec::<serde_yaml::Value>::deserialize(deserializer)?
        .into_iter()
        .map(|value| match value {
            serde_yaml::Value::String(name) => Ok(name),
            _ => Err(serde::de::Error::custom("input names must be strings")),
        })
        .collect()
}

fn deserialize_return_labels<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Vec::<serde_yaml::Value>::deserialize(deserializer)?
        .into_iter()
        .map(|value| match value {
            serde_yaml::Value::String(label) => Ok(label),
            _ => Err(serde::de::Error::custom("return labels must be strings")),
        })
        .collect()
}

fn deserialize_call_arguments<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<IndexMap<String, String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let values = Option::<IndexMap<String, serde_yaml::Value>>::deserialize(deserializer)?;
    values
        .map(|values| {
            values
                .into_iter()
                .map(|(key, value)| match value {
                    serde_yaml::Value::String(value) => Ok((key, value)),
                    _ => Err(serde::de::Error::custom(format!(
                        "with argument '{key}' must be a string"
                    ))),
                })
                .collect()
        })
        .transpose()
}
pub const DEFAULT_PLAN_LANGUAGE: &str = "English";

/// Default global budgeted graph-transition ceiling ("G") when neither an
/// explicit CLI flag nor a workflow config `max_retries` is set.
///
/// Lives here (rather than in the CLI-only `cli` module) because this file is
/// shared by both the `cruise` binary and the `cruise` library crate (used by
/// the `WebUI`), and [`resolve_effective_max_retries`] must be callable from
/// both.
pub const DEFAULT_MAX_RETRIES: usize = 3;

/// A shell command checked after a prompt succeeds.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QualityGateConfig {
    pub command: String,
    /// Final checks performed by this command, shown literally in the prompt.
    #[serde(
        default,
        deserialize_with = "deserialize_gate_covers",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub covers: Vec<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout: Option<String>,
    /// Nonzero exit codes that stop the step without retrying its prompt.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub stop_exit_codes: Option<Vec<u8>>,
}

fn deserialize_gate_covers<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<String>, D::Error> {
    let serde_yaml::Value::Sequence(checks) = serde_yaml::Value::deserialize(deserializer)? else {
        return Err(serde::de::Error::custom("covers must be a list of strings"));
    };
    checks
        .into_iter()
        .map(|check| match check {
            serde_yaml::Value::String(text) => Ok(text),
            _ => Err(serde::de::Error::custom("covers entries must be strings")),
        })
        .collect()
}

// An omitted field is optional, but an explicitly present field must have its
// declared type. This keeps YAML validation aligned with the published schema.
fn deserialize_present<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// Nested language configuration (new style).
#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq)]
pub struct LanguagesConfig {
    /// Language for built-in PR title/body generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<String>,

    /// Language for built-in planning prompts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
}

/// Whether a workflow language default can fill this side.
///
/// Legacy keys override defaults only for their corresponding language.
pub(crate) fn language_default_applies(configured: Option<&str>, legacy: Option<&str>) -> bool {
    configured.is_none() && legacy.is_none()
}

/// Agent permission mode for prompt steps.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    /// No workspace mutation tools or shell.
    ReadOnly,
    /// Direct edit/write/patch tools, no shell.
    Edit,
    /// Full permissions (existing behavior).
    #[default]
    Full,
}

/// Top-level workflow configuration.
///
/// `computer_use` defaults to `false` and controls access to jcode's macOS
/// desktop-control tool for prompt turns. Per-step prompt settings can override
/// this default.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "workflow configuration flags represent independent settings"
)]
pub struct WorkflowConfig {
    /// Required string arguments supplied by a `workflow_call`.
    #[serde(
        default,
        deserialize_with = "deserialize_input_names",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub inputs: Vec<String>,
    /// Return labels declared by a called workflow.
    #[serde(
        default,
        deserialize_with = "deserialize_return_labels",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub returns: Vec<String>,
    /// LLM invocation command (e.g. `["claude", "--model", "{model}", "-p"]`).
    ///
    /// Mutually exclusive with `sdk` (validated by [`validate_sdk`]). Defaults
    /// to empty; omitting both `command` and `sdk` runs prompts on the default
    /// `jcode` backend.
    #[serde(default)]
    pub command: Vec<String>,

    /// SDK to drive prompt execution instead of an external `command`.
    /// Mutually exclusive with `command`. Accepted values (validated by
    /// [`validate_sdk`]):
    ///
    /// - `"jcode"` — drives prompts through the official `jcode-sdk`, which
    ///   starts the jcode API bridge using credentials from the user's jcode
    ///   home. `model` / `plan_model` / per-step `model` are `provider/model`
    ///   references in jcode's provider/model namespace, with an optional
    ///   `:effort` suffix. Every actual jcode prompt requires an effective
    ///   Cruise model; an unset value is an error, not a fallback to jcode's
    ///   configured default.
    ///
    /// Omitting both `sdk` and `command` also runs prompts on `jcode`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk: Option<String>,

    /// Default model for prompt steps (e.g. "sonnet"). Per-step model overrides this.
    /// A list uses its first entry as the primary model; the remaining entries are
    /// fallback candidates. Under a command default, strings retain
    /// the legacy first-only behavior; object entries enable mixed-backend selection.
    /// `plan_model` follows the same rules.
    pub model: Option<ModelSpec>,

    /// Subagent model; plain model strings resolve in the jcode backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_model: Option<ModelEntry>,

    /// Model or candidate list for the built-in plan step (falls back to `model`).
    /// Candidate objects may override the effective backend for this candidate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_model: Option<ModelSpec>,

    /// Model for advisor prompts, falling back to `plan_model` and `model`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub advisor_model: Option<ModelSpec>,

    /// Global budgeted graph-transition ceiling; CLI `--max-retries` overrides;
    /// defaults to [`DEFAULT_MAX_RETRIES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<usize>,

    /// Whether SDK-mode planning drives the plan through the interactive custom
    /// tools (`submit_plan` / `update_plan` / `ask_user`).
    ///
    /// When `true` (the default) the planning agent persists and edits the plan
    /// via those tools. When `false`, planning instead embeds the target plan
    /// file path in the prompt and asks the agent to write `plan.md` directly —
    /// exactly like the `command` backend (the file is read back afterward,
    /// falling back to the agent's captured output if it was not written). No
    /// custom tools are registered in that mode.
    /// Has no effect with a top-level `command:` backend, which is always file-based;
    /// it does apply to the default `jcode` backend a config gets by naming neither
    /// `command` nor `sdk`. A planning chain with candidate-level `command` entries
    /// requires this to be `false`.
    #[serde(default = "default_true")]
    pub interactive_planning: bool,

    /// Deprecated: use `languages.pr` instead. Kept for backward compatibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_language: Option<String>,

    /// Deprecated: use `languages.plan` instead. Kept for backward compatibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_language: Option<String>,

    /// New-style nested language configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub languages: Option<LanguagesConfig>,

    /// Optional template for the generated commit subject.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_message_template: Option<String>,
    /// Optional template for the generated pull request body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_body_template: Option<String>,

    /// Automatically commit, push, and create a pull request after a successful
    /// worktree run. When false, the session completes without PR processing;
    /// the worktree and its artifacts are retained. Defaults to `true`.
    #[serde(default = "default_true")]
    pub create_pr: bool,

    /// Remove the local git worktree and its branch automatically after the PR
    /// is created. Defaults to `false` (non-destructive). Only applies to
    /// worktree-mode sessions that successfully created a PR.
    #[serde(default)]
    pub cleanup_after_pr: bool,
    /// Execute the workflow directly in the current directory for direct plan
    /// entry points: `cruise <input>`, `cruise plan`, `cruise --plan`, and
    /// `WebUI` Create & plan for a Directory source. Defaults to `false`;
    /// `--no-force-exec` opts out for one CLI invocation. In `WebUI`, use Create draft to plan.
    #[serde(default)]
    pub force_exec: bool,

    /// Whether prompt turns may use jcode's macOS desktop-control tool.
    /// Defaults to `false`; only the jcode backend can enable it.
    #[serde(default)]
    pub computer_use: bool,

    /// Default permission mode for prompt steps.
    #[serde(default)]
    pub permission: PermissionMode,
    /// Default prompt tool restrictions. Explicit empty values override defaults files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disallowed_tools: Option<Vec<crate::tool_policy::ToolRestriction>>,

    /// Environment variables applied to all steps.
    #[serde(default)]
    pub env: HashMap<String, String>,

    /// Group definitions. Groups share if conditions and `max_retries`.
    #[serde(default)]
    pub groups: HashMap<String, GroupConfig>,

    /// Step definitions. `IndexMap` preserves YAML key order.
    pub steps: IndexMap<String, StepConfig>,

    /// Steps to run after PR creation. Same format as `steps`.
    #[serde(default, rename = "after-pr")]
    pub after_pr: IndexMap<String, StepConfig>,

    /// Human-readable description displayed alongside the file name in config selectors
    /// (CLI and `WebUI` both read this via [`crate::yaml_metadata::extract_one_line_description`],
    /// which parses the full `WorkflowConfig` first and falls back to a raw re-parse only
    /// when that fails). Kept as a real field (rather than derived purely from YAML text)
    /// so it round-trips when a config is persisted back to YAML, e.g. into a session's
    /// `config.yaml` snapshot (see `src/plan_cmd.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Retryable-failure policy for the jcode SDK. Optional: with no explicit
    /// `retry:` block or workflow-level model array with fallback entries,
    /// cruise keeps its historical behavior (same-model retries of provider
    /// rate limits only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryConfig>,
    /// Time limits for planning-time formal verification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal_verify: Option<FormalVerifyConfig>,

    /// MCP servers made available to jcode prompt runs. Rejected with the
    /// `command` backend.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub mcp_servers: McpServers,

    /// Declared workflow flags (user-resolved on/off switches for step chunks).
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub flags: IndexMap<String, FlagConfig>,
}

/// A declared workflow flag. Intentionally has no default value.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct FlagConfig {
    /// Human-readable description shown when asking for the value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Make this flag control the host-owned Quint review boundary.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub quint_review: bool,
}

/// A value represented by either one string or a list of strings.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum StringOrVec {
    Single(String),
    Multiple(Vec<String>),
}

/// One model-list element, retaining its original serialized representation.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum ModelEntry {
    String(String),
    SdkModel(SdkModel),
}

/// Scheduled model entry, optionally selecting a candidate-specific backend.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SdkModel {
    #[serde(
        default,
        deserialize_with = "deserialize_present_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub sdk: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_present_command",
        skip_serializing_if = "Option::is_none"
    )]
    pub command: Option<Vec<String>>,
    pub model: String,
    #[serde(
        default,
        deserialize_with = "deserialize_disabled_during",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub disabled_during: Vec<String>,
}

fn deserialize_present_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

fn deserialize_present_command<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error> {
    Vec::<String>::deserialize(deserializer).map(Some)
}

fn deserialize_disabled_during<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<String>, D::Error> {
    let windows = Vec::<String>::deserialize(deserializer)?;
    if windows.is_empty() {
        return Err(serde::de::Error::custom(
            "disabled_during must not be empty",
        ));
    }
    Ok(windows)
}

impl ModelEntry {
    #[must_use]
    pub fn model(&self) -> &str {
        match self {
            Self::String(model) => model,
            Self::SdkModel(entry) => &entry.model,
        }
    }
}

impl From<String> for ModelEntry {
    fn from(model: String) -> Self {
        Self::String(model)
    }
}

impl From<&str> for ModelEntry {
    fn from(model: &str) -> Self {
        Self::String(model.to_owned())
    }
}

impl StringOrVec {
    /// Return the configured strings as a borrowed slice.
    #[must_use]
    pub fn as_slice(&self) -> &[String] {
        match self {
            Self::Single(value) => std::slice::from_ref(value),
            Self::Multiple(values) => values,
        }
    }
}

impl From<String> for StringOrVec {
    fn from(value: String) -> Self {
        Self::Single(value)
    }
}

impl From<&str> for StringOrVec {
    fn from(value: &str) -> Self {
        Self::Single(value.to_string())
    }
}

/// A workflow-level model, accepted as either one model reference or an
/// ordered primary-plus-fallback list.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum ModelSpec {
    /// One model reference.
    Single(String),
    /// The first model is primary; later entries are fallbacks in order.
    Multiple(Vec<ModelEntry>),
}

impl ModelSpec {
    /// Return the primary model reference, if one was configured.
    #[must_use]
    pub fn primary(&self) -> Option<&str> {
        match self {
            Self::Single(model) => Some(model),
            Self::Multiple(models) => models.first().map(ModelEntry::model),
        }
    }

    /// Validate model-list objects for the field that owns this specification.
    ///
    /// Backend overrides are available only for `model` and `plan_model`;
    /// advisor objects retain their SDK-only scheduling shape.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported backends, invalid command argv, blank
    /// models, or invalid `disabled_during` windows.
    pub fn validate(&self, field: &str) -> crate::error::Result<()> {
        use crate::error::CruiseError;

        let allows_backend_override = matches!(field, "model" | "plan_model");
        if let Self::Multiple(entries) = self {
            for (index, entry) in entries.iter().enumerate() {
                let ModelEntry::SdkModel(entry) = entry else {
                    continue;
                };
                let invalid = |reason: &str| {
                    CruiseError::InvalidStepConfig(format!("`{field}[{index}]`: {reason}"))
                };
                if !allows_backend_override && entry.sdk.is_some() {
                    return Err(invalid(
                        "SDK-qualified model objects are unsupported; use a plain model string",
                    ));
                }
                if !allows_backend_override && entry.command.is_some() {
                    return Err(invalid(
                        "backend overrides are supported only for `model` and `plan_model` candidates",
                    ));
                }
                if entry.sdk.is_some() && entry.command.is_some() {
                    return Err(invalid("`sdk` and `command` are mutually exclusive"));
                }
                if let Some(sdk) = &entry.sdk {
                    validate_sdk_name(sdk, &format!("{field}[{index}].sdk"))?;
                }
                if let Some(command) = &entry.command {
                    if command.is_empty() || command[0].trim().is_empty() {
                        return Err(invalid("`command` must contain a nonblank executable"));
                    }
                    if command.iter().any(|argument| argument.contains('\0')) {
                        return Err(invalid("`command` arguments must not contain NUL"));
                    }
                }
                if entry.model.trim().is_empty() {
                    return Err(CruiseError::InvalidStepConfig(format!(
                        "`{field}[{index}].model` must not be blank"
                    )));
                }
                if !allows_backend_override && entry.disabled_during.is_empty() {
                    return Err(invalid(
                        "object must set `disabled_during`; use a plain string otherwise",
                    ));
                }
                for (window_index, window) in entry.disabled_during.iter().enumerate() {
                    crate::model_schedule::parse_time_window(window).map_err(|error| {
                        CruiseError::InvalidStepConfig(format!(
                            "`{field}[{index}].disabled_during[{window_index}]`: {error}"
                        ))
                    })?;
                }
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn has_time_windows(&self) -> bool {
        matches!(self, Self::Multiple(entries) if entries.iter().any(|entry| matches!(entry, ModelEntry::SdkModel(entry) if !entry.disabled_during.is_empty())))
    }

    /// Whether this spec opts into ordered candidate selection rather than
    /// legacy command-mode first-only routing.
    #[must_use]
    pub fn uses_candidate_backends(&self, default_is_command: bool) -> bool {
        matches!(self, Self::Multiple(entries) if entries.iter().any(|entry| match entry {
            ModelEntry::String(_) => false,
            ModelEntry::SdkModel(entry) => {
                entry.sdk.is_some() || entry.command.is_some() || default_is_command
            }
        }))
    }

    /// Whether any effective candidate resolves to the command backend.
    #[must_use]
    pub fn includes_command(&self, default_is_command: bool) -> bool {
        match self {
            Self::Single(_) => default_is_command,
            Self::Multiple(entries) if entries.is_empty() => default_is_command,
            Self::Multiple(entries) => entries.iter().any(|entry| match entry {
                ModelEntry::SdkModel(entry) if entry.command.is_some() => true,
                ModelEntry::SdkModel(entry) if entry.sdk.is_some() => false,
                ModelEntry::String(_) | ModelEntry::SdkModel(_) => default_is_command,
            }),
        }
    }
}

/// Skip condition: static boolean or a variable reference.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(untagged)]
pub enum SkipCondition {
    /// Always skip (true) or never skip (false).
    Static(bool),
    /// Skip if the named variable resolves to "true".
    Variable(String),
}

/// Per-step configuration. All fields are optional.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct StepConfig {
    /// Commands that must pass after a successful prompt.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub quality_gates: Option<Vec<QualityGateConfig>>,
    /// Model to use (prompt steps only).
    pub model: Option<String>,

    /// Per-prompt override for the workflow subagent model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_model: Option<ModelEntry>,

    /// Inline prompt body (prompt steps only; use `prompt` or `prompt_file`).
    pub prompt: Option<String>,
    /// Allow this prompt step to create commits or otherwise advance Git HEAD.
    /// Defaults to `false`; false values are omitted when serialized.
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_commit: bool,

    /// Run this top-level prompt as a read-only advisor.
    #[serde(default, skip_serializing_if = "is_false")]
    pub advisor: bool,

    /// Per-prompt override for the workflow-level computer-use setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer_use: Option<bool>,
    /// Request Linux jcode Bubblewrap for this prompt or github-review step;
    /// runs unconfined with a warning when Bubblewrap is unavailable.
    /// False values are omitted when serialized.
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_bubblewrap: bool,

    /// Per-prompt override for the workflow-level permission mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<PermissionMode>,
    /// Additional prompt-only restrictions, unioned with workflow defaults.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disallowed_tools: Vec<crate::tool_policy::ToolRestriction>,

    /// Message displayed to the user before this step runs (prompt steps only).
    pub instruction: Option<String>,

    /// Plan file path to display as context in option steps.
    pub plan: Option<String>,

    /// List of choices (option steps only).
    pub option: Option<Vec<OptionItem>>,

    /// Shell command(s) to run (command steps only).
    pub command: Option<StringOrVec>,

    /// Accepted terminal exit codes for a command step.
    ///
    /// When present, the list must be non-empty, unique, and include `0`.
    /// Accepted nonzero codes still set `{prev.success}` to `false`.
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub accepted_exit_codes: Option<Vec<u8>>,

    /// Named prompt/command steps executed concurrently, joined as one step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel: Option<IndexMap<String, StepConfig>>,

    /// Explicit next step name, overriding sequential order.
    pub next: Option<String>,

    /// Label returned to the calling workflow instead of a local next step.
    #[serde(default, rename = "return", skip_serializing_if = "Option::is_none")]
    pub return_label: Option<String>,

    /// Skip condition: static bool or variable reference.
    pub skip: Option<SkipCondition>,

    /// Guards inherited from enclosing workflow calls, evaluated before this step's guards.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub call_guards: Vec<CallGuard>,

    /// Whether this step runs when any listed workflow flag is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flag: Option<StringOrVec>,

    /// Pre-execution condition: skip the step unless the workspace satisfies the rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<WhenCondition>,

    /// Conditional execution rule.
    #[serde(rename = "if")]
    pub if_condition: Option<IfCondition>,

    /// Per-step timeout. Plain digits = seconds, "Nm" = minutes, "Nh" = hours.
    /// Example: "30", "5m", "1h".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,

    /// Environment variables applied to this step (overrides top-level env).
    #[serde(default)]
    pub env: HashMap<String, String>,

    /// Group this step belongs to.
    pub group: Option<String>,

    /// Reference to another cruise workflow YAML file to inline at compile/load time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_call: Option<String>,

    /// Lexically scoped arguments for a `workflow_call`, resolved at load time.
    #[serde(
        default,
        rename = "with",
        deserialize_with = "deserialize_call_arguments",
        skip_serializing_if = "Option::is_none"
    )]
    pub with: Option<IndexMap<String, String>>,

    /// Mapping from called workflow return labels to parent steps.
    #[serde(
        default,
        deserialize_with = "deserialize_call_arguments",
        skip_serializing_if = "Option::is_none"
    )]
    pub on_return: Option<IndexMap<String, String>>,

    /// Path or supported GitHub blob/raw URL whose contents become `prompt`.
    /// Absolute, `~`-prefixed, or relative to the directory of the config file
    /// that declares the step (a bare file name means "next to the config file").
    /// Resolved and inlined at load time by
    /// `workflow_call::resolve_workflow_calls*`; always `None` afterwards.
    #[serde(
        default,
        deserialize_with = "deserialize_prompt_file",
        skip_serializing_if = "Option::is_none"
    )]
    pub prompt_file: Option<String>,

    /// Session artifact file receiving the final output of a prompt step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_file: Option<String>,

    /// Opt-in GitHub review bot loop (after-pr only).
    #[serde(
        default,
        rename = "github-review",
        skip_serializing_if = "Option::is_none"
    )]
    pub github_review: Option<GitHubReviewConfig>,
    /// Native final after-PR squash merge action (workflow-owned; never an LLM step).
    #[serde(
        default,
        rename = "squash-merge",
        skip_serializing_if = "Option::is_none"
    )]
    pub squash_merge: Option<bool>,
}

/// Configuration of the `github-review` step.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReviewerScope {
    #[default]
    Bots,
    All,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct GitHubReviewConfig {
    /// Bot logins whose review of the current head is awaited.
    #[serde(default)]
    pub bots: Vec<String>,
    /// Scope of review authors to consider.
    #[serde(default)]
    pub reviewers: ReviewerScope,
    /// Maximum number of loop iterations (default 3).
    #[serde(
        rename = "max-iterations",
        default = "default_github_review_iterations"
    )]
    pub max_iterations: usize,
}

fn default_github_review_iterations() -> usize {
    3
}

fn deserialize_prompt_file<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // YAML uses `~` for null, but prompt_file reserves that spelling for the
    // user's home directory. Missing fields still use the serde default above.
    Ok(Option::<String>::deserialize(deserializer)?.or_else(|| Some("~".to_string())))
}

/// A single item in an option step.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct OptionItem {
    /// Selector label shown in the menu.
    pub selector: Option<String>,

    /// Free-text input label (shows a text prompt when selected).
    #[serde(rename = "text-input")]
    pub text_input: Option<String>,

    /// Step to go to when this item is selected.
    ///
    /// `None` falls back to the step's own `next`, then to the following step
    /// in declaration order; it only ends the workflow when neither exists.
    pub next: Option<String>,

    /// Label returned to the calling workflow when this item is selected.
    #[serde(default, rename = "return", skip_serializing_if = "Option::is_none")]
    pub return_label: Option<String>,
}

/// Action to take when no workspace file changes are detected after a step.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NoFileChangesAction {
    /// `no-file-changes: retry` -- re-execute the current step.
    Retry,
    /// `no-file-changes: failed` -- abort the workflow with an error.
    Failed,
}

/// Action for recoverable step failures (timeout, unaccepted non-zero exit, prompt error).
/// Required-command failures are fatal and do not follow `if.fail`.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(untagged)]
pub enum FailAction {
    /// `if.fail: step-name` -- jump to the named step.
    Goto(String),
    /// `if.fail: { retry: true }` -- retry the current step.
    Detailed(FailDetailed),
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct FailDetailed {
    #[serde(default)]
    pub retry: bool,
}

/// Conditional execution rule.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct IfCondition {
    /// Jump to the named step when workspace files change during this step.
    #[serde(rename = "file-changed")]
    pub file_changed: Option<String>,
    /// Jump to this step when the git HEAD commit changes during execution.
    #[serde(rename = "head-changed")]
    pub head_changed: Option<String>,

    /// Action to take when no workspace file changes are detected after this step.
    #[serde(rename = "no-file-changes")]
    pub no_file_changes: Option<NoFileChangesAction>,

    /// Failure handler. Either a step name (jump) or `{ retry: true }`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fail: Option<FailAction>,
}

/// Pre-execution condition: skip the step unless the workspace satisfies the rule.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct WhenCondition {
    /// Skip the step if no file matches the given glob (relative to the workflow working dir).
    /// Variable references in the glob string are resolved via `VariableStore::resolve()`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exists: Option<String>,
}

/// Pre-execution guards inherited from a workflow call.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct CallGuard {
    pub skip: Option<SkipCondition>,
    pub when: Option<WhenCondition>,
}

/// Group configuration for grouping related steps.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct GroupConfig {
    /// Conditional execution rule applied to the entire group.
    #[serde(rename = "if")]
    pub if_condition: Option<IfCondition>,

    /// Maximum number of retries for this group before skipping.
    pub max_retries: Option<usize>,

    /// Steps that belong to this group (new explicit-block style).
    #[serde(default)]
    pub steps: IndexMap<String, StepConfig>,
}

fn default_true() -> bool {
    true
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if callbacks receive a field reference"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

/// Settings for planning-time formal verification.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormalVerifyConfig {
    /// Per-command model checking timeout in seconds, from 1 through 86400.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_check_timeout_seconds: Option<u64>,
}

/// Default `retry.base_delay_ms`.
fn default_base_delay_ms() -> u64 {
    500
}

/// Default `retry.max_delay_ms`.
fn default_max_delay_ms() -> u64 {
    300_000
}

/// How SDK backends handle retryable failures and choose fallback models.
///
/// Declaring `retry:`, or using a workflow-level model array with fallback
/// entries, enables retry policy in [`crate::retry`]. The budget for prompt
/// retries comes from `--rate-limit-retries`; [`WorkflowConfig::max_retries`]
/// is the separate workflow loop limit. Devin can retry a proven effect-free
/// refusal on the same model without a policy, using the default delay cap.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RetryConfig {
    /// First backoff step in milliseconds; doubles per attempt up to an 8s
    /// ceiling, then jittered down by up to 25%.
    #[serde(default = "default_base_delay_ms")]
    pub base_delay_ms: u64,

    /// Longest delay Cruise will wait before a retry under this policy.
    /// Jcode compares its computed backoff or clamped `Retry-After` to this
    /// cap. Devin compares the full explicit reset delay without clamping
    /// or substituting backoff, and waits only when no permitted fallback
    /// is usable for a proven effect-free refusal.
    #[serde(default = "default_max_delay_ms")]
    pub max_delay_ms: u64,

    /// Whether a retryable failure may switch to a fallback model. This does
    /// not disable same-model retries or startup filtering on windows and
    /// cooldowns. Jcode-only arrays retain their legacy auto-enable behavior.
    #[serde(default = "default_true")]
    pub model_fallback: bool,

    /// Devin ACP only, default off: allow switching after an unproven quiet
    /// usage-limit refusal in a fresh session with an unchanged working tree
    /// and a reaped process. The prompt may have run silently, so enabling
    /// this accepts possible duplicate execution. Proven effect-free refusals
    /// do not require this opt-in, which never allows a same-model resend.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub devin_prompt_limit_resend: bool,

    /// Fallback chains keyed by `provider/model`, `provider/*`, a bare model
    /// name, or `default`, each listing the model references to try next.
    /// A `provider/*` entry keeps the failing model id and swaps only the
    /// provider.
    #[serde(default)]
    pub fallback_chains: HashMap<String, Vec<String>>,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            base_delay_ms: default_base_delay_ms(),
            max_delay_ms: default_max_delay_ms(),
            model_fallback: default_true(),
            devin_prompt_limit_resend: false,
            fallback_chains: HashMap::new(),
        }
    }
}

/// Workflow-level MCP servers, keyed by server name. `IndexMap` keeps YAML
/// order and gives deterministic output for backend configuration.
pub type McpServers = IndexMap<String, McpServerConfig>;

/// MCP transport named in workflow configuration.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum McpTransport {
    Stdio,
    Http,
    Sse,
}

/// One MCP server as represented in workflow configuration.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    /// `stdio` (default when omitted), `http`, or `sse`.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<McpTransport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub env: IndexMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub headers: IndexMap<String, String>,
}

impl McpServerConfig {
    #[must_use]
    pub fn transport(&self) -> McpTransport {
        self.transport.unwrap_or(McpTransport::Stdio)
    }

    /// Normalized backend JSON always includes an explicit transport type.
    /// Empty `args`, `env`, and `headers` are omitted.
    #[must_use]
    pub(crate) fn to_backend_json(&self) -> serde_json::Value {
        let mut value = serde_json::Map::new();
        value.insert("type".to_string(), serde_json::json!(self.transport()));
        if let Some(command) = &self.command {
            value.insert("command".to_string(), serde_json::json!(command));
        }
        if !self.args.is_empty() {
            value.insert("args".to_string(), serde_json::json!(self.args));
        }
        if !self.env.is_empty() {
            value.insert("env".to_string(), string_map_to_backend_json(&self.env));
        }
        if let Some(url) = &self.url {
            value.insert("url".to_string(), serde_json::json!(url));
        }
        if !self.headers.is_empty() {
            value.insert(
                "headers".to_string(),
                string_map_to_backend_json(&self.headers),
            );
        }
        serde_json::Value::Object(value)
    }
}

fn string_map_to_backend_json(values: &IndexMap<String, String>) -> serde_json::Value {
    serde_json::Value::Object(
        values
            .iter()
            .map(|(key, value)| (key.clone(), serde_json::json!(value)))
            .collect(),
    )
}

fn normalize_language(value: Option<&str>, default: &str) -> String {
    let trimmed = value.map_or("", str::trim);
    if trimmed.is_empty() {
        default.to_string()
    } else {
        trimmed.to_string()
    }
}

impl WorkflowConfig {
    /// Effective `interactive_planning`.
    #[must_use]
    pub fn interactive_planning(&self) -> bool {
        self.interactive_planning
    }

    /// Effective timeout for each model-checking command.
    #[must_use]
    pub fn formal_verify_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.formal_verify
                .as_ref()
                .and_then(|c| c.model_check_timeout_seconds)
                .unwrap_or(900),
        )
    }

    /// Effective `cleanup_after_pr`.
    #[must_use]
    pub fn cleanup_after_pr(&self) -> bool {
        self.cleanup_after_pr
    }

    /// Effective `force_exec`.
    #[must_use]
    pub fn force_exec(&self) -> bool {
        self.force_exec
    }

    /// Effective `computer_use`.
    #[must_use]
    pub fn computer_use(&self) -> bool {
        self.computer_use
    }

    /// Effective `permission`.
    #[must_use]
    pub fn permission(&self) -> PermissionMode {
        self.permission
    }

    /// Workflow restrictions, or an empty slice when unspecified.
    #[must_use]
    pub fn disallowed_tools(&self) -> &[crate::tool_policy::ToolRestriction] {
        self.disallowed_tools.as_deref().unwrap_or_default()
    }
}

impl WorkflowConfig {
    /// Parse a workflow config from a YAML string.
    ///
    /// # Errors
    ///
    /// Returns an error if the YAML is invalid or does not match the expected schema.
    pub fn from_yaml(yaml: &str) -> Result<Self, serde_yaml::Error> {
        serde_yaml::from_str(yaml)
    }

    /// Derive fallback policy for arrays, keeping the explicit policy for
    /// ordered command lists and lists that can dispatch to Devin.
    fn resolve_model_fallbacks(&mut self) {
        let model_specs = [
            self.model.as_ref(),
            self.plan_model.as_ref(),
            self.advisor_model.as_ref(),
        ];
        if !model_specs.iter().any(|spec| {
            spec.as_ref()
                .is_some_and(|spec| matches!(spec, ModelSpec::Multiple(models) if models.len() > 1))
        }) {
            return;
        }

        let base_is_command = self.sdk.is_none() && !self.command.is_empty();
        let has_ordered_commands = model_specs[..2].iter().flatten().any(|spec| {
            spec.uses_candidate_backends(base_is_command) && spec.includes_command(base_is_command)
        });
        let executor = crate::executor::Executor::new(self.sdk.as_deref(), &self.command);
        let has_devin = model_specs
            .into_iter()
            .flatten()
            .any(|spec| executor.step_includes_devin(None, Some(spec)));
        let retry = self.retry.get_or_insert_with(RetryConfig::default);
        if !has_ordered_commands && !has_devin {
            retry.model_fallback = true;
        }
    }

    /// Resolve the effective PR language.
    ///
    /// After [`WorkflowConfig::apply_env_overrides`], precedence is
    /// `CRUISE_LANGUAGE_PR` > `languages.pr` > `pr_language` > locale >
    /// default (`English`).
    /// Blank/whitespace values fall back to the default.
    #[must_use]
    pub fn effective_pr_language(&self) -> String {
        let from_new = self.languages.as_ref().and_then(|l| l.pr.as_deref());
        let from_old = self.pr_language.as_deref();
        normalize_language(from_new.or(from_old), DEFAULT_PR_LANGUAGE)
    }

    /// Resolve the effective planning language.
    ///
    /// After [`WorkflowConfig::apply_env_overrides`], precedence is
    /// `CRUISE_LANGUAGE_PLAN` > `languages.plan` > `plan_language` > locale >
    /// default (`English`).
    /// Blank/whitespace values fall back to the default.
    #[must_use]
    pub fn effective_plan_language(&self) -> String {
        let from_new = self.languages.as_ref().and_then(|l| l.plan.as_deref());
        let from_old = self.plan_language.as_deref();
        normalize_language(from_new.or(from_old), DEFAULT_PLAN_LANGUAGE)
    }

    /// Return warnings for deprecated language fields.
    ///
    /// Warnings are returned as plain messages; callers should prefix with
    /// `warning: ` and emit to stderr (e.g. `eprintln!`). This keeps the method
    /// testable without side effects.
    #[must_use]
    pub fn deprecated_language_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        let new_pr = self.languages.as_ref().and_then(|l| l.pr.as_deref());
        let new_plan = self.languages.as_ref().and_then(|l| l.plan.as_deref());

        if self.pr_language.is_some() {
            warnings.push("'pr_language' is deprecated; use 'languages.pr' instead".to_string());
        }
        if self.plan_language.is_some() {
            warnings
                .push("'plan_language' is deprecated; use 'languages.plan' instead".to_string());
        }
        if self.pr_language.is_some() && new_pr.is_some() {
            warnings.push("'pr_language' is ignored because 'languages.pr' is set".to_string());
        }
        if self.plan_language.is_some() && new_plan.is_some() {
            warnings.push("'plan_language' is ignored because 'languages.plan' is set".to_string());
        }

        warnings
    }
}

/// Built-in default workflow config YAML, embedded at compile time.
///
/// Single source: `builtin/tdd.yaml`. Editing that file changes the
/// built-in default shipped to users with no config file.
pub const BUILTIN_CONFIG_YAML: &str = include_str!("../builtin/tdd.yaml");

impl WorkflowConfig {
    /// Apply environment variable overrides and locale-derived language defaults.
    ///
    /// # Errors
    ///
    /// Returns an error if a boolean env var has a value other than
    /// `true`, `false`, `1`, or `0`.
    pub fn apply_env_overrides(&mut self) -> crate::error::Result<()> {
        self.apply_env_overrides_with(ConfigEnv::Process)
    }

    /// Apply workflow overrides from the supplied source and locale defaults.
    ///
    /// # Errors
    ///
    /// Returns an error if an override has an invalid value.
    pub fn apply_env_overrides_with(&mut self, env: ConfigEnv<'_>) -> crate::error::Result<()> {
        let mut values = Vec::new();
        for key in crate::config_env::WORKFLOW_ENV_KEYS {
            if let Some(raw) = env.get(key.var)
                && let Some(value) = crate::config_env::parse_override(key.var, key.kind, &raw)?
            {
                values.push((key, value));
            }
        }
        let has_sdk = values.iter().any(|(key, _)| key.var == "CRUISE_SDK");
        let has_command = values.iter().any(|(key, _)| key.var == "CRUISE_COMMAND");
        let explicit_fallback = values.iter().any(|(key, value)| {
            key.var == "CRUISE_RETRY_MODEL_FALLBACK"
                || (key.var == "CRUISE_RETRY" && value.get("model_fallback").is_some())
        });
        if has_sdk && has_command {
            return Err(crate::error::CruiseError::Other(
                "CRUISE_SDK and CRUISE_COMMAND are mutually exclusive; set only one".into(),
            ));
        }
        // Typed conversion can fail too, so make the entire operation atomic.
        let mut updated = self.clone();
        for (key, value) in values {
            (key.set)(&mut updated, value).map_err(|error| {
                crate::error::CruiseError::Other(format!("override for {}: {error}", key.path))
            })?;
        }
        if has_sdk {
            updated.command.clear();
        } else if has_command && !updated.command.is_empty() {
            updated.sdk = None;
        }
        *self = updated;

        // Infer languages only when neither the new nor deprecated field was
        // explicitly configured. Environment overrides above take precedence.
        let languages = self.languages.as_ref();
        if (languages.and_then(|l| l.pr.as_ref()).is_none() && self.pr_language.is_none()
            || languages.and_then(|l| l.plan.as_ref()).is_none() && self.plan_language.is_none())
            && let Some(language) = infer_language_from_locale()
        {
            let languages = self.languages.get_or_insert_with(LanguagesConfig::default);
            if languages.pr.is_none() && self.pr_language.is_none() {
                languages.pr = Some(language.clone());
            }
            if languages.plan.is_none() && self.plan_language.is_none() {
                languages.plan = Some(language);
            }
        }

        let fallback = explicit_fallback
            .then(|| self.retry.as_ref().map(|retry| retry.model_fallback))
            .flatten();
        self.resolve_model_fallbacks();
        if let Some(fallback) = fallback
            && let Some(retry) = self.retry.as_mut()
        {
            retry.model_fallback = fallback;
        }
        Ok(())
    }
}

fn infer_language_from_locale() -> Option<String> {
    // Locale precedence follows POSIX semantics: once the first non-empty
    // variable is selected, an unsupported value must not fall through to a
    // lower-priority variable.
    let locale = crate::i18n::resolve::posix_locale_var()?;
    locale_to_language_name(&locale)
}

fn locale_to_language_name(locale: &str) -> Option<String> {
    let language = locale
        .trim()
        .split([':', '.', '@', '_', '-'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();

    let language_name = match language.as_str() {
        "en" => "English",
        "ja" => "Japanese",
        "zh" => "Chinese",
        "ko" => "Korean",
        "de" => "German",
        "fr" => "French",
        "es" => "Spanish",
        "pt" => "Portuguese",
        "it" => "Italian",
        "ru" => "Russian",
        "nl" => "Dutch",
        "sv" => "Swedish",
        "pl" => "Polish",
        "tr" => "Turkish",
        "vi" => "Vietnamese",
        "th" => "Thai",
        "id" => "Indonesian",
        "ar" => "Arabic",
        "hi" => "Hindi",
        "uk" => "Ukrainian",
        "cs" => "Czech",
        "da" => "Danish",
        "fi" => "Finnish",
        "nb" | "no" => "Norwegian",
        "hu" => "Hungarian",
        "el" => "Greek",
        "he" => "Hebrew",
        "ro" => "Romanian",
        _ => return None,
    };
    Some(language_name.to_string())
}

/// Validate conditional transitions and no-file-changes usage across steps and groups.
///
/// Enforces:
/// - `if.head-changed` at group level is rejected.
/// - `if.head-changed` cannot coexist with `if.file-changed` or `if.no-file-changes`.
/// - `if.no-file-changes` in `after-pr` steps is rejected.
///
/// # Errors
///
/// Returns an error if any validation rule is violated.
pub fn validate_if_conditions(config: &WorkflowConfig) -> crate::error::Result<()> {
    use crate::error::CruiseError;

    for (group_name, group) in &config.groups {
        if let Some(if_cond) = &group.if_condition {
            if if_cond.head_changed.is_some() {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "group '{group_name}' uses if.head-changed, which is not supported at the group level",
                )));
            }
            if if_cond.fail.is_some() {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "group '{group_name}' uses if.fail, which is not supported at the group level",
                )));
            }
            if if_cond.no_file_changes.is_some() {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "group '{group_name}' uses if.no-file-changes, which is not supported at the group level",
                )));
            }
        }
    }

    for (name, step) in config.steps.iter().chain(&config.after_pr) {
        if let Some(if_cond) = &step.if_condition
            && if_cond.head_changed.is_some()
        {
            if if_cond.file_changed.is_some() {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "step '{name}' cannot combine if.head-changed with if.file-changed",
                )));
            }
            if if_cond.no_file_changes.is_some() {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "step '{name}' cannot combine if.head-changed with if.no-file-changes",
                )));
            }
        }
    }

    for (name, step) in &config.after_pr {
        if let Some(if_cond) = &step.if_condition {
            let command_jump =
                step.command.is_some() && matches!(if_cond.fail, Some(FailAction::Goto(_)));
            if if_cond.fail.is_some() && step.squash_merge != Some(true) && !command_jump {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "step '{name}' in after-pr uses if.fail, which after-pr supports only as a named jump on command and native squash-merge steps",
                )));
            }
            if if_cond.no_file_changes.is_some() {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "step '{name}' in after-pr uses if.no-file-changes, which is not supported in after-pr steps",
                )));
            }
        }
    }

    Ok(())
}

/// Validate `when` conditions across all steps.
///
/// # Errors
///
/// Returns an error if any `when.exists` glob is empty or syntactically invalid.
pub fn validate_when(config: &WorkflowConfig) -> crate::error::Result<()> {
    use crate::error::CruiseError;

    let regular = config.steps.iter();
    let after_pr = config.after_pr.iter();
    let group_steps = config.groups.values().flat_map(|g| g.steps.iter());

    for (name, step) in regular.chain(after_pr).chain(group_steps) {
        if let Some(ref when) = step.when
            && let Some(ref exists) = when.exists
        {
            if exists.is_empty() {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "step '{name}' has empty when.exists glob"
                )));
            }
            // Skip static validation for globs containing variable references.
            if !exists.contains('{') {
                glob::Pattern::new(exists).map_err(|e| {
                    CruiseError::InvalidStepConfig(format!(
                        "step '{name}' has invalid when.exists glob '{exists}': {e}"
                    ))
                })?;
            }
        }
    }

    Ok(())
}

/// Run all config validations (groups, if-conditions, timeouts).
///
/// # Errors
///
/// Returns an error if any validation check fails.
pub fn validate_config(config: &WorkflowConfig) -> crate::error::Result<()> {
    if let Some(seconds) = config
        .formal_verify
        .as_ref()
        .and_then(|c| c.model_check_timeout_seconds)
        && !(1..=86400).contains(&seconds)
    {
        return Err(crate::error::CruiseError::InvalidStepConfig(
            "`formal_verify.model_check_timeout_seconds` must be between 1 and 86400".to_string(),
        ));
    }
    validate_quality_gates(config)?;
    if let Some(input) = config.inputs.first() {
        return Err(crate::error::CruiseError::InvalidStepConfig(format!(
            "root workflow missing input '{input}'"
        )));
    }
    for (name, step) in config
        .steps
        .iter()
        .chain(&config.after_pr)
        .chain(config.groups.values().flat_map(|group| &group.steps))
    {
        validate_call_argument_placement(name, step)?;
    }
    for check in CONFIG_CHECKS {
        check(config)?;
    }
    Ok(())
}

/// Validate accepted terminal statuses on ordinary command steps.
///
/// Parallel children deliberately do not support this field: their
/// `prev.success` represents the joined block result, not an individual
/// command's exit status.
pub(crate) fn validate_accepted_exit_codes(config: &WorkflowConfig) -> crate::error::Result<()> {
    fn check_step(name: &str, step: &StepConfig, parallel_child: bool) -> crate::error::Result<()> {
        if let Some(codes) = &step.accepted_exit_codes {
            let is_command = step.command.is_some()
                && step.prompt.is_none()
                && step.prompt_file.is_none()
                && step.option.is_none()
                && step.parallel.is_none()
                && step.group.is_none()
                && step.workflow_call.is_none()
                && step.github_review.is_none()
                && step.squash_merge.is_none();
            if parallel_child || !is_command {
                return Err(crate::error::CruiseError::InvalidStepConfig(format!(
                    "step '{name}' uses accepted_exit_codes, which is only supported on ordinary command steps"
                )));
            }
            let mut seen = [false; 256];
            for code in codes {
                let slot = &mut seen[usize::from(*code)];
                if *slot {
                    return Err(crate::error::CruiseError::InvalidStepConfig(format!(
                        "step '{name}' accepted_exit_codes must not contain duplicates"
                    )));
                }
                *slot = true;
            }
            if codes.is_empty() || !seen[0] {
                return Err(crate::error::CruiseError::InvalidStepConfig(format!(
                    "step '{name}' accepted_exit_codes must be non-empty and include 0"
                )));
            }
        }
        if let Some(children) = &step.parallel {
            for (child_name, child) in children {
                check_step(&format!("{name}/{child_name}"), child, true)?;
            }
        }
        Ok(())
    }

    for (name, step) in config
        .steps
        .iter()
        .chain(&config.after_pr)
        .chain(config.groups.values().flat_map(|group| &group.steps))
    {
        check_step(name, step, false)?;
    }
    Ok(())
}
/// Validate placement of the Bubblewrap requirement.
///
/// It is meaningful only on ordinary prompt steps and github-review steps.
/// Parallel children are excluded because the joined block does not carry
/// their per-child sandbox settings.
pub(crate) fn validate_require_bubblewrap(config: &WorkflowConfig) -> crate::error::Result<()> {
    fn check_step(name: &str, step: &StepConfig, parallel_child: bool) -> crate::error::Result<()> {
        if step.require_bubblewrap {
            let is_prompt = !parallel_child
                && step.command.is_none()
                && step.option.is_none()
                && step.parallel.is_none()
                && step.group.is_none()
                && step.workflow_call.is_none()
                && step.squash_merge.is_none()
                && (step.prompt.is_some()
                    || step.prompt_file.is_some()
                    || step.github_review.is_some());
            if !is_prompt {
                return Err(crate::error::CruiseError::InvalidStepConfig(format!(
                    "step '{name}' uses require_bubblewrap, which is only supported on ordinary prompt and github-review steps"
                )));
            }
        }
        if let Some(children) = &step.parallel {
            for (child_name, child) in children {
                check_step(&format!("{name}/{child_name}"), child, true)?;
            }
        }
        Ok(())
    }

    for (name, step) in config
        .steps
        .iter()
        .chain(&config.after_pr)
        .chain(config.groups.values().flat_map(|group| &group.steps))
    {
        check_step(name, step, false)?;
    }
    Ok(())
}

/// Validate quality gate placement and command settings before expansion.
pub(crate) fn validate_quality_gates(config: &WorkflowConfig) -> crate::error::Result<()> {
    fn check(name: &str, step: &StepConfig, allowed: bool) -> crate::error::Result<()> {
        if let Some(gates) = &step.quality_gates {
            let invalid = |message: &str| {
                crate::error::CruiseError::InvalidStepConfig(format!(
                    "step '{name}' quality_gates {message}"
                ))
            };
            if !allowed
                || (step.prompt.is_none() && step.prompt_file.is_none())
                || step.command.is_some()
                || step.option.is_some()
                || step.parallel.is_some()
                || step.group.is_some()
                || step.workflow_call.is_some()
                || step.squash_merge.is_some()
                || step.github_review.is_some()
            {
                return Err(invalid("are only supported on ordinary prompt steps"));
            }
            if gates.is_empty() {
                return Err(invalid("must contain at least one gate"));
            }
            for gate in gates {
                if gate.command.trim().is_empty() {
                    return Err(invalid("command must not be blank"));
                }
                if gate.covers.iter().any(|check| check.trim().is_empty()) {
                    return Err(invalid("covers entries must not be blank"));
                }
                if let Some(timeout) = &gate.timeout {
                    crate::timeout::parse_timeout(timeout)
                        .map_err(|_| invalid("has an invalid timeout"))?;
                }
                if let Some(codes) = &gate.stop_exit_codes
                    && (codes.is_empty() || codes.contains(&0))
                {
                    return Err(invalid(
                        "stop_exit_codes must list at least one nonzero exit code",
                    ));
                }
            }
        }
        if let Some(children) = &step.parallel {
            for (child, config) in children {
                check(&format!("{name}/{child}"), config, false)?;
            }
        }
        Ok(())
    }
    for (name, step) in &config.steps {
        check(name, step, true)?;
    }
    for (name, step) in &config.after_pr {
        check(name, step, false)?;
    }
    for group in config.groups.values() {
        for (name, step) in &group.steps {
            check(name, step, true)?;
        }
    }
    Ok(())
}

/// Advisors must be ordinary top-level prompt steps, before group expansion.
pub(crate) fn validate_advisor(config: &WorkflowConfig) -> crate::error::Result<()> {
    fn check(name: &str, step: &StepConfig, top_level: bool) -> crate::error::Result<()> {
        use crate::error::CruiseError;
        let invalid = |reason: &str| {
            CruiseError::InvalidStepConfig(format!("step '{name}' advisor {reason}"))
        };
        if step.advisor {
            if !top_level
                || (step.prompt.is_none() && step.prompt_file.is_none())
                || step.command.is_some()
                || step.option.is_some()
                || step.parallel.is_some()
                || step.group.is_some()
                || step.workflow_call.is_some()
                || step.squash_merge.is_some()
                || step.github_review.is_some()
            {
                return Err(invalid(
                    "is only supported on ordinary prompts under top-level steps",
                ));
            }
            if step
                .output_file
                .as_deref()
                .is_none_or(|path| path.trim().is_empty())
            {
                return Err(invalid("requires output_file"));
            }
            if step.allow_commit {
                return Err(invalid("cannot use allow_commit: true"));
            }
            if step
                .permission
                .is_some_and(|mode| mode != PermissionMode::ReadOnly)
            {
                return Err(invalid("requires read-only permission"));
            }
        }
        if let Some(children) = &step.parallel {
            for (child_name, child) in children {
                check(&format!("{name}/{child_name}"), child, false)?;
            }
        }
        Ok(())
    }

    for (name, step) in &config.steps {
        check(name, step, true)?;
    }
    for (name, step) in config
        .after_pr
        .iter()
        .chain(config.groups.values().flat_map(|group| &group.steps))
    {
        check(name, step, false)?;
    }
    Ok(())
}

const CONFIG_CHECKS: &[fn(&WorkflowConfig) -> crate::error::Result<()>] = &[
    validate_advisor,
    validate_accepted_exit_codes,
    validate_require_bubblewrap,
    validate_sdk,
    validate_mcp_servers,
    validate_flags,
    validate_computer_use,
    validate_permission,
    validate_subagent_model,
    validate_tool_restrictions,
    validate_output_file_usage,
    validate_squash_merge,
    validate_github_review,
    validate_parallel_steps,
    validate_groups,
    validate_if_conditions,
    validate_timeouts,
    validate_when,
    validate_retry,
];

/// Run independent configuration checks in runtime order and collect their errors.
pub fn validate_config_all(config: &WorkflowConfig) -> Vec<crate::error::CruiseError> {
    let mut errors = Vec::new();
    if let Err(error) = validate_quality_gates(config) {
        errors.push(error);
    }
    if let Some(input) = config.inputs.first() {
        errors.push(crate::error::CruiseError::InvalidStepConfig(format!(
            "root workflow missing input '{input}'"
        )));
    }
    for (name, step) in config
        .steps
        .iter()
        .chain(&config.after_pr)
        .chain(config.groups.values().flat_map(|group| &group.steps))
    {
        if let Err(error) = validate_call_argument_placement(name, step) {
            errors.push(error);
        }
    }
    for check in CONFIG_CHECKS {
        if let Err(error) = check(config) {
            errors.push(error);
        }
    }
    errors
}

fn validate_call_argument_placement(name: &str, step: &StepConfig) -> crate::error::Result<()> {
    if step.with.is_some() && step.workflow_call.is_none() {
        return Err(crate::error::CruiseError::InvalidStepConfig(format!(
            "step '{name}' uses with without workflow_call"
        )));
    }
    if let Some(children) = &step.parallel {
        for (name, child) in children {
            validate_call_argument_placement(name, child)?;
        }
    }
    Ok(())
}

/// Validate flag declarations and references from steps, group steps, and after-pr steps.
fn validate_flags(config: &WorkflowConfig) -> crate::error::Result<()> {
    use crate::error::CruiseError;

    for name in config.flags.keys() {
        if name.is_empty()
            || !name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        {
            return Err(CruiseError::InvalidStepConfig(format!(
                "invalid flag name '{name}'; names must be non-empty and contain only ASCII letters, digits, '_' or '-'"
            )));
        }
    }
    let mut used = std::collections::HashSet::new();
    for (step_name, step) in config
        .steps
        .iter()
        .chain(&config.after_pr)
        .chain(config.groups.values().flat_map(|group| &group.steps))
    {
        if let Some(flag) = &step.flag {
            let names = flag.as_slice();
            if names.is_empty() {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "step '{step_name}' has an empty flag list"
                )));
            }
            for name in names {
                if name.is_empty() {
                    return Err(CruiseError::InvalidStepConfig(format!(
                        "step '{step_name}' has an empty flag name"
                    )));
                }
                if !config.flags.contains_key(name) {
                    return Err(CruiseError::InvalidStepConfig(format!(
                        "step '{step_name}' references undeclared flag '{name}'"
                    )));
                }
                used.insert(name.as_str());
            }
        }
    }

    for (name, flag) in &config.flags {
        if flag.quint_review && name != "formal_methods" {
            return Err(CruiseError::InvalidStepConfig(
                "quint_review can only be set on formal_methods".into(),
            ));
        }
        if !flag.quint_review && !used.contains(name.as_str()) {
            return Err(CruiseError::InvalidStepConfig(format!(
                "flag '{name}' is declared but no step references it"
            )));
        }
    }
    Ok(())
}

/// Validate workflow-level MCP entries against the selected backend.
fn validate_mcp_servers(config: &WorkflowConfig) -> crate::error::Result<()> {
    use crate::error::CruiseError;

    if config.mcp_servers.is_empty() {
        return Ok(());
    }
    let executor = crate::executor::Executor::new(config.sdk.as_deref(), &config.command);
    if executor.includes_command(config.model.as_ref())
        || executor.includes_command(crate::model_selection::planning_spec(
            config.plan_model.as_ref(),
            config.model.as_ref(),
        ))
        || prompt_steps(config).any(|step| step_includes_command(config, &executor, step))
    {
        return Err(CruiseError::InvalidStepConfig(
            "`mcp_servers` requires the jcode SDK backend; the command backend cannot receive MCP servers"
                .to_string(),
        ));
    }

    for (name, server) in &config.mcp_servers {
        if name.is_empty()
            || !name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        {
            return Err(CruiseError::InvalidStepConfig(format!(
                "invalid MCP server name '{name}'; names must be non-empty and contain only ASCII letters, digits, '_' or '-'"
            )));
        }
        if name == "cruise" {
            return Err(CruiseError::InvalidStepConfig(
                "MCP server name 'cruise' is reserved".to_string(),
            ));
        }

        let transport = server.transport();
        if transport != McpTransport::Stdio {
            return Err(CruiseError::InvalidStepConfig(format!(
                "`mcp_servers.{name}` uses unsupported `{}` transport; only stdio is supported",
                transport_name(transport)
            )));
        }
        if server
            .command
            .as_deref()
            .is_none_or(|command| command.trim().is_empty())
        {
            return Err(CruiseError::InvalidStepConfig(format!(
                "`mcp_servers.{name}` with type `stdio` requires a non-blank `command`"
            )));
        }
        if server.url.is_some() {
            return Err(CruiseError::InvalidStepConfig(format!(
                "`mcp_servers.{name}` uses `url` with the stdio transport; only stdio servers are supported"
            )));
        }
        if !server.headers.is_empty() {
            return Err(CruiseError::InvalidStepConfig(format!(
                "`mcp_servers.{name}` uses `headers`, which are only allowed for HTTP/SSE transports that are not supported"
            )));
        }
    }
    Ok(())
}

fn transport_name(transport: McpTransport) -> &'static str {
    match transport {
        McpTransport::Stdio => "stdio",
        McpTransport::Http => "http",
        McpTransport::Sse => "sse",
    }
}

/// Validate artifact output fields on every ordinary and group-defined step.
///
/// `output_file` is intentionally a prompt-only field. Call sites for groups
/// and workflow calls must not silently discard it, and command/option/control
/// steps must reject it before execution.
pub(crate) fn validate_output_file_usage(config: &WorkflowConfig) -> crate::error::Result<()> {
    for (name, step) in config
        .steps
        .iter()
        .chain(&config.after_pr)
        .chain(config.groups.values().flat_map(|group| &group.steps))
    {
        let Some(output_file) = step.output_file.as_deref() else {
            continue;
        };
        crate::artifacts::validate_name(output_file).map_err(|error| {
            crate::error::CruiseError::InvalidStepConfig(format!(
                "step '{name}' has invalid output_file '{output_file}': {error}"
            ))
        })?;

        let kind = if step.parallel.is_some() {
            Some("parallel")
        } else if step.group.is_some() {
            Some("group")
        } else if step.workflow_call.is_some() {
            Some("workflow_call")
        } else if step.command.is_some() {
            Some("command")
        } else if step.option.is_some() {
            Some("option")
        } else if step.squash_merge.is_some() {
            Some("squash-merge")
        } else if step.prompt.is_some() || step.prompt_file.is_some() {
            None
        } else {
            Some("non-prompt")
        };

        if let Some(kind) = kind {
            return Err(crate::error::CruiseError::InvalidStepConfig(format!(
                "step '{name}' uses output_file, which is only supported on prompt steps (found {kind})"
            )));
        }
    }
    Ok(())
}

/// `github-review` is an opt-in composite step that is only valid directly in
/// `after-pr`, with exactly one prompt source and a mandatory loop timeout.
pub(crate) fn validate_github_review(config: &WorkflowConfig) -> crate::error::Result<()> {
    use crate::error::CruiseError;
    let nested = config
        .steps
        .iter()
        .chain(config.groups.values().flat_map(|group| &group.steps))
        .chain(
            config
                .steps
                .iter()
                .chain(&config.after_pr)
                .chain(config.groups.values().flat_map(|group| &group.steps))
                .filter_map(|(_, step)| step.parallel.as_ref())
                .flat_map(|children| children.iter()),
        );
    for (name, step) in nested {
        if step.github_review.is_some() {
            return Err(CruiseError::InvalidStepConfig(format!(
                "step '{name}' uses github-review, which is only supported directly in after-pr"
            )));
        }
    }
    for (name, step) in &config.after_pr {
        let Some(review) = &step.github_review else {
            continue;
        };
        let invalid = |detail: &str| {
            CruiseError::InvalidStepConfig(format!("after-pr step '{name}': {detail}"))
        };
        if step.command.is_some()
            || step.option.is_some()
            || step.group.is_some()
            || step.workflow_call.is_some()
            || step.parallel.is_some()
        {
            return Err(invalid(
                "github-review cannot be combined with command, option, group, workflow_call, or parallel",
            ));
        }
        if step.prompt.is_some() == step.prompt_file.is_some() {
            return Err(invalid(
                "github-review requires exactly one of prompt or prompt_file",
            ));
        }
        if step.timeout.is_none() {
            return Err(invalid("github-review requires timeout"));
        }
        if review.max_iterations == 0 {
            return Err(invalid("github-review max-iterations must be positive"));
        }
        if review.reviewers == ReviewerScope::All && !review.bots.is_empty() {
            return Err(invalid("github-review reviewers: all cannot specify bots"));
        }
        if review.reviewers == ReviewerScope::Bots && review.bots.is_empty() {
            return Err(invalid("github-review bots must not be empty"));
        }
        let mut seen = std::collections::HashSet::new();
        for bot in &review.bots {
            if bot.trim().is_empty() {
                return Err(invalid("github-review bots must not contain empty logins"));
            }
            if !seen.insert(bot.to_ascii_lowercase()) {
                return Err(invalid(&format!("github-review bot '{bot}' is duplicated")));
            }
        }
    }
    Ok(())
}
/// Validate that squash-merge is a final, merge-opted-in after-pr action.
pub(crate) fn validate_squash_merge(config: &WorkflowConfig) -> crate::error::Result<()> {
    use crate::error::CruiseError;

    let invalid_location = |name: &str| {
        CruiseError::InvalidStepConfig(format!(
            "step '{name}' uses squash-merge, which is only supported directly as the last after-pr step"
        ))
    };
    let reject_parallel_children = |name: &str, step: &StepConfig| -> crate::error::Result<()> {
        if let Some(children) = &step.parallel {
            for (child_name, child) in children {
                if child.squash_merge.is_some() {
                    return Err(CruiseError::InvalidStepConfig(format!(
                        "parallel child '{name}/{child_name}' cannot use squash-merge"
                    )));
                }
            }
        }
        Ok(())
    };

    for (name, step) in &config.steps {
        if step.squash_merge.is_some() {
            return Err(invalid_location(name));
        }
        reject_parallel_children(name, step)?;
    }
    for (group_name, group) in &config.groups {
        for (step_name, step) in &group.steps {
            let name = format!("{group_name}/{step_name}");
            if step.squash_merge.is_some() {
                return Err(invalid_location(&name));
            }
            reject_parallel_children(&name, step)?;
        }
    }

    let last_after_pr = config.after_pr.keys().last().map(String::as_str);
    for (name, step) in &config.after_pr {
        reject_parallel_children(name, step)?;
        if step.squash_merge.is_some() {
            if last_after_pr != Some(name.as_str()) {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "after-pr step '{name}' uses squash-merge but is not the last after-pr step"
                )));
            }
            validate_squash_merge_step(name, step)?;
            if !config.flags.contains_key("merge") {
                return Err(CruiseError::InvalidStepConfig(
                    "squash-merge requires the declared workflow flag 'merge'".to_string(),
                ));
            }
        }
    }
    Ok(())
}

/// Validate the fields supported by the native squash-merge action.
pub(crate) fn validate_squash_merge_step(
    name: &str,
    step: &StepConfig,
) -> crate::error::Result<()> {
    use crate::error::CruiseError;

    let invalid = |detail: &str| {
        CruiseError::InvalidStepConfig(format!("step '{name}' squash-merge: {detail}"))
    };
    if step.squash_merge != Some(true) {
        return Err(invalid("must be set to true"));
    }
    let merge_gate = step.flag.as_ref().is_some_and(|flag| {
        let names = flag.as_slice();
        names.len() == 1 && names[0] == "merge"
    });
    if !merge_gate {
        return Err(invalid("requires exactly the 'merge' flag"));
    }
    if step.if_condition.as_ref().is_some_and(|condition| {
        condition.file_changed.is_some()
            || condition.head_changed.is_some()
            || condition.no_file_changes.is_some()
            || condition
                .fail
                .as_ref()
                .is_none_or(|fail| !matches!(fail, FailAction::Goto(_)))
    }) {
        return Err(invalid("if supports only a named if.fail recovery route"));
    }
    if step.model.is_some()
        || step.prompt.is_some()
        || step.prompt_file.is_some()
        || step.instruction.is_some()
        || step.plan.is_some()
        || step.option.is_some()
        || step.command.is_some()
        || step.parallel.is_some()
        || step.next.is_some()
        || step.group.is_some()
        || step.workflow_call.is_some()
        || step.computer_use.is_some()
        || !step.disallowed_tools.is_empty()
        || step.permission.is_some()
        || step.subagent_model.is_some()
        || step.output_file.is_some()
        || step.github_review.is_some()
        || step.allow_commit
    {
        return Err(invalid(
            "cannot be combined with prompt/SDK fields, command, option, output_file, disallowed_tools, permission, subagent_model, allow_commit, or control-flow fields",
        ));
    }
    Ok(())
}

pub(crate) fn validate_parallel_steps(config: &WorkflowConfig) -> crate::error::Result<()> {
    for (name, step) in config
        .steps
        .iter()
        .chain(&config.after_pr)
        .chain(config.groups.values().flat_map(|group| &group.steps))
    {
        validate_parallel_step(name, step)?;
    }
    Ok(())
}

/// Parallel blocks are a single control-flow/checkpoint unit. Children cannot
/// choose successors or request interactive input while siblings are running.
#[expect(
    clippy::too_many_lines,
    reason = "parallel validation covers child kinds, paths, collisions, and dependencies"
)]
pub(crate) fn validate_parallel_step(name: &str, step: &StepConfig) -> crate::error::Result<()> {
    use crate::error::CruiseError;

    let Some(children) = &step.parallel else {
        return Ok(());
    };
    if step.quality_gates.is_some() || children.values().any(|child| child.quality_gates.is_some())
    {
        return Err(CruiseError::InvalidStepConfig(format!(
            "parallel step '{name}' and its children cannot use quality_gates"
        )));
    }
    if children.is_empty() {
        return Err(CruiseError::InvalidStepConfig(format!(
            "parallel step '{name}' must contain at least one child"
        )));
    }
    if step.prompt.is_some()
        || step.prompt_file.is_some()
        || step.command.is_some()
        || step.option.is_some()
        || step.group.is_some()
        || step.workflow_call.is_some()
        || step.model.is_some()
        || step.instruction.is_some()
        || step.plan.is_some()
        || step.allow_commit
        || step.computer_use.is_some()
        || !step.disallowed_tools.is_empty()
        || step.permission.is_some()
        || step.subagent_model.is_some()
        || step.output_file.is_some()
    {
        return Err(CruiseError::InvalidStepConfig(format!(
            "parallel step '{name}' only supports parallel, env, skip, flag, when, next, if, and timeout; computer_use, disallowed_tools, permission and subagent_model are only supported on prompt children"
        )));
    }
    for (child_name, child) in children {
        let path = format!("{name}/{child_name}");
        if child_name.trim().is_empty() || child_name.contains('/') {
            return Err(CruiseError::InvalidStepConfig(format!(
                "parallel child '{path}' must have a non-empty name without '/'"
            )));
        }
        if child.flag.is_some() {
            return Err(CruiseError::InvalidStepConfig(format!(
                "parallel child '{path}' cannot have a 'flag'; put the flag on the parallel step instead"
            )));
        }
        let kinds = usize::from(child.prompt.is_some())
            + usize::from(child.prompt_file.is_some())
            + usize::from(child.command.is_some());
        if kinds != 1
            || child.parallel.is_some()
            || child.option.is_some()
            || child.group.is_some()
            || child.workflow_call.is_some()
            || child.next.is_some()
            || child.if_condition.is_some()
            || (child.instruction.is_some() && child.command.is_some())
            || child.plan.is_some()
            || child.allow_commit
            || (child.computer_use.is_some() && child.command.is_some())
            || (!child.disallowed_tools.is_empty() && child.command.is_some())
            || (child.permission.is_some() && child.command.is_some())
            || (child.subagent_model.is_some() && child.command.is_some())
        {
            return Err(CruiseError::InvalidStepConfig(format!(
                "parallel child '{path}' requires exactly one of prompt, prompt_file, or command; \
                 only model, env, skip, when, timeout, instruction, computer_use, disallowed_tools, permission and subagent_model (prompt children only), \
                 and output_file (prompt children only) may accompany it"
            )));
        }
        if matches!(&child.command, Some(StringOrVec::Multiple(commands)) if commands.is_empty()) {
            return Err(CruiseError::InvalidStepConfig(format!(
                "parallel child '{path}' must have at least one command"
            )));
        }
        if let Some(timeout) = &child.timeout {
            crate::timeout::parse_timeout(timeout).map_err(|_| {
                CruiseError::InvalidStepConfig(format!(
                    "parallel child '{path}' has invalid timeout: '{timeout}'"
                ))
            })?;
        }
        if let Some(exists) = child.when.as_ref().and_then(|when| when.exists.as_ref())
            && (exists.is_empty() || (!exists.contains('{') && glob::Pattern::new(exists).is_err()))
        {
            return Err(CruiseError::InvalidStepConfig(format!(
                "parallel child '{path}' has invalid when.exists glob: '{exists}'"
            )));
        }
    }

    let mut output_files = HashMap::new();
    for (child_name, child) in children {
        if let Some(output_file) = child.output_file.as_deref() {
            let normalized = crate::artifacts::validate_name(output_file).map_err(|error| {
                CruiseError::InvalidStepConfig(format!(
                    "parallel child '{name}/{child_name}' has invalid output_file '{output_file}': {error}"
                ))
            })?;
            if let Some(other_child) = output_files.insert(normalized, child_name.as_str()) {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "parallel step '{name}' has duplicate output_file '{output_file}' for children '{other_child}' and '{child_name}'"
                )));
            }
        }
    }

    for (child_name, child) in children {
        let Some(prompt) = child.prompt.as_deref() else {
            continue;
        };
        for reference in crate::variable::artifact_references(prompt)? {
            let normalized = crate::artifacts::validate_name(&reference).map_err(|error| {
                CruiseError::InvalidStepConfig(format!(
                    "parallel child '{name}/{child_name}' has invalid file reference '{reference}': {error}"
                ))
            })?;
            if let Some(producer) = output_files.get(&normalized)
                && *producer != child_name
            {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "parallel step '{name}' child '{child_name}' reads artifact '{reference}' produced by sibling '{producer}'"
                )));
            }
        }
    }
    for (child_name, child) in children {
        if child.output_file.is_some() && child.prompt.is_none() && child.prompt_file.is_none() {
            return Err(CruiseError::InvalidStepConfig(format!(
                "parallel child '{name}/{child_name}' uses output_file, which requires a prompt or prompt_file"
            )));
        }
    }
    Ok(())
}

/// Validate the optional retry policy: usable delays, and fallback-chain keys
/// and entries that name a model the jcode backend can dispatch.
///
/// # Errors
///
/// Returns an error if a delay bound is unusable or a chain key/entry is not
/// `default`, `provider/model`, `provider/*`, or a bare model name.
pub(crate) fn validate_retry(config: &WorkflowConfig) -> crate::error::Result<()> {
    use crate::error::CruiseError;
    let Some(retry) = config.retry.as_ref() else {
        return Ok(());
    };
    if retry.base_delay_ms == 0 {
        return Err(CruiseError::InvalidStepConfig(
            "`retry.base_delay_ms` must be at least 1".to_string(),
        ));
    }
    if retry.max_delay_ms < retry.base_delay_ms {
        return Err(CruiseError::InvalidStepConfig(format!(
            "`retry.max_delay_ms` ({}) must be at least `retry.base_delay_ms` ({})",
            retry.max_delay_ms, retry.base_delay_ms
        )));
    }
    for (key, chain) in &retry.fallback_chains {
        if key != crate::retry::DEFAULT_CHAIN_KEY && !is_model_pattern(key) {
            return Err(CruiseError::InvalidStepConfig(format!(
                "invalid `retry.fallback_chains` key '{key}'; expected \
                 '{}', 'provider/model', 'provider/*', or 'model'",
                crate::retry::DEFAULT_CHAIN_KEY
            )));
        }
        if chain.is_empty() {
            return Err(CruiseError::InvalidStepConfig(format!(
                "`retry.fallback_chains` entry '{key}' lists no fallback models"
            )));
        }
        for model in chain {
            if !is_model_pattern(model) {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "invalid `retry.fallback_chains` model '{model}' under '{key}'; \
                     expected 'provider/model', 'provider/*', or 'model'"
                )));
            }
        }
    }
    let backend =
        crate::executor::Executor::new(config.sdk.as_deref(), &config.command).default_backend();
    for spec in [config.model.as_ref(), config.plan_model.as_ref()]
        .into_iter()
        .flatten()
    {
        if spec.uses_candidate_backends(backend.is_command()) {
            let candidates =
                crate::model_selection::resolve_candidates(Some(spec), backend.clone());
            crate::retry::validate_candidate_chain(Some(retry), &candidates)?;
        }
    }
    Ok(())
}

/// Whether `value` is a model reference the fallback engine can use: a bare
/// model name, `provider/model`, or the provider wildcard `provider/*`.
fn is_model_pattern(value: &str) -> bool {
    if value.trim() != value || value.is_empty() || value == crate::retry::WILDCARD_SUFFIX {
        return false;
    }
    match value.split_once('/') {
        None => value != "*",
        Some((provider, model)) => !provider.is_empty() && !model.is_empty() && provider != "*",
    }
}

/// SDK values accepted by [`validate_sdk`].
const SUPPORTED_SDKS: &[&str] = &["jcode", "devin"];

/// Validate the top-level execution backend selection.
///
/// Both `command` and `sdk` set is ambiguous and rejected; neither set defaults
/// to `jcode`.
///
/// # Errors
///
/// Returns an error if both `command` and `sdk` are set, or if `sdk` is not
/// `jcode`.
pub fn validate_sdk(config: &WorkflowConfig) -> crate::error::Result<()> {
    use crate::error::CruiseError;
    for (field, spec) in [
        ("model", config.model.as_ref()),
        ("plan_model", config.plan_model.as_ref()),
        ("advisor_model", config.advisor_model.as_ref()),
    ] {
        if let Some(spec) = spec {
            spec.validate(field)?;
            if field == "advisor_model" && !config.command.is_empty() && spec.has_time_windows() {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "`command` cannot be combined with `disabled_during` on `{field}` candidates; time windows require the jcode SDK backend"
                )));
            }
        }
    }
    match (!config.command.is_empty(), config.sdk.as_deref()) {
        (true, Some(_)) => Err(CruiseError::InvalidStepConfig(
            "`sdk` and `command` are mutually exclusive; specify only one".to_string(),
        )),
        (_, None) => validate_devin_models(config),
        (false, Some(sdk)) => {
            validate_sdk_name(sdk, "sdk")?;
            validate_devin_models(config)
        }
    }
}

/// Devin chooses reasoning effort itself, so a `:effort` suffix on a Devin
/// candidate is rejected rather than silently dropped.
fn validate_devin_models(config: &WorkflowConfig) -> crate::error::Result<()> {
    let base =
        crate::executor::Executor::new(config.sdk.as_deref(), &config.command).default_backend();
    for spec in [config.model.as_ref(), config.plan_model.as_ref()]
        .into_iter()
        .flatten()
    {
        for candidate in crate::model_selection::resolve_candidates(Some(spec), base.clone()) {
            if candidate.backend == crate::model_selection::Sdk::Devin.into()
                && let Some(model) = candidate.model.as_deref()
            {
                crate::backend::devin::validate_model(model)?;
            }
        }
    }
    Ok(())
}

/// Validate an SDK name: `jcode` or `devin`.
///
/// # Errors
///
/// Returns an error when `sdk` is neither `jcode` nor `devin`.
pub fn validate_sdk_name(sdk: &str, _field: &str) -> crate::error::Result<()> {
    use crate::error::CruiseError;
    if !SUPPORTED_SDKS.contains(&sdk) {
        return Err(CruiseError::InvalidStepConfig(format!(
            "unsupported SDK \"{sdk}\"; only \"jcode\" and \"devin\" are supported"
        )));
    }
    Ok(())
}

/// Validate that computer use is enabled only for prompt turns on the jcode backend.
///
/// # Errors
///
/// Returns an error when computer use is requested for an unsupported backend
/// or is configured on a non-prompt step.
fn prompt_steps(config: &WorkflowConfig) -> impl Iterator<Item = &StepConfig> {
    config
        .steps
        .values()
        .chain(config.after_pr.values())
        .chain(
            config
                .groups
                .values()
                .flat_map(|group| group.steps.values()),
        )
        .flat_map(|step| {
            std::iter::once(step).chain(step.parallel.iter().flat_map(IndexMap::values))
        })
        .filter(|step| {
            step.prompt.is_some() || step.prompt_file.is_some() || step.github_review.is_some()
        })
}

fn step_includes_devin(
    config: &WorkflowConfig,
    executor: &crate::executor::Executor,
    step: &StepConfig,
) -> bool {
    executor.step_includes_devin(step.model.as_deref(), step_role_model(config, step))
}

fn step_role_model<'a>(config: &'a WorkflowConfig, step: &StepConfig) -> Option<&'a ModelSpec> {
    if step.advisor {
        crate::model_selection::advisor_spec(
            config.advisor_model.as_ref(),
            config.plan_model.as_ref(),
            config.model.as_ref(),
        )
    } else {
        config.model.as_ref()
    }
}

fn step_includes_command(
    config: &WorkflowConfig,
    executor: &crate::executor::Executor,
    step: &StepConfig,
) -> bool {
    let model = if step.advisor {
        crate::model_selection::advisor_spec(
            config.advisor_model.as_ref(),
            config.plan_model.as_ref(),
            config.model.as_ref(),
        )
    } else {
        config.model.as_ref()
    };
    executor.step_includes_command(step.model.as_deref(), model)
}

/// Whether no effective model candidate of `step` runs on jcode.
fn step_is_command_only(
    config: &WorkflowConfig,
    executor: &crate::executor::Executor,
    step: &StepConfig,
) -> bool {
    crate::model_selection::resolve_candidates(
        executor
            .step_model(step.model.as_deref(), config.model.as_ref())
            .as_ref(),
        executor.default_backend(),
    )
    .iter()
    .all(|candidate| candidate.backend.is_command())
}

/// Validate that computer-use settings target prompt turns on the jcode backend.
///
/// # Errors
///
/// Returns an error when a computer-use request or step override cannot run on
/// the jcode backend or is configured on a non-prompt step.
pub fn validate_computer_use(config: &WorkflowConfig) -> crate::error::Result<()> {
    let executor = crate::executor::Executor::new(config.sdk.as_deref(), &config.command);
    let planning =
        crate::model_selection::planning_spec(config.plan_model.as_ref(), config.model.as_ref());
    if config.computer_use()
        && (executor.includes_command(planning) || executor.step_includes_devin(None, planning))
    {
        return Err(computer_use_backend_error(None));
    }

    for (name, step) in config
        .steps
        .iter()
        .chain(&config.after_pr)
        .chain(config.groups.values().flat_map(|group| &group.steps))
    {
        if step.computer_use.unwrap_or(config.computer_use())
            && (step_includes_command(config, &executor, step)
                || step_includes_devin(config, &executor, step))
        {
            return Err(computer_use_backend_error(Some(name)));
        }
        validate_computer_use_step(name, step)?;
        if let Some(children) = &step.parallel {
            for (child_name, child) in children {
                let path = format!("{name}/{child_name}");
                if child.computer_use.unwrap_or(config.computer_use())
                    && (step_includes_command(config, &executor, child)
                        || step_includes_devin(config, &executor, child))
                {
                    return Err(computer_use_backend_error(Some(&path)));
                }
                validate_computer_use_step(&path, child)?;
            }
        }
    }

    Ok(())
}

/// Resolve the planning models after applying authoritative retry fallbacks.
pub(crate) fn planning_model_candidates(
    config: &WorkflowConfig,
) -> crate::model_selection::ModelCandidates {
    effective_auth_candidates(
        config,
        crate::model_selection::planning_spec(config.plan_model.as_ref(), config.model.as_ref()),
        &crate::executor::Executor::new(config.sdk.as_deref(), &config.command).default_backend(),
    )
}

fn effective_auth_candidates(
    config: &WorkflowConfig,
    spec: Option<&ModelSpec>,
    backend: &crate::model_selection::PromptBackend,
) -> crate::model_selection::ModelCandidates {
    let candidates = crate::model_selection::resolve_candidates(spec, backend.clone());
    let use_startup_candidates =
        spec.is_some_and(|spec| spec.uses_candidate_backends(backend.is_command()));
    crate::retry::effective_candidates(
        config
            .retry
            .as_ref()
            .filter(|retry| retry.model_fallback || !use_startup_candidates),
        &candidates,
        backend.clone(),
    )
}

/// Collect execution models from the workflow and every nested step.
pub(crate) fn execution_model_candidates(
    config: &WorkflowConfig,
    flags: &crate::flags::FlagValues,
    skipped_steps: &[String],
) -> crate::model_selection::ModelCandidates {
    use crate::model_selection::{ModelCandidates, PromptBackend, advisor_spec, step_model_spec};
    fn collect_step(
        config: &WorkflowConfig,
        step: &StepConfig,
        backend: &PromptBackend,
        candidates: &mut ModelCandidates,
    ) {
        let spec = if step.advisor {
            advisor_spec(
                config.advisor_model.as_ref(),
                config.plan_model.as_ref(),
                config.model.as_ref(),
            )
        } else {
            config.model.as_ref()
        };
        let model = step_model_spec(spec, step.model.as_deref(), backend.clone());
        candidates.extend(effective_auth_candidates(config, model.as_ref(), backend));
        if let Some(children) = &step.parallel {
            for child in children.values() {
                collect_step(config, child, backend, candidates);
            }
        }
    }

    let backend: PromptBackend =
        crate::executor::Executor::new(config.sdk.as_deref(), &config.command).default_backend();
    let mut candidates = effective_auth_candidates(config, config.model.as_ref(), &backend);
    for step in config
        .steps
        .iter()
        .filter_map(|(name, step)| {
            (!(step.advisor
                && (crate::flags::is_disabled(step.flag.as_ref(), flags)
                    || skipped_steps.iter().any(|skip| skip == name))))
            .then_some(step)
        })
        .chain(config.after_pr.values())
        .chain(
            config
                .groups
                .values()
                .flat_map(|group| group.steps.values()),
        )
    {
        collect_step(config, step, &backend, &mut candidates);
    }
    candidates
}

/// Validate explicit restriction placement, MCP references, and SDK support.
fn validate_tool_restrictions(config: &WorkflowConfig) -> crate::error::Result<()> {
    use crate::error::CruiseError;
    use crate::tool_policy::ToolRestriction;

    let executor = crate::executor::Executor::new(config.sdk.as_deref(), &config.command);
    let check_names = |name: &str, restrictions: &[ToolRestriction]| {
        for restriction in restrictions {
            if let ToolRestriction::McpServer(server) = restriction
                && !config.mcp_servers.contains_key(server)
            {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "{name} uses disallowed_tools mcp:{server}, but that MCP server is not defined in mcp_servers"
                )));
            }
        }
        Ok(())
    };
    check_names("workflow", config.disallowed_tools())?;
    let check = |name: &str, step: &StepConfig| {
        let is_prompt = step.prompt.is_some() || step.prompt_file.is_some();
        if !step.disallowed_tools.is_empty() && !is_prompt {
            return Err(CruiseError::InvalidStepConfig(format!(
                "step '{name}' uses disallowed_tools, which is only supported on prompt steps"
            )));
        }
        check_names(name, &step.disallowed_tools)?;
        if is_prompt
            && step_includes_command(config, &executor, step)
            && (!config.disallowed_tools().is_empty() || !step.disallowed_tools.is_empty())
        {
            return Err(CruiseError::InvalidStepConfig(format!(
                "step '{name}' uses disallowed_tools on the command backend, which cannot restrict a CLI's tools"
            )));
        }
        Ok(())
    };
    for (name, step) in config
        .steps
        .iter()
        .chain(&config.after_pr)
        .chain(config.groups.values().flat_map(|group| &group.steps))
    {
        check(name, step)?;
        if let Some(children) = &step.parallel {
            for (child_name, child) in children {
                check(&format!("{name}/{child_name}"), child)?;
            }
        }
    }
    Ok(())
}

/// Validate permission modes and read-only parallel sibling compatibility.
fn validate_permission(config: &WorkflowConfig) -> crate::error::Result<()> {
    use crate::error::CruiseError;

    let executor = crate::executor::Executor::new(config.sdk.as_deref(), &config.command);
    let effective = |step: &StepConfig| step.permission.unwrap_or_else(|| config.permission());
    let is_prompt = |step: &StepConfig| step.prompt.is_some() || step.prompt_file.is_some();
    let check_prompt = |name: &str, step: &StepConfig| -> crate::error::Result<()> {
        // Advisor policy is validated separately, including the skip-aware backend gate.
        if step.advisor {
            return Ok(());
        }
        let mode = effective(step);
        if mode == PermissionMode::Full {
            return Ok(());
        }
        if step_is_command_only(config, &executor, step) {
            return Err(CruiseError::InvalidStepConfig(format!(
                "step '{name}' uses permission {mode:?}, but every model candidate uses the command backend, which cannot restrict a CLI's tools; add a jcode candidate or use permission: full"
            )));
        }
        if mode == PermissionMode::ReadOnly && step.allow_commit {
            return Err(CruiseError::InvalidStepConfig(format!(
                "step '{name}' combines read-only permission with allow_commit"
            )));
        }
        Ok(())
    };
    let check_non_prompt = |name: &str, step: &StepConfig| -> crate::error::Result<()> {
        if step.permission.is_some() && !is_prompt(step) {
            return Err(CruiseError::InvalidStepConfig(format!(
                "step '{name}' uses permission, which is only supported on prompt steps"
            )));
        }
        Ok(())
    };

    for (name, step) in config
        .steps
        .iter()
        .chain(&config.after_pr)
        .chain(config.groups.values().flat_map(|group| &group.steps))
    {
        if let Some(children) = &step.parallel {
            check_non_prompt(name, step)?;
            let has_read_only = children
                .values()
                .any(|child| is_prompt(child) && effective(child) == PermissionMode::ReadOnly);
            for (child_name, child) in children {
                let path = format!("{name}/{child_name}");
                check_non_prompt(&path, child)?;
                if is_prompt(child) {
                    check_prompt(&path, child)?;
                }
                if has_read_only
                    && !(is_prompt(child) && effective(child) == PermissionMode::ReadOnly)
                {
                    return Err(CruiseError::InvalidStepConfig(format!(
                        "parallel step '{name}' has a read-only child, so child '{child_name}' must also be a read-only prompt"
                    )));
                }
            }
        } else if is_prompt(step) {
            check_prompt(name, step)?;
        } else {
            check_non_prompt(name, step)?;
        }
    }
    Ok(())
}

fn computer_use_backend_error(step_name: Option<&str>) -> crate::error::CruiseError {
    let subject = step_name.map_or_else(
        || "workflow computer_use".to_string(),
        |name| format!("step '{name}' computer_use"),
    );
    crate::error::CruiseError::InvalidStepConfig(format!(
        "{subject} is unsupported: computer_use requires the jcode backend and cannot be used with the command or devin backend"
    ))
}

/// Validate a single subagent override.
pub(crate) fn validate_subagent_model_entry(
    entry: &ModelEntry,
    base: crate::model_selection::Sdk,
    field: &str,
) -> crate::error::Result<crate::model_selection::Sdk> {
    use crate::error::CruiseError;
    use crate::model_selection::resolve_entry;
    if matches!(entry, ModelEntry::SdkModel(_)) {
        return Err(CruiseError::InvalidStepConfig(format!(
            "{field}: SDK-qualified model objects are unsupported; use a plain model string"
        )));
    }
    let candidate = resolve_entry(entry, base);
    let model = candidate.model.as_deref().unwrap_or_default();
    let invalid = |reason: &str| CruiseError::InvalidStepConfig(format!("{field}: {reason}"));
    if model.trim().is_empty() {
        return Err(invalid("model must not be blank"));
    }
    if crate::backend::effort::split_thinking_suffix(model)
        .1
        .is_some()
    {
        return Err(invalid("effort suffixes are not supported"));
    }
    let (_, model, _) = crate::backend::jcode::parse_model_ref(Some(model)).map_err(|_| {
        invalid(&format!(
            "invalid model reference '{model}' for `sdk: jcode`: expected 'provider/model' or 'model'; effort suffixes are not supported"
        ))
    })?;
    if model.is_none() {
        return Err(invalid("jcode requires a model"));
    }
    Ok(base)
}

fn validate_subagent_model(config: &WorkflowConfig) -> crate::error::Result<()> {
    use crate::error::CruiseError;
    use crate::model_selection::Sdk;
    let sdk = Sdk::Jcode;
    let executor = crate::executor::Executor::new(config.sdk.as_deref(), &config.command);
    let validate_entry = |entry: &ModelEntry, field: &str, command: bool, devin: bool| {
        if command {
            return Err(CruiseError::InvalidStepConfig(format!(
                "{field} is not supported on the command backend"
            )));
        }
        if devin {
            return Err(CruiseError::InvalidStepConfig(format!(
                "{field} is not supported on the devin backend"
            )));
        }
        validate_subagent_model_entry(entry, sdk, field)
    };
    let planning =
        crate::model_selection::planning_spec(config.plan_model.as_ref(), config.model.as_ref());
    if let Some(entry) = &config.subagent_model {
        validate_entry(
            entry,
            "subagent_model",
            executor.includes_command(planning),
            executor.step_includes_devin(None, planning),
        )?;
    }
    for (name, step) in config
        .steps
        .iter()
        .chain(&config.after_pr)
        .chain(config.groups.values().flat_map(|group| &group.steps))
    {
        check_subagent_model_step(
            name,
            step,
            config.subagent_model.as_ref(),
            &|entry, field, step| {
                validate_entry(
                    entry,
                    field,
                    step_includes_command(config, &executor, step),
                    step_includes_devin(config, &executor, step),
                )
            },
        )?;
    }
    Ok(())
}

fn check_subagent_model_step(
    name: &str,
    step: &StepConfig,
    inherited: Option<&ModelEntry>,
    validate_entry: &impl Fn(
        &ModelEntry,
        &str,
        &StepConfig,
    ) -> crate::error::Result<crate::model_selection::Sdk>,
) -> crate::error::Result<()> {
    if step.subagent_model.is_some() {
        validate_subagent_model_step(name, step)?;
    }
    if (step.prompt.is_some() || step.prompt_file.is_some())
        && let Some(entry) = step.subagent_model.as_ref().or(inherited)
    {
        validate_entry(entry, &format!("step '{name}' subagent_model"), step)?;
    }
    if let Some(children) = &step.parallel {
        for (child_name, child) in children {
            check_subagent_model_step(
                &format!("{name}/{child_name}"),
                child,
                inherited,
                validate_entry,
            )?;
        }
    }
    Ok(())
}

fn validate_subagent_model_step(name: &str, step: &StepConfig) -> crate::error::Result<()> {
    let kind = if step.parallel.is_some() {
        "parallel"
    } else if step.group.is_some() {
        "group"
    } else if step.workflow_call.is_some() {
        "workflow_call"
    } else if step.command.is_some() {
        "command"
    } else if step.option.is_some() {
        "option"
    } else if step.squash_merge.is_some() {
        "squash-merge"
    } else if step.prompt.is_some() || step.prompt_file.is_some() {
        return Ok(());
    } else {
        "non-prompt"
    };
    Err(crate::error::CruiseError::InvalidStepConfig(format!(
        "step '{name}' uses subagent_model, which is only supported on prompt steps (found {kind})"
    )))
}

fn validate_computer_use_step(name: &str, step: &StepConfig) -> crate::error::Result<()> {
    let Some(_) = step.computer_use else {
        return Ok(());
    };
    let kind = if step.parallel.is_some() {
        "parallel"
    } else if step.group.is_some() {
        "group"
    } else if step.workflow_call.is_some() {
        "workflow_call"
    } else if step.command.is_some() {
        "command"
    } else if step.option.is_some() {
        "option"
    } else if step.prompt.is_some() || step.prompt_file.is_some() {
        return Ok(());
    } else {
        "non-prompt"
    };
    Err(crate::error::CruiseError::InvalidStepConfig(format!(
        "step '{name}' uses computer_use, which is only supported on prompt steps (found {kind})"
    )))
}

/// Validate all timeout strings across steps, after-pr steps, and group inner steps.
///
/// # Errors
///
/// Returns an error if any timeout string fails to parse.
pub fn validate_timeouts(config: &WorkflowConfig) -> crate::error::Result<()> {
    use crate::error::CruiseError;
    for (name, step) in &config.steps {
        if let Some(ref timeout_str) = step.timeout {
            crate::timeout::parse_timeout(timeout_str).map_err(|_| {
                CruiseError::InvalidStepConfig(format!(
                    "step '{name}' has invalid timeout: '{timeout_str}'"
                ))
            })?;
        }
    }
    for (name, step) in &config.after_pr {
        if let Some(ref timeout_str) = step.timeout {
            crate::timeout::parse_timeout(timeout_str).map_err(|_| {
                CruiseError::InvalidStepConfig(format!(
                    "step '{name}' in after-pr has invalid timeout: '{timeout_str}'"
                ))
            })?;
        }
    }
    for group in config.groups.values() {
        for (sub_name, sub_step) in &group.steps {
            if let Some(ref timeout_str) = sub_step.timeout {
                crate::timeout::parse_timeout(timeout_str).map_err(|_| {
                    CruiseError::InvalidStepConfig(format!(
                        "step '{sub_name}' has invalid timeout: '{timeout_str}'"
                    ))
                })?;
            }
        }
    }
    Ok(())
}

/// Validate group configuration:
/// - All step `group` references must point to defined groups.
/// - Steps with a group must not have individual `if` conditions.
/// - Steps inside group definitions must not have nested group references or individual `if` conditions.
///
/// # Errors
///
/// Returns an error if any group configuration is invalid.
pub fn validate_groups(config: &WorkflowConfig) -> crate::error::Result<()> {
    validate_step_groups(&config.steps, &config.groups)?;
    validate_step_groups(&config.after_pr, &config.groups)?;
    validate_group_inner_steps(&config.groups)?;
    Ok(())
}

fn validate_step_groups(
    steps: &IndexMap<String, StepConfig>,
    groups: &std::collections::HashMap<String, GroupConfig>,
) -> crate::error::Result<()> {
    use crate::error::CruiseError;

    for (step_name, step) in steps {
        if let Some(group_name) = step.group.as_deref() {
            if !groups.contains_key(group_name) {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "step '{step_name}' references undefined group '{group_name}'"
                )));
            }
            if step.prompt.is_some() || step.prompt_file.is_some() || step.command.is_some() {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "step '{step_name}' uses old membership style (group + prompt/prompt_file/command). \
                     Please migrate to groups.<name>.steps block style."
                )));
            }
            if step.if_condition.is_some() {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "step '{step_name}' has both a group and an individual 'if' condition; use only the group's 'if'"
                )));
            }
            if step.allow_commit {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "step '{step_name}' uses allow_commit on a group call; set it on the inner prompt step"
                )));
            }
            if step.computer_use.is_some() {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "step '{step_name}' uses computer_use on a group call; set it on the inner prompt step"
                )));
            }
            if step.subagent_model.is_some() {
                return Err(crate::error::CruiseError::InvalidStepConfig(format!(
                    "step '{step_name}' uses subagent_model on a group call; set it on the inner prompt step"
                )));
            }
            if !step.disallowed_tools.is_empty() {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "step '{step_name}' uses disallowed_tools on a group call; set it on the inner prompt step"
                )));
            }
            if step.permission.is_some() {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "step '{step_name}' uses permission on a group call; set it on the inner prompt step"
                )));
            }
            if step.output_file.is_some() {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "step '{step_name}' uses output_file on a group call; set it on the inner prompt step"
                )));
            }
        }
    }

    Ok(())
}

fn validate_group_inner_steps(
    groups: &std::collections::HashMap<String, GroupConfig>,
) -> crate::error::Result<()> {
    use crate::error::CruiseError;

    for (group_name, group) in groups {
        if group.steps.is_empty() {
            return Err(CruiseError::InvalidStepConfig(format!(
                "group '{group_name}' is empty (no steps defined)"
            )));
        }
        let first = group.steps.keys().next();
        let last = group.steps.keys().last();
        for (sub_name, sub_step) in &group.steps {
            if sub_step.flag.is_some() && (Some(sub_name) == first || Some(sub_name) == last) {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "group step '{group_name}/{sub_name}' has a 'flag'; inner flags are allowed only on middle steps of a group whose call has no flag"
                )));
            }
            if sub_step.group.is_some() {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "nested group call inside group '{group_name}' at step '{sub_name}' is not allowed"
                )));
            }
            if sub_step.if_condition.is_some() {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "group step '{group_name}/{sub_name}' has an individual 'if' condition, \
                     which is not allowed inside group steps"
                )));
            }
        }
    }

    Ok(())
}

/// Resolve the effective global budgeted graph-transition ceiling ("G").
///
/// Precedence: an explicitly-passed CLI value wins, then the workflow config's
/// top-level `max_retries`, then [`DEFAULT_MAX_RETRIES`].
#[must_use]
pub fn resolve_effective_max_retries(cli_value: Option<usize>, config: &WorkflowConfig) -> usize {
    cli_value
        .or(config.max_retries)
        .unwrap_or(DEFAULT_MAX_RETRIES)
}

/// Validate that every group's `max_retries` ("R") can actually take effect
/// under the effective global budgeted graph-transition ceiling ("G").
///
/// The lock-step assumption -- "the group retry counter and the edge counter
/// advance together, so `R <= G` is always safe" -- only holds for **one** of
/// two shapes a group's `if.file-changed` retry target can take:
///
/// - **Case 1: the retry target re-enters the group at its own start.** The
///   target is either the call-site step name itself (the step whose
///   `group: <name>` invokes this group) or `"<call-site>/<first-sub-step>"`
///   (the group's first expanded step). Here the *only* edge retraversed
///   each retry cycle is the group-internal edge that the graceful group
///   skip watches (`group_retry_counts >= R`), so the corresponding
///   `edge_counts` entry and `group_retry_counts` move in lock-step: the
///   graceful skip fires once the count reaches `R`, which is always
///   `<= G`, so the hard `LoopProtection` failure (`count > G`) never wins
///   the race. Safe whenever `R <= G`.
///
/// - **Case 2: the retry target is some other step outside the group** (e.g.
///   an earlier step in the workflow). Each retry cycle then *also*
///   retraverses the plain sequential edge(s) leading from that target back
///   to the group's first step -- an edge that the group's graceful skip
///   does not gate at all, only the global `edge_counts` check does. That
///   edge is counted once per cycle *in addition to* the group-internal
///   edges (it includes the initial pass-through, so it reaches `R + 1` by
///   the time the group's own counter reaches `R`). Case 2 is therefore only
///   safe when `R + 1 <= G`; at `R == G` the external edge's count exceeds
///   `G` and triggers `LoopProtection` before the group ever gets to
///   gracefully skip. (This is exactly the failure this function was
///   hardened against: `groups.review` with `max_retries: 3`, retry target
///   `test` outside the group, and an unset/default `G` of 3 hit
///   `LoopProtection` on the `test -> ...` edge on its 4th traversal.)
///
/// When the group has no `if` block, or `if.file-changed` is unset, the
/// group structurally never loops back on itself (nothing increments
/// `group_retry_counts` in that case), so `max_retries` is inert. That case
/// keeps the original `R <= G` check purely as a "this setting can never
/// matter" guard rather than a safety requirement.
///
/// A group may be invoked from more than one call site. A single shared
/// `if.file-changed` target string can structurally match at most one call
/// site's own name, so -- erring on the safe (stricter) side -- case 1's
/// looser `R <= G` bound is only applied when *every* referencing call site
/// would re-enter the group at itself; if even one call site's retry target
/// points elsewhere, case 2's `R + 1 <= G` bound is required for that group.
///
/// Only groups actually referenced by a step (via `StepConfig.group`, in
/// `steps` or `after_pr`) are checked; unreferenced group definitions are
/// harmless and ignored.
///
/// Deliberately not called from [`validate_config`]: some of its callers run
/// at plan/edit time where the effective G is not yet known.
///
/// # Errors
///
/// Returns an error naming the offending group, its configured `max_retries`,
/// its retry target (case 2 only), and the effective global ceiling, when
/// the case-appropriate budget check fails.
pub fn validate_group_retry_budget(
    config: &WorkflowConfig,
    effective_max_retries: usize,
) -> crate::error::Result<()> {
    use crate::error::CruiseError;

    // Group name -> every call-site step name (from `steps` and `after_pr`),
    // in first-seen order.
    let mut group_call_sites: IndexMap<&str, Vec<&str>> = IndexMap::new();
    for (step_name, step) in config.steps.iter().chain(config.after_pr.iter()) {
        if let Some(group_name) = step.group.as_deref() {
            group_call_sites
                .entry(group_name)
                .or_default()
                .push(step_name.as_str());
        }
    }

    for (group_name, call_sites) in group_call_sites {
        let Some(group) = config.groups.get(group_name) else {
            continue;
        };
        let Some(r) = group.max_retries else {
            continue;
        };

        let Some(target) = group
            .if_condition
            .as_ref()
            .and_then(|c| c.file_changed.as_deref())
        else {
            // No retry path exists structurally: keep the original guard.
            if r > effective_max_retries {
                return Err(CruiseError::InvalidStepConfig(unreachable_group_message(
                    group_name,
                    r,
                    effective_max_retries,
                )));
            }
            continue;
        };

        // The group's first expanded sub-step name, if any -- used to detect
        // the `"<call-site>/<first-sub-step>"` re-entry shape of case 1.
        let first_sub = group.steps.keys().next().map(String::as_str);
        let all_call_sites_reenter_group = call_sites.iter().all(|call_site| {
            target == *call_site
                || first_sub.is_some_and(|sub| target == format!("{call_site}/{sub}"))
        });

        let required_budget = if all_call_sites_reenter_group {
            r
        } else {
            let Some(required_budget) = r.checked_add(1) else {
                let max_group_retries = effective_max_retries.saturating_sub(1);
                return Err(CruiseError::InvalidStepConfig(format!(
                    "group '{group_name}' has max_retries: {r}, but its external retry target '{target}' requires one additional loop-protection edge that cannot be represented. Lower groups.{group_name}.max_retries to at most {max_group_retries}"
                )));
            };
            required_budget
        };

        if required_budget > effective_max_retries {
            let message = if all_call_sites_reenter_group {
                unreachable_group_message(group_name, r, effective_max_retries)
            } else {
                unreachable_group_message_external_target(
                    group_name,
                    r,
                    target,
                    effective_max_retries,
                )
            };
            return Err(CruiseError::InvalidStepConfig(message));
        }
    }

    Ok(())
}

/// Error message for case 1 (and the no-retry-path fallback): the group's
/// `max_retries` alone exceeds the effective ceiling.
fn unreachable_group_message(group_name: &str, r: usize, effective_max_retries: usize) -> String {
    format!(
        "group '{group_name}' has max_retries: {r}, which can never take effect under \
         the effective global budgeted graph-transition ceiling of {effective_max_retries} \
         (a group's max_retries must not exceed the ceiling). Either lower \
         groups.{group_name}.max_retries to at most {effective_max_retries} or raise \
         the ceiling via `--max-retries {r}` / config `max_retries: {r}`"
    )
}

/// Error message for case 2: the retry target lands outside the group, so
/// one extra sequential edge is counted every retry cycle and the effective
/// required budget is `R + 1`, not `R`.
fn unreachable_group_message_external_target(
    group_name: &str,
    r: usize,
    target: &str,
    effective_max_retries: usize,
) -> String {
    let r_plus_1 = r + 1;
    let g_minus_1 = effective_max_retries.saturating_sub(1);
    format!(
        "group '{group_name}' has max_retries: {r}, but its if.file-changed retry target \
         '{target}' is outside the group, so each retry cycle counts one extra sequential \
         edge (the jump from '{target}' back into the group) on top of the group's own \
         internal edges -- effectively requiring a budget of {r} + 1 = {r_plus_1} under the \
         effective global budgeted graph-transition ceiling of {effective_max_retries}. Either lower \
         groups.{group_name}.max_retries to at most {g_minus_1} or raise the ceiling via \
         `--max-retries {r_plus_1}` / config `max_retries: {r_plus_1}`"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{EnvGuard, err_string, lock_process, mixed_conditional_cycle_config};

    #[test]
    fn advisor_config_round_trips_and_omits_defaults() {
        use serde_json::json;

        for (model, expected) in [
            ("openai/a", json!("openai/a")),
            ("[openai/a, claude/b]", json!(["openai/a", "claude/b"])),
        ] {
            let config = WorkflowConfig::from_yaml(&format!(
                "advisor_model: {model}\nsteps:\n  inspect:\n    prompt: inspect\n    advisor: true\n    output_file: advice.md\n  disabled:\n    prompt: inspect\n    advisor: false\n  absent:\n    prompt: inspect\n"
            ))
            .unwrap_or_else(|error| panic!("{error}"));
            let yaml = serde_yaml::to_string(&config).unwrap_or_else(|error| panic!("{error}"));
            let reparsed =
                WorkflowConfig::from_yaml(&yaml).unwrap_or_else(|error| panic!("{error}"));
            let value = serde_json::to_value(reparsed).unwrap_or_else(|error| panic!("{error}"));
            assert_eq!(value["advisor_model"], expected);
            assert_eq!(value["steps"]["inspect"]["advisor"], true);
            assert!(value["steps"]["disabled"].get("advisor").is_none());
            assert!(value["steps"]["absent"].get("advisor").is_none());
        }
        let config =
            WorkflowConfig::from_yaml("steps: {}\n").unwrap_or_else(|error| panic!("{error}"));
        let value = serde_json::to_value(config).unwrap_or_else(|error| panic!("{error}"));
        assert!(value.get("advisor_model").is_none());

        let error = WorkflowConfig::from_yaml(
            "steps:\n  inspect:\n    prompt: inspect\n    advisor: true\n    advisor_typo: true\n    output_file: advice.md\n",
        )
        .err()
        .unwrap_or_else(|| panic!("unknown step property must still fail"));
        assert!(error.to_string().contains("advisor_typo"), "{error}");
    }

    #[test]
    fn advisor_model_uses_planning_model_validation_rules() {
        let step = "steps:\n  inspect:\n    prompt: inspect\n    advisor: true\n    output_file: advice.md\n";
        let schedule = "advisor_model: [{model: openai/a, disabled_during: ['mon-fri 01:00-04:00']}, claude/b]";
        let valid = WorkflowConfig::from_yaml(&format!("{schedule}\n{step}"))
            .unwrap_or_else(|error| panic!("{error}"));
        validate_config(&valid).unwrap_or_else(|error| panic!("{error}"));
        for (yaml, reason) in [
            (
                format!("advisor_model: [{{sdk: jcode, model: openai/a}}]\n{step}"),
                "SDK-qualified",
            ),
            (
                format!("command: [echo]\n{schedule}\n{step}"),
                "disabled_during",
            ),
        ] {
            let error = match WorkflowConfig::from_yaml(&yaml) {
                Ok(config) => err_string(validate_config(&config)),
                Err(error) => error.to_string(),
            };
            assert!(
                error.contains("advisor_model") && error.contains(reason),
                "{error}"
            );
        }
    }

    #[test]
    fn advisor_rejects_reserved_placements_and_unsafe_prompt_settings() {
        for yaml in [
            "steps:\n  target:\n    command: 'true'\n    advisor: true\n",
            "steps:\n  target:\n    option: [{selector: done, next: end}]\n    advisor: true\n  end: {command: 'true'}\n",
            "steps:\n  target:\n    parallel: {child: {prompt: inspect}}\n    advisor: true\n",
            "steps:\n  fan:\n    parallel:\n      target: {prompt: inspect, advisor: true, output_file: advice.md}\n",
            "groups:\n  g:\n    steps:\n      child: {prompt: inspect}\nsteps:\n  target: {group: g, advisor: true}\n",
            "groups:\n  g:\n    steps:\n      target: {prompt: inspect, advisor: true, output_file: advice.md}\nsteps:\n  call: {group: g}\n",
            "steps:\n  main: {prompt: implement}\nafter-pr:\n  target: {prompt: inspect, advisor: true, output_file: advice.md}\n",
            "flags:\n  merge: {}\nsteps:\n  main: {prompt: implement}\nafter-pr:\n  target: {squash-merge: true, flag: merge, advisor: true}\n",
            "steps:\n  main: {prompt: implement}\nafter-pr:\n  target:\n    github-review: {bots: ['coderabbitai[bot]']}\n    prompt: inspect\n    timeout: 30m\n    advisor: true\n    output_file: advice.md\n",
            "steps:\n  target: {prompt: inspect, advisor: true}\n",
            "steps:\n  target: {prompt: inspect, advisor: true, output_file: advice.md, allow_commit: true}\n",
            "steps:\n  target: {prompt: inspect, advisor: true, output_file: advice.md, permission: edit}\n",
            "steps:\n  target: {prompt: inspect, advisor: true, output_file: advice.md, permission: full}\n",
        ] {
            let config =
                WorkflowConfig::from_yaml(yaml).unwrap_or_else(|error| panic!("{yaml}\n{error}"));
            match validate_config(&config) {
                Err(crate::error::CruiseError::InvalidStepConfig(message)) => {
                    assert!(
                        message.contains("target") && message.contains("advisor"),
                        "{yaml}\n{message}"
                    );
                }
                other => panic!("{yaml}\nexpected InvalidStepConfig, got {other:?}"),
            }
        }
    }

    #[test]
    fn advisor_is_allowed_in_inlined_steps_but_not_on_workflow_call_sites() {
        use crate::workflow_call::resolve_workflow_calls_without_app_defaults;
        use crate::workflow_defaults::WorkflowDefaults;

        let _lock = lock_process();
        let _guards = crate::test_support::clear_config_override_envs();
        let dir = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        std::fs::write(
            dir.path().join("callee.yaml"),
            "steps:\n  inspect: {prompt: inspect, advisor: true, output_file: advice.md}\n",
        )
        .unwrap_or_else(|error| panic!("{error}"));
        let resolve = |attributes| {
            let config = WorkflowConfig::from_yaml(&format!(
                "steps:\n  target:\n    workflow_call: ./callee.yaml\n    {attributes}\n"
            ))
            .unwrap_or_else(|error| panic!("{error}"));
            resolve_workflow_calls_without_app_defaults(
                config,
                dir.path(),
                &WorkflowDefaults::default(),
            )
        };

        let resolved = resolve("").unwrap_or_else(|error| panic!("{error}"));
        validate_config(&resolved).unwrap_or_else(|error| panic!("{error}"));
        let value = serde_json::to_value(resolved).unwrap_or_else(|error| panic!("{error}"));
        assert!(value["steps"].as_object().is_some_and(|steps| {
            steps
                .values()
                .any(|step| step["advisor"] == true && step["output_file"] == "advice.md")
        }));

        match resolve("advisor: true") {
            Err(crate::error::CruiseError::InvalidStepConfig(message)) => {
                assert!(
                    message.contains("target") && message.contains("advisor"),
                    "{message}"
                );
            }
            other => panic!("expected InvalidStepConfig, got {other:?}"),
        }
    }

    #[test]
    fn advisor_static_validation_accepts_top_level_command_backend_prompts() {
        for (prompt, flags, extra) in [
            ("prompt: inspect", "", ""),
            (
                "prompt_file: inspect.md",
                "flags:\n  review: {}\n",
                "flag: review\n    permission: read-only",
            ),
        ] {
            let config = WorkflowConfig::from_yaml(&format!(
                "command: [echo]\n{flags}steps:\n  inspect:\n    {prompt}\n    advisor: true\n    output_file: advice.md\n    {extra}\n"
            ))
            .unwrap_or_else(|error| panic!("{error}"));
            validate_config(&config).unwrap_or_else(|error| panic!("{error}"));
        }
    }

    #[test]
    fn advisor_execution_candidates_follow_model_cascade_without_changing_ordinary_steps() {
        for (roles, advisor, step_model, selected) in [
            (
                "advisor_model: openai/advice\nplan_model: openai/plan",
                true,
                "model: openai/step",
                vec!["openai/step"],
            ),
            (
                "advisor_model: [openai/advice, claude/backup]\nplan_model: openai/plan",
                true,
                "model: openai/advice",
                vec!["openai/advice", "claude/backup"],
            ),
            (
                "advisor_model: openai/advice\nplan_model: openai/plan",
                true,
                "",
                vec!["openai/advice"],
            ),
            (
                "advisor_model: openai/advice\nplan_model: openai/plan",
                false,
                "",
                vec!["openai/global"],
            ),
            ("plan_model: openai/plan", true, "", vec!["openai/plan"]),
            (
                "advisor_model: []\nplan_model: openai/plan",
                true,
                "",
                vec!["openai/plan"],
            ),
            (
                "advisor_model: []\nplan_model: []",
                true,
                "",
                vec!["openai/global"],
            ),
            ("", true, "", vec!["openai/global"]),
        ] {
            let config = WorkflowConfig::from_yaml(&format!(
                "model: openai/global\n{roles}\nsteps:\n  inspect:\n    prompt: inspect\n    output_file: advice.md\n    advisor: {advisor}\n    {step_model}\n  ordinary:\n    prompt: implement\n"
            ))
            .unwrap_or_else(|error| panic!("{error}"));
            let actual = execution_model_candidates(&config, &crate::flags::NO_FLAGS, &[]);
            let actual: Vec<_> = actual
                .iter()
                .map(|candidate| candidate.model.as_deref())
                .collect();
            let expected: Vec<_> = ["openai/global"]
                .into_iter()
                .chain(selected)
                .chain(["openai/global"])
                .map(Some)
                .collect();
            assert_eq!(
                actual, expected,
                "{roles}\nadvisor: {advisor}\n{step_model}"
            );
        }
    }

    const SAMPLE_YAML: &str = r#"
command:
  - claude
  - -p

steps:
  planning:
    model: claude-opus-4-5
    instruction: "You are a senior engineer."
    prompt: "Plan the implementation of: {input}"

  review_plan:
    plan: "{plan}"
    option:
      - selector: "Approve and continue"
        next: implement
      - selector: "Revise the plan"
        next: planning
      - text-input: "Other (text input)"
        next: planning

  implement:
    prompt: "Implement based on the plan: {plan}"

  run_tests:
    command: cargo test

  commit:
    command: "git commit -am 'feat: {input}'"
    if:
      file-changed: implement
"#;

    #[test]
    fn test_parse_workflow_config() {
        let config = WorkflowConfig::from_yaml(SAMPLE_YAML).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(config.command, vec!["claude", "-p"]);
        assert_eq!(config.model, None);
        assert_eq!(config.plan_model, None);
        assert_eq!(config.pr_language, None);
        assert_eq!(config.plan_language, None);
        assert_eq!(config.effective_pr_language(), DEFAULT_PR_LANGUAGE);
        assert_eq!(config.effective_plan_language(), DEFAULT_PLAN_LANGUAGE);
    }

    #[test]
    fn test_allow_commit_defaults_false_and_is_omitted() {
        let config = WorkflowConfig::from_yaml("command: [echo]\nsteps:\n  s1:\n    prompt: hi\n")
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(!config.steps["s1"].allow_commit);
        let serialized = serde_yaml::to_string(&config).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(!serialized.contains("allow_commit"));
    }

    #[test]
    fn test_allow_commit_round_trips_true() {
        let config = WorkflowConfig::from_yaml(
            "command: [echo]\nsteps:\n  s1:\n    prompt: hi\n    allow_commit: true\n",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(config.steps["s1"].allow_commit);
        let serialized = serde_yaml::to_string(&config).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(serialized.contains("allow_commit: true"));
    }

    #[test]
    fn accepted_exit_codes_validate_command_only_codes() {
        let valid = WorkflowConfig::from_yaml(
            "command: [echo]\nsteps:\n  run:\n    command: exit 75\n    accepted_exit_codes: [0, 75]\n",
        )
        .unwrap_or_else(|error| panic!("{error}"));
        validate_config(&valid).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(valid.steps["run"].accepted_exit_codes, Some(vec![0, 75]));

        for (codes, expected) in [
            ("[]", "non-empty"),
            ("[75]", "include 0"),
            ("[0, 75, 75]", "duplicates"),
        ] {
            let yaml = format!(
                "command: [echo]\nsteps:\n  run:\n    command: exit 75\n    accepted_exit_codes: {codes}\n"
            );
            let config = WorkflowConfig::from_yaml(&yaml).unwrap_or_else(|error| panic!("{error}"));
            let error = validate_config(&config)
                .err()
                .unwrap_or_else(|| panic!("accepted_exit_codes {codes} should be invalid"));
            assert!(
                error.to_string().contains(expected),
                "unexpected validation error for {codes}: {error}"
            );
        }

        for yaml in [
            "command: [echo]\nsteps:\n  run:\n    prompt: hi\n    accepted_exit_codes: [0]\n",
            "command: [echo]\nsteps:\n  run:\n    option: []\n    accepted_exit_codes: [0]\n",
            "command: [echo]\nsteps:\n  run:\n    group: g\n    accepted_exit_codes: [0]\n",
            "command: [echo]\nsteps:\n  run:\n    workflow_call: ./other.yaml\n    accepted_exit_codes: [0]\n",
            "command: [echo]\nsteps:\n  run:\n    parallel:\n      child:\n        command: 'true'\n    accepted_exit_codes: [0]\n",
            "command: [echo]\nsteps:\n  run:\n    parallel:\n      child:\n        command: 'true'\n        accepted_exit_codes: [0]\n",
        ] {
            let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|error| panic!("{error}"));
            assert_invalid_step_config(validate_accepted_exit_codes(&config), yaml);
        }

        assert!(
            WorkflowConfig::from_yaml(
                "command: [echo]\nsteps:\n  run:\n    command: 'true'\n    accepted_exit_codes: [0, 256]\n"
            )
            .is_err(),
            "exit codes above 255 must be rejected during deserialization"
        );
    }

    #[test]
    fn require_bubblewrap_is_prompt_only_and_defaults_off() {
        let default =
            WorkflowConfig::from_yaml("command: [echo]\nsteps:\n  run:\n    command: 'true'\n")
                .unwrap_or_else(|error| panic!("{error}"));
        assert!(!default.steps["run"].require_bubblewrap);
        assert!(
            !serde_yaml::to_string(&default)
                .unwrap_or_else(|error| panic!("{error}"))
                .contains("require_bubblewrap")
        );

        for yaml in [
            "command: [echo]\nsteps:\n  run:\n    prompt: hi\n    require_bubblewrap: true\n",
            "command: [echo]\nsteps:\n  run:\n    prompt_file: prompt.md\n    require_bubblewrap: true\n",
            "command: [echo]\ngroups:\n  prompts:\n    steps:\n      run:\n        prompt: hi\n        require_bubblewrap: true\nsteps:\n  call:\n    group: prompts\n",
            "command: [echo]\nsteps:\n  seed:\n    command: 'true'\nafter-pr:\n  review:\n    github-review:\n      bots: [\"ci[bot]\"]\n    prompt: review\n    timeout: 30m\n    require_bubblewrap: true\n",
        ] {
            let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|error| panic!("{error}"));
            validate_require_bubblewrap(&config).unwrap_or_else(|error| panic!("{error}"));
        }

        for yaml in [
            "command: [echo]\nsteps:\n  run:\n    command: 'true'\n    require_bubblewrap: true\n",
            "command: [echo]\nsteps:\n  run:\n    option: []\n    require_bubblewrap: true\n",
            "command: [echo]\nsteps:\n  run:\n    group: prompts\n    require_bubblewrap: true\n",
            "command: [echo]\nsteps:\n  run:\n    workflow_call: ./other.yaml\n    require_bubblewrap: true\n",
            "command: [echo]\nsteps:\n  run:\n    parallel:\n      child:\n        prompt: hi\n    require_bubblewrap: true\n",
            "command: [echo]\nsteps:\n  run:\n    parallel:\n      child:\n        prompt: hi\n        require_bubblewrap: true\n",
        ] {
            let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|error| panic!("{error}"));
            assert_invalid_step_config(validate_require_bubblewrap(&config), yaml);
        }

        let config = WorkflowConfig::from_yaml(
            "command: [echo]\nsteps:\n  run:\n    command: 'true'\n    require_bubblewrap: true\n",
        )
        .unwrap_or_else(|error| panic!("{error}"));
        assert_invalid_step_config(crate::workflow::compile(config).map(|_| ()), "compile");
    }

    fn github_review_validation(yaml: &str) -> crate::error::Result<()> {
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        validate_config(&config)?;
        crate::workflow::compile(config).map(|_| ())
    }

    #[test]
    fn validate_config_all_collects_independent_errors_in_runtime_order() {
        let config = WorkflowConfig::from_yaml(
            "command: [echo]\nflags:\n  bad name: {}\nsteps:\n  a:\n    command: echo a\n    with:\n      value: test\n",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        let errors = validate_config_all(&config);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(
            errors[0]
                .to_string()
                .contains("uses with without workflow_call")
        );
        assert!(errors[1].to_string().contains("bad name"));
        assert_eq!(
            validate_config(&config)
                .err()
                .map(|error| error.to_string()),
            Some(errors[0].to_string())
        );
    }

    #[test]
    fn validate_config_all_matches_wrapper_for_valid_and_invalid_configs() {
        for yaml in [
            "command: [echo]\nsteps:\n  a:\n    command: echo a\n",
            "inputs: [required]\ncommand: [echo]\nsteps:\n  a:\n    command: echo a\n",
            "command: [echo]\nflags:\n  bad name: {}\nsteps:\n  a:\n    command: echo a\n",
            "sdk: invalid\nsteps:\n  a:\n    prompt: hello\n",
        ] {
            let config =
                WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{yaml}: {e:?}"));
            let errors = validate_config_all(&config);
            match validate_config(&config) {
                Ok(()) => assert!(errors.is_empty(), "{yaml}: {errors:?}"),
                Err(error) => assert_eq!(
                    Some(error.to_string()),
                    errors.first().map(ToString::to_string),
                    "{yaml}"
                ),
            }
        }
    }

    fn github_review_after_pr(body: &str) -> String {
        format!("command: [echo]\nsteps:\n  s1:\n    prompt: hi\nafter-pr:\n  review:\n{body}")
    }

    const GH_REVIEW_OK: &str = "    github-review:\n      bots: [\"coderabbitai[bot]\"]\n    prompt: fix\n    timeout: 30m\n";

    fn assert_invalid_step_config(result: crate::error::Result<()>, what: &str) {
        match result {
            Err(crate::error::CruiseError::InvalidStepConfig(_)) => {}
            other => panic!("{what}: expected InvalidStepConfig, got {other:?}"),
        }
    }

    #[test]
    fn github_review_accepts_valid_after_pr_step_with_default_iterations() {
        let config = WorkflowConfig::from_yaml(&github_review_after_pr(GH_REVIEW_OK))
            .unwrap_or_else(|e| panic!("{e:?}"));
        validate_config(&config).unwrap_or_else(|e| panic!("{e:?}"));
        let review = config.after_pr["review"]
            .github_review
            .as_ref()
            .unwrap_or_else(|| panic!("github-review must deserialize"));
        assert_eq!(review.bots, ["coderabbitai[bot]"]);
        assert_eq!(review.max_iterations, 3);
    }

    #[test]
    fn github_review_requires_after_pr_prompt_and_timeout() {
        let no_prompt = "    github-review:\n      bots: [a]\n    timeout: 30m\n";
        let no_timeout = "    github-review:\n      bots: [a]\n    prompt: fix\n";
        let both = "    github-review:\n      bots: [a]\n    prompt: fix\n    prompt_file: x.md\n    timeout: 30m\n";
        let bad_timeout =
            "    github-review:\n      bots: [a]\n    prompt: fix\n    timeout: soon\n";
        let zero_timeout = "    github-review:\n      bots: [a]\n    prompt: fix\n    timeout: 0\n";
        for (body, what) in [
            (no_prompt, "no prompt"),
            (no_timeout, "no timeout"),
            (both, "prompt and prompt_file"),
            (bad_timeout, "bad timeout"),
            (zero_timeout, "zero timeout"),
        ] {
            assert_invalid_step_config(
                github_review_validation(&github_review_after_pr(body)),
                what,
            );
        }
    }

    #[test]
    fn github_review_rejects_empty_or_duplicate_bots() {
        for bots in ["[]", "[\"Bot[bot]\", \"bot[BOT]\"]", "[\"\"]"] {
            let body = format!(
                "    github-review:\n      bots: {bots}\n    prompt: fix\n    timeout: 30m\n"
            );
            assert_invalid_step_config(
                github_review_validation(&github_review_after_pr(&body)),
                bots,
            );
        }
    }

    #[test]
    fn github_review_rejects_zero_iterations() {
        let body = "    github-review:\n      bots: [a]\n      max-iterations: 0\n    prompt: fix\n    timeout: 30m\n";
        assert_invalid_step_config(
            github_review_validation(&github_review_after_pr(body)),
            "zero",
        );
    }

    #[test]
    fn github_review_rejects_use_in_steps_groups_and_parallel() {
        let in_steps = "command: [echo]\nsteps:\n  review:\n    github-review:\n      bots: [a]\n    prompt: fix\n    timeout: 30m\n";
        let in_group = "command: [echo]\ngroups:\n  g:\n    steps:\n      review:\n        github-review:\n          bots: [a]\n        prompt: fix\n        timeout: 30m\nsteps:\n  s1:\n    group: g\n";
        let in_parallel = "command: [echo]\nsteps:\n  par:\n    parallel:\n      review:\n        github-review:\n          bots: [a]\n        prompt: fix\n        timeout: 30m\n";
        let in_after_pr_parallel = "command: [echo]\nsteps:\n  s1:\n    prompt: hi\nafter-pr:\n  par:\n    parallel:\n      review:\n        github-review:\n          bots: [a]\n        prompt: fix\n        timeout: 30m\n";
        for (yaml, what) in [
            (in_steps, "steps"),
            (in_group, "group"),
            (in_parallel, "parallel"),
            (in_after_pr_parallel, "after-pr parallel"),
        ] {
            assert_invalid_step_config(github_review_validation(yaml), what);
        }
    }

    #[test]
    fn github_review_rejects_mixing_with_other_step_kinds() {
        for extra in [
            "    command: echo hi\n",
            "    parallel:\n      a:\n        prompt: x\n",
        ] {
            let body = format!("{GH_REVIEW_OK}{extra}");
            assert_invalid_step_config(
                github_review_validation(&github_review_after_pr(&body)),
                extra,
            );
        }
    }

    #[test]
    fn github_review_report_file_uses_artifact_path_validation() {
        let ok = format!("{GH_REVIEW_OK}    output_file: review-report.json\n");
        github_review_validation(&github_review_after_pr(&ok)).unwrap_or_else(|e| panic!("{e:?}"));
        for name in ["../escape.json", "/abs.json"] {
            let body = format!("{GH_REVIEW_OK}    output_file: \"{name}\"\n");
            assert_invalid_step_config(
                github_review_validation(&github_review_after_pr(&body)),
                name,
            );
        }
    }

    #[test]
    fn builtin_workflow_does_not_use_github_review() {
        let yaml = crate::workflow_call::materialize_embedded_workflow("tdd.yaml")
            .unwrap_or_else(|e| panic!("{e:?}"));
        let config = WorkflowConfig::from_yaml(&yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(config.after_pr.values().all(|s| s.github_review.is_none()));
    }

    fn assert_computer_use_validation_error(yaml: &str, fragments: &[&str]) {
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|error| panic!("{error}"));
        let Err(error) = validate_config(&config) else {
            panic!("computer_use config should be rejected: {yaml}");
        };
        let message = error.to_string();
        for fragment in fragments {
            assert!(
                message.contains(fragment),
                "expected error to contain {fragment:?}, got: {message}"
            );
        }
    }

    #[test]
    fn computer_use_defaults_off_and_step_none_is_omitted() {
        let config = WorkflowConfig::from_yaml("steps:\n  review:\n    prompt: inspect\n")
            .unwrap_or_else(|error| panic!("{error}"));

        assert!(!config.computer_use);
        assert_eq!(config.steps["review"].computer_use, None);
        let serialized = serde_yaml::to_value(&config).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(serialized["computer_use"], false);
        assert!(serialized["steps"]["review"].get("computer_use").is_none());
    }

    #[test]
    fn computer_use_true_and_step_false_round_trip_without_losing_override() {
        let config = WorkflowConfig::from_yaml(
            "computer_use: true\nsteps:\n  desktop:\n    prompt: inspect\n    computer_use: true\n  private:\n    prompt: do not inspect\n    computer_use: false\n",
        )
        .unwrap_or_else(|error| panic!("{error}"));

        assert!(config.computer_use);
        assert_eq!(config.steps["desktop"].computer_use, Some(true));
        assert_eq!(config.steps["private"].computer_use, Some(false));
        let serialized = serde_yaml::to_value(&config).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(serialized["computer_use"], true);
        assert_eq!(serialized["steps"]["desktop"]["computer_use"], true);
        assert_eq!(serialized["steps"]["private"]["computer_use"], false);
    }

    #[test]
    fn validate_config_rejects_computer_use_on_command_backend() {
        assert_computer_use_validation_error(
            "command: [custom-agent]\ncomputer_use: true\nsteps:\n  review:\n    prompt: inspect\n",
            &["computer_use", "jcode backend"],
        );
    }

    #[test]
    fn validate_config_accepts_computer_use_with_jcode_backend() {
        let config = WorkflowConfig::from_yaml(
            "sdk: jcode\ncomputer_use: true\nsteps:\n  review:\n    prompt: inspect\n    computer_use: true\n",
        )
        .unwrap_or_else(|error| panic!("{error}"));

        assert!(config.computer_use);
        assert_eq!(config.steps["review"].computer_use, Some(true));
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn validate_config_accepts_computer_use_with_default_jcode_backend() {
        let config = WorkflowConfig::from_yaml(
            "computer_use: true\nsteps:\n  review:\n    prompt: inspect\n",
        )
        .unwrap_or_else(|error| panic!("{error}"));

        assert!(config.computer_use);
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn validate_config_reports_invalid_sdk_before_computer_use_backend_error() {
        assert_computer_use_validation_error(
            "sdk: unknown\ncomputer_use: true\nsteps:\n  review:\n    prompt: inspect\n",
            &["unknown"],
        );
    }

    #[test]
    fn validate_config_rejects_computer_use_on_non_prompt_kinds_even_when_false() {
        let cases = [
            (
                "command-step",
                "steps:\n  command-step:\n    command: echo run\n    computer_use: false\n",
            ),
            (
                "option-step",
                "steps:\n  option-step:\n    option:\n      - selector: continue\n    computer_use: false\n",
            ),
            (
                "parallel-parent",
                "steps:\n  parallel-parent:\n    computer_use: false\n    parallel:\n      child:\n        prompt: inspect\n",
            ),
            (
                "command-child",
                "steps:\n  parent:\n    parallel:\n      command-child:\n        command: echo run\n        computer_use: false\n",
            ),
            (
                "group-call",
                "groups:\n  review:\n    steps:\n      inspect:\n        prompt: inspect\nsteps:\n  group-call:\n    group: review\n    computer_use: false\n",
            ),
        ];

        for (step_name, steps) in cases {
            let yaml = format!("sdk: jcode\n{steps}");
            assert_computer_use_validation_error(&yaml, &[step_name, "computer_use"]);
        }
    }

    #[test]
    fn validate_config_accepts_computer_use_on_parallel_prompt_child() {
        let config = WorkflowConfig::from_yaml(
            "sdk: jcode\nsteps:\n  checks:\n    parallel:\n      desktop-check:\n        prompt: inspect\n        computer_use: true\n",
        )
        .unwrap_or_else(|error| panic!("{error}"));

        assert_eq!(
            config.steps["checks"]
                .parallel
                .as_ref()
                .map(|children| children["desktop-check"].computer_use),
            Some(Some(true))
        );
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn test_plan_model_field() {
        let yaml = r"
command: [claude, -p]
model: sonnet
plan_model: opus
steps:
  s1:
    command: echo hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(config.model, Some(ModelSpec::Single("sonnet".to_string())));
        assert_eq!(
            config.plan_model,
            Some(ModelSpec::Single("opus".to_string()))
        );
    }

    #[test]
    fn test_model_and_plan_model_accept_array_form() {
        let yaml = r"
command: [claude, -p]
model:
  - anthropic/primary
  - openai/fallback
plan_model:
  - anthropic/planning
  - openai/planning-fallback
steps:
  s1:
    command: echo hi
";

        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let serialized = serde_yaml::to_value(&config).unwrap_or_else(|e| panic!("{e:?}"));

        let model = serialized["model"]
            .as_sequence()
            .unwrap_or_else(|| panic!("model must serialize as an array: {serialized:?}"));
        assert_eq!(
            model.iter().map(|value| value.as_str()).collect::<Vec<_>>(),
            vec![Some("anthropic/primary"), Some("openai/fallback")]
        );

        let plan_model = serialized["plan_model"]
            .as_sequence()
            .unwrap_or_else(|| panic!("plan_model must serialize as an array: {serialized:?}"));
        assert_eq!(
            plan_model
                .iter()
                .map(|value| value.as_str())
                .collect::<Vec<_>>(),
            vec![Some("anthropic/planning"), Some("openai/planning-fallback")]
        );
    }

    #[test]
    fn devin_prompt_limit_resend_is_off_unless_declared() {
        let parse = |retry: &str| {
            let yaml = format!(
                "sdk: jcode\nmodel: anthropic/primary\n{retry}steps:\n  s1:\n    prompt: hi\n"
            );
            let mut config = WorkflowConfig::from_yaml(&yaml).unwrap_or_else(|e| panic!("{e:?}"));
            config.resolve_model_fallbacks();
            config
                .retry
                .is_some_and(|retry| retry.devin_prompt_limit_resend)
        };
        assert!(!parse(""));
        assert!(!parse("retry:\n  model_fallback: true\n"));
        assert!(parse("retry:\n  devin_prompt_limit_resend: true\n"));
    }

    #[test]
    fn test_model_array_chain_preserves_explicit_broader_chains() {
        let yaml = r"
sdk: jcode
model:
  - anthropic/primary:high
  - openai/array-fallback
retry:
  fallback_chains:
    default:
      - google/default-fallback
    anthropic/*:
      - google/provider-fallback
steps:
  s1:
    prompt: hi
";
        let mut config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        config.resolve_model_fallbacks();
        let retry = config
            .retry
            .as_ref()
            .unwrap_or_else(|| panic!("retry policy should be present"));

        assert_eq!(
            retry
                .fallback_chains
                .get("anthropic/primary")
                .map(Vec::as_slice),
            None
        );
        assert_eq!(
            retry.fallback_chains.get("anthropic/*").map(Vec::as_slice),
            Some(["google/provider-fallback".to_string()].as_slice())
        );
    }

    #[test]
    fn test_model_array_respects_explicit_effort_stripped_exact_chain() {
        let yaml = r"
sdk: jcode
model:
  - anthropic/primary:high
  - openai/array-fallback
retry:
  fallback_chains:
    anthropic/primary:
      - google/explicit-fallback
steps:
  s1:
    prompt: hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let retry = config
            .retry
            .as_ref()
            .unwrap_or_else(|| panic!("retry policy should be present"));

        assert_eq!(
            retry
                .fallback_chains
                .get("anthropic/primary")
                .map(Vec::as_slice),
            Some(["google/explicit-fallback".to_string()].as_slice())
        );
        assert!(!retry.fallback_chains.contains_key("anthropic/primary:high"));
    }

    #[test]
    fn test_model_env_override_removes_implicit_array_policy() {
        let _process = lock_process();
        let _guards = crate::test_support::clear_config_override_envs();
        let _model = EnvGuard::set("CRUISE_MODEL", "anthropic/env-model");
        let mut config = WorkflowConfig::from_yaml(
            "sdk: jcode\nmodel: [anthropic/array-model, openai/array-fallback]\nsteps:\n  s1:\n    prompt: hi\n",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));

        assert_eq!(
            config.retry, None,
            "raw parsing must not derive before overrides"
        );
        config
            .apply_env_overrides()
            .unwrap_or_else(|e| panic!("{e:?}"));

        assert_eq!(
            config.model,
            Some(ModelSpec::Single("anthropic/env-model".to_string()))
        );
        assert_eq!(
            config.retry, None,
            "a scalar environment override must not retain array-only policy mode"
        );
    }

    #[test]
    fn test_model_env_override_preserves_explicit_retry_policy() {
        let _process = lock_process();
        let _guards = crate::test_support::clear_config_override_envs();
        let _model = EnvGuard::set("CRUISE_MODEL", "anthropic/env-model");
        let mut config = WorkflowConfig::from_yaml(
            "sdk: jcode\nmodel: [anthropic/array-model, openai/array-fallback]\nretry:\n  model_fallback: false\nsteps:\n  s1:\n    prompt: hi\n",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));

        config
            .apply_env_overrides()
            .unwrap_or_else(|e| panic!("{e:?}"));

        let retry = config
            .retry
            .as_ref()
            .unwrap_or_else(|| panic!("explicit retry policy should remain"));
        assert!(!retry.model_fallback);
        assert_eq!(retry.fallback_chains, HashMap::new());
    }

    #[test]
    fn test_allow_commit_is_rejected_on_group_call() {
        let config = WorkflowConfig::from_yaml(
            "groups:\n  review:\n    steps:\n      one:\n        prompt: hi\nsteps:\n  review-pass:\n    group: review\n    allow_commit: true\n",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        let Err(error) = validate_groups(&config) else {
            panic!("group override should be rejected");
        };
        assert!(error.to_string().contains("allow_commit"));
    }
    #[test]
    fn test_pr_language_field() {
        let yaml = r"
command: [claude, -p]
pr_language: Japanese
steps:
  s1:
    command: echo hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(config.pr_language, Some("Japanese".to_string()));
        assert_eq!(config.effective_pr_language(), "Japanese");
    }

    #[test]
    fn test_pr_language_defaults_to_english_when_omitted() {
        let yaml = r"
command: [claude, -p]
steps:
  s1:
    command: echo hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(config.pr_language, None);
        assert_eq!(config.effective_pr_language(), DEFAULT_PR_LANGUAGE);
    }

    #[test]
    fn test_plan_language_field() {
        // Given: workflow YAML configures a planning language
        let yaml = r"
command: [claude, -p]
plan_language: Japanese
steps:
  s1:
    command: echo hi
";

        // When: the workflow is parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the configured planning language is preserved
        assert_eq!(config.plan_language, Some("Japanese".to_string()));
        assert_eq!(config.effective_plan_language(), "Japanese");
    }

    #[test]
    fn test_plan_language_defaults_to_english_when_omitted() {
        // Given: workflow YAML omits plan_language
        let yaml = r"
command: [claude, -p]
steps:
  s1:
    command: echo hi
";

        // When: the workflow is parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the built-in English default is used
        assert_eq!(config.plan_language, None);
        assert_eq!(config.effective_plan_language(), DEFAULT_PLAN_LANGUAGE);
    }
    #[test]
    fn test_languages_pr_field() {
        let yaml = r"
command: [claude, -p]
languages:
  pr: Japanese
steps:
  s1:
    command: echo hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            config.languages.as_ref().and_then(|l| l.pr.as_deref()),
            Some("Japanese")
        );
        assert_eq!(config.effective_pr_language(), "Japanese");
        assert_eq!(config.deprecated_language_warnings(), [] as [String; 0]);
    }

    #[test]
    fn test_languages_plan_field() {
        let yaml = r"
command: [claude, -p]
languages:
  plan: Japanese
steps:
  s1:
    command: echo hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            config.languages.as_ref().and_then(|l| l.plan.as_deref()),
            Some("Japanese")
        );
        assert_eq!(config.effective_plan_language(), "Japanese");
        assert_eq!(config.deprecated_language_warnings(), [] as [String; 0]);
    }

    #[test]
    fn test_languages_pr_takes_precedence_over_pr_language() {
        let yaml = r"
command: [claude, -p]
pr_language: English
languages:
  pr: Japanese
steps:
  s1:
    command: echo hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(config.effective_pr_language(), "Japanese");
        let warnings = config.deprecated_language_warnings();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("deprecated") && w.contains("pr_language"))
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("ignored") && w.contains("pr_language"))
        );
    }

    #[test]
    fn test_languages_plan_takes_precedence_over_plan_language() {
        let yaml = r"
command: [claude, -p]
plan_language: English
languages:
  plan: Japanese
steps:
  s1:
    command: echo hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(config.effective_plan_language(), "Japanese");
        let warnings = config.deprecated_language_warnings();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("deprecated") && w.contains("plan_language"))
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("ignored") && w.contains("plan_language"))
        );
    }

    #[test]
    fn test_warn_deprecated_emits_for_legacy_fields() {
        let yaml = r"
command: [claude, -p]
pr_language: Japanese
plan_language: Japanese
steps:
  s1:
    command: echo hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let warnings = config.deprecated_language_warnings();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("pr_language") && w.contains("deprecated"))
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("plan_language") && w.contains("deprecated"))
        );
        assert!(!warnings.iter().any(|w| w.contains("ignored")));
    }

    #[test]
    fn test_warn_deprecated_silent_when_new_keys_only() {
        let yaml = r"
command: [claude, -p]
languages:
  pr: Japanese
  plan: Japanese
steps:
  s1:
    command: echo hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(config.deprecated_language_warnings(), [] as [String; 0]);
    }

    #[test]
    fn test_effective_language_trims_and_defaults_blank() {
        let yaml = r#"
command: [claude, -p]
languages:
  pr: "   "
  plan: "   "
steps:
  s1:
    command: echo hi
"#;
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(config.effective_pr_language(), DEFAULT_PR_LANGUAGE);
        assert_eq!(config.effective_plan_language(), DEFAULT_PLAN_LANGUAGE);
    }
    #[test]
    fn test_create_pr_defaults_to_true_and_accepts_false() {
        let default_config = WorkflowConfig::from_yaml("steps:\n  run:\n    command: 'true'\n")
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(default_config.create_pr);

        let no_pr_config =
            WorkflowConfig::from_yaml("create_pr: false\nsteps:\n  run:\n    command: 'true'\n")
                .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(!no_pr_config.create_pr);
    }

    #[test]
    fn test_cleanup_after_pr_field() {
        // Given: workflow YAML enables post-PR cleanup
        let yaml = r"
command: [claude, -p]
cleanup_after_pr: true
steps:
  s1:
    command: echo hi
";

        // When: the workflow is parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the field is true
        assert!(config.cleanup_after_pr());
    }

    #[test]
    fn test_cleanup_after_pr_defaults_to_false_when_omitted() {
        // Given: workflow YAML omits cleanup_after_pr
        let yaml = r"
command: [claude, -p]
steps:
  s1:
    command: echo hi
";

        // When: the workflow is parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the field defaults to false (non-destructive)
        assert!(!config.cleanup_after_pr());
    }

    #[test]
    fn test_force_exec_field() {
        // Given: workflow YAML enables direct execution without the exec subcommand
        let yaml = r"
command: [claude, -p]
force_exec: true
steps:
  s1:
    command: echo hi
";

        // When: the workflow is parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: force_exec is enabled
        assert!(config.force_exec());
    }

    #[test]
    fn test_force_exec_defaults_to_false_when_omitted() {
        // Given: workflow YAML omits force_exec
        let yaml = r"
command: [claude, -p]
steps:
  s1:
    command: echo hi
";

        // When: the workflow is parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: force_exec defaults to false
        assert!(!config.force_exec());
    }

    #[test]
    fn test_step_order_preserved() {
        let config = WorkflowConfig::from_yaml(SAMPLE_YAML).unwrap_or_else(|e| panic!("{e:?}"));
        let step_names: Vec<&str> = config
            .steps
            .keys()
            .map(std::string::String::as_str)
            .collect();
        assert_eq!(
            step_names,
            vec![
                "planning",
                "review_plan",
                "implement",
                "run_tests",
                "commit"
            ]
        );
    }

    #[test]
    fn test_prompt_step_fields() {
        let config = WorkflowConfig::from_yaml(SAMPLE_YAML).unwrap_or_else(|e| panic!("{e:?}"));
        let planning = config
            .steps
            .get("planning")
            .unwrap_or_else(|| panic!("unexpected None"));
        assert_eq!(planning.model, Some("claude-opus-4-5".to_string()));
        assert_eq!(
            planning.instruction,
            Some("You are a senior engineer.".to_string())
        );
        assert!(planning.prompt.is_some());
    }

    #[test]
    fn test_command_step_single() {
        let config = WorkflowConfig::from_yaml(SAMPLE_YAML).unwrap_or_else(|e| panic!("{e:?}"));
        let run_tests = config
            .steps
            .get("run_tests")
            .unwrap_or_else(|| panic!("unexpected None"));
        match run_tests
            .command
            .as_ref()
            .unwrap_or_else(|| panic!("unexpected None"))
        {
            StringOrVec::Single(s) => assert_eq!(s, "cargo test"),
            StringOrVec::Multiple(_) => panic!("Expected Single command"),
        }
    }

    #[test]
    fn test_command_list_field() {
        let yaml = r"
command: [claude, -p]
steps:
  multi:
    command:
      - cargo fmt
      - cargo test
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let step = config
            .steps
            .get("multi")
            .unwrap_or_else(|| panic!("unexpected None"));
        match step
            .command
            .as_ref()
            .unwrap_or_else(|| panic!("unexpected None"))
        {
            StringOrVec::Multiple(cmds) => {
                assert_eq!(cmds.len(), 2);
                assert_eq!(cmds[0], "cargo fmt");
                assert_eq!(cmds[1], "cargo test");
            }
            StringOrVec::Single(_) => panic!("Expected Multiple commands"),
        }
    }

    #[test]
    fn test_option_step_fields() {
        let config = WorkflowConfig::from_yaml(SAMPLE_YAML).unwrap_or_else(|e| panic!("{e:?}"));
        let review = config
            .steps
            .get("review_plan")
            .unwrap_or_else(|| panic!("unexpected None"));
        let options = review
            .option
            .as_ref()
            .unwrap_or_else(|| panic!("unexpected None"));
        assert_eq!(options.len(), 3);
        assert_eq!(
            options[0].selector,
            Some("Approve and continue".to_string())
        );
        assert_eq!(options[0].next, Some("implement".to_string()));
        assert_eq!(options[1].next, Some("planning".to_string()));
        assert_eq!(
            options[2].text_input,
            Some("Other (text input)".to_string())
        );
        assert_eq!(options[2].next, Some("planning".to_string()));
    }

    #[test]
    fn test_if_condition_fields() {
        let config = WorkflowConfig::from_yaml(SAMPLE_YAML).unwrap_or_else(|e| panic!("{e:?}"));
        let commit = config
            .steps
            .get("commit")
            .unwrap_or_else(|| panic!("unexpected None"));
        let if_cond = commit
            .if_condition
            .as_ref()
            .unwrap_or_else(|| panic!("unexpected None"));
        assert_eq!(if_cond.file_changed, Some("implement".to_string()));
    }

    #[test]
    fn test_skip_static_field() {
        let yaml = r"
command: [claude, -p]
steps:
  optional_step:
    command: cargo fmt
    skip: true
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let step = config
            .steps
            .get("optional_step")
            .unwrap_or_else(|| panic!("unexpected None"));
        assert!(matches!(step.skip, Some(SkipCondition::Static(true))));
    }

    #[test]
    fn test_skip_variable_field() {
        let yaml = r"
command: [claude, -p]
steps:
  conditional_skip:
    command: cargo fmt
    skip: prev.success
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let step = config
            .steps
            .get("conditional_skip")
            .unwrap_or_else(|| panic!("unexpected None"));
        match &step.skip {
            Some(SkipCondition::Variable(name)) => assert_eq!(name, "prev.success"),
            _ => panic!("Expected Variable skip condition"),
        }
    }

    #[test]
    fn test_top_level_env() {
        let yaml = r"
command: [claude, -p]
env:
  ANTHROPIC_API_KEY: sk-test
  PROJECT_NAME: myproject
steps:
  step1:
    command: echo hello
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            config.env.get("ANTHROPIC_API_KEY"),
            Some(&"sk-test".to_string())
        );
        assert_eq!(
            config.env.get("PROJECT_NAME"),
            Some(&"myproject".to_string())
        );
    }

    #[test]
    fn test_step_level_env() {
        let yaml = r"
command: [claude, -p]
steps:
  build:
    command: cargo build
    env:
      RUST_LOG: debug
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let build = config
            .steps
            .get("build")
            .unwrap_or_else(|| panic!("unexpected None"));
        assert_eq!(build.env.get("RUST_LOG"), Some(&"debug".to_string()));
    }

    #[test]
    fn test_env_defaults_empty() {
        let yaml = r"
command: [claude, -p]
steps:
  step1:
    command: echo hello
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(config.env, HashMap::new());
        let step = config
            .steps
            .get("step1")
            .unwrap_or_else(|| panic!("unexpected None"));
        assert_eq!(step.env, HashMap::new());
    }

    // --- timeout deserialization tests ---

    #[test]
    fn test_step_timeout_parses_plain_digits() {
        let yaml = r"
command: [echo]
steps:
  build:
    command: cargo build
    timeout: '30'
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let step = config
            .steps
            .get("build")
            .unwrap_or_else(|| panic!("step not found"));
        assert_eq!(step.timeout.as_deref(), Some("30"));
    }

    #[test]
    fn test_step_timeout_parses_minutes() {
        let yaml = r"
command: [echo]
steps:
  build:
    command: cargo build
    timeout: 5m
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let step = config
            .steps
            .get("build")
            .unwrap_or_else(|| panic!("step not found"));
        assert_eq!(step.timeout.as_deref(), Some("5m"));
    }

    #[test]
    fn test_step_timeout_parses_hours() {
        let yaml = r"
command: [echo]
steps:
  build:
    command: cargo build
    timeout: 1h
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let step = config
            .steps
            .get("build")
            .unwrap_or_else(|| panic!("step not found"));
        assert_eq!(step.timeout.as_deref(), Some("1h"));
    }

    #[test]
    fn test_step_timeout_defaults_none() {
        let yaml = r"
command: [echo]
steps:
  build:
    command: cargo build
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let step = config
            .steps
            .get("build")
            .unwrap_or_else(|| panic!("step not found"));
        assert!(step.timeout.is_none(), "timeout should default to None");
    }

    #[test]
    fn test_minimal_config() {
        let yaml = r#"
command: [claude, -p]
steps:
  only_step:
    prompt: "Hello {input}"
"#;
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(config.steps.len(), 1);
    }

    #[test]
    fn test_empty_steps() {
        let yaml = "command: [echo]\nsteps: {}";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(config.steps.len(), 0);
    }

    #[test]
    fn test_missing_steps_error() {
        let yaml = "command: [echo]";
        let result = WorkflowConfig::from_yaml(yaml);
        assert!(result.is_err());
    }

    #[test]
    fn test_command_type_mismatch() {
        let yaml = "command: [echo]\nsteps:\n  s1:\n    command: {foo: bar}";
        let result = WorkflowConfig::from_yaml(yaml);
        assert!(result.is_err());
    }

    #[test]
    fn test_unknown_fields_ignored() {
        // Old configs with `state` or `worktree` fields should still parse.
        let yaml = "command: [echo]\nworktree: true\nstate: .cruise/state.json\nsteps:\n  s1:\n    command: echo hi";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert_ne!(config.steps.len(), 0);
    }

    #[test]
    fn test_group_config_parse() {
        let yaml = r"
command: [claude, -p]
groups:
  review:
    if:
      file-changed: test
    max_retries: 3
steps:
  test:
    command: cargo test
  simplify:
    group: review
    prompt: /simplify
  ai-antipattern:
    group: review
    prompt: /ai-antipattern
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(config.groups.contains_key("review"));
        let review = &config.groups["review"];
        assert_eq!(review.max_retries, Some(3));
        assert!(review.if_condition.is_some());
        assert_eq!(
            review
                .if_condition
                .as_ref()
                .unwrap_or_else(|| panic!("unexpected None"))
                .file_changed,
            Some("test".to_string())
        );
        let simplify = config
            .steps
            .get("simplify")
            .unwrap_or_else(|| panic!("unexpected None"));
        assert_eq!(simplify.group, Some("review".to_string()));
    }

    #[test]
    fn test_validate_groups_ok() {
        let yaml = r"
command: [claude, -p]
groups:
  review:
    max_retries: 2
    steps:
      simplify:
        prompt: /simplify
      ai-antipattern:
        prompt: /ai-antipattern
steps:
  build:
    command: cargo build
  review-pass:
    group: review
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(validate_groups(&config).is_ok());
    }

    #[test]
    fn test_validate_groups_undefined_group() {
        let yaml = r"
command: [claude, -p]
groups: {}
steps:
  step1:
    group: nonexistent
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_groups(&config);
        assert!(result.is_err());
        assert!(err_string(result).contains("undefined group"));
    }

    #[test]
    fn test_validate_groups_multiple_call_sites_ok() {
        // New-style: same group invoked from multiple non-consecutive call sites is valid
        let yaml = r"
command: [claude, -p]
groups:
  review:
    max_retries: 2
    steps:
      simplify:
        prompt: /simplify
steps:
  test1:
    command: cargo test --lib
  review-after-lib:
    group: review
  test2:
    command: cargo test --doc
  review-after-doc:
    group: review
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(validate_groups(&config).is_ok());
    }

    #[test]
    fn test_validate_groups_step_has_individual_if() {
        let yaml = r"
command: [claude, -p]
groups:
  review:
    max_retries: 2
    steps:
      step1:
        command: echo hi
steps:
  call-review:
    group: review
    if:
      file-changed: step1
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_groups(&config);
        assert!(result.is_err());
        assert!(err_string(result).contains("individual 'if'"));
    }

    #[test]
    fn test_validate_groups_rejects_old_membership_style() {
        let yaml = r"
command: [claude, -p]
groups:
  review:
    steps:
      simplify:
        prompt: /simplify
steps:
  review-pass:
    group: review
    prompt: /legacy
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_groups(&config);
        assert!(result.is_err());
        let msg = err_string(result);
        assert!(
            msg.contains("old membership style") || msg.contains("groups.<name>.steps"),
            "expected migration hint in: {msg}"
        );
    }

    #[test]
    fn test_validate_groups_rejects_prompt_file_old_membership_style() {
        let yaml = r"
command: [claude, -p]
groups:
  review:
    steps:
      simplify:
        prompt: /simplify
steps:
  review-pass:
    group: review
    prompt_file: prompts/review.md
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_groups(&config);
        assert!(result.is_err());
        assert!(err_string(result).contains("old membership style"));
    }

    #[test]
    fn test_validate_groups_rejects_empty_group() {
        let yaml = r"
command: [echo]
groups:
  review:
    steps: {}
steps:
  review-pass:
    group: review
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_groups(&config);
        assert!(result.is_err());
        assert!(
            err_string(result).contains("empty"),
            "expected empty-group error"
        );
    }

    #[test]
    fn test_after_pr_field_parse() {
        // Given: YAML with after-pr steps containing pr.number / pr.url placeholders
        let yaml = r#"
command: [claude, -p]
steps:
  implement:
    prompt: "Implement: {input}"
  test:
    command: cargo test
after-pr:
  notify:
    command: "echo 'PR #{pr.number} created: {pr.url}'"
  label:
    command: "gh pr edit {pr.number} --add-label enhancement"
"#;
        // When: parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // Then: after_pr has 2 steps in order
        assert_eq!(config.after_pr.len(), 2);
        let keys: Vec<&str> = config
            .after_pr
            .keys()
            .map(std::string::String::as_str)
            .collect();
        assert_eq!(keys, vec!["notify", "label"]);
    }

    #[test]
    fn test_after_pr_field_default_empty() {
        // Given: YAML without after-pr field
        let yaml = r#"
command: [claude, -p]
steps:
  implement:
    prompt: "Implement: {input}"
"#;
        // When: parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // Then: after_pr defaults to empty IndexMap
        assert_eq!(config.after_pr.len(), 0);
    }

    #[test]
    fn test_after_pr_step_fields() {
        // Given: YAML where after-pr step uses command field
        let yaml = r#"
command: [claude, -p]
steps:
  build:
    command: cargo build
after-pr:
  notify:
    command: "echo done"
"#;
        // When: parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // Then: after_pr step has the command field set
        let notify = config
            .after_pr
            .get("notify")
            .unwrap_or_else(|| panic!("unexpected None"));
        match notify
            .command
            .as_ref()
            .unwrap_or_else(|| panic!("unexpected None"))
        {
            StringOrVec::Single(s) => assert_eq!(s, "echo done"),
            StringOrVec::Multiple(_) => panic!("Expected Single command"),
        }
    }

    // --- New group schema: groups.<name>.steps ---

    #[test]
    fn test_group_config_with_steps_parse() {
        // Given: YAML with groups that define steps inside them
        let yaml = r"
command: [claude, -p]
groups:
  review:
    if:
      file-changed: test
    max_retries: 3
    steps:
      simplify:
        prompt: /simplify
      coderabbit:
        prompt: /cr
steps:
  test:
    command: cargo test
  review-pass:
    group: review
";
        // When: parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // Then: group has steps with correct count and order
        let review = &config.groups["review"];
        assert_eq!(review.max_retries, Some(3));
        assert_eq!(review.steps.len(), 2);
        let step_names: Vec<&str> = review
            .steps
            .keys()
            .map(std::string::String::as_str)
            .collect();
        assert_eq!(step_names, vec!["simplify", "coderabbit"]);
    }

    #[test]
    fn test_group_call_step_parse() {
        // Given: YAML where a top-level step is a pure group call (no prompt/command)
        let yaml = r"
command: [claude, -p]
groups:
  review:
    steps:
      simplify:
        prompt: /simplify
steps:
  test:
    command: cargo test
  review-pass:
    group: review
";
        // When: parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // Then: group call step only has group set
        let review_pass = config
            .steps
            .get("review-pass")
            .unwrap_or_else(|| panic!("unexpected None"));
        assert_eq!(review_pass.group, Some("review".to_string()));
        assert!(review_pass.prompt.is_none());
        assert!(review_pass.command.is_none());
    }

    #[test]
    fn test_group_call_same_group_multiple_call_sites_parse() {
        // Given: YAML where same group is invoked from two different top-level steps
        let yaml = r"
command: [claude, -p]
groups:
  review:
    steps:
      simplify:
        prompt: /simplify
steps:
  test1:
    command: cargo test --lib
  review-after-lib:
    group: review
  test2:
    command: cargo test --doc
  review-after-doc:
    group: review
";
        // When: parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // Then: both call sites reference the same group
        assert_eq!(
            config.steps["review-after-lib"].group,
            Some("review".to_string())
        );
        assert_eq!(
            config.steps["review-after-doc"].group,
            Some("review".to_string())
        );
        // And: step order in top-level steps is preserved
        let keys: Vec<&str> = config
            .steps
            .keys()
            .map(std::string::String::as_str)
            .collect();
        assert_eq!(
            keys,
            vec!["test1", "review-after-lib", "test2", "review-after-doc"]
        );
    }

    // --- if.no-file-changes parse tests ---

    #[test]
    fn test_if_no_file_changes_failed_parses() {
        // Given: a step with if.no-file-changes: failed
        let yaml = r"
command: [echo]
steps:
  implement:
    command: cargo build
    if:
      no-file-changes: failed
";
        // When: parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // Then: the no_file_changes condition holds the `failed` action
        let nfc = config
            .steps
            .get("implement")
            .unwrap_or_else(|| panic!("step not found"))
            .if_condition
            .as_ref()
            .unwrap_or_else(|| panic!("if_condition not set"))
            .no_file_changes
            .as_ref()
            .unwrap_or_else(|| panic!("no_file_changes not set"));
        assert_eq!(*nfc, NoFileChangesAction::Failed);
    }

    #[test]
    fn test_if_no_file_changes_retry_parses() {
        // Given: a step with if.no-file-changes: retry
        let yaml = r"
command: [echo]
steps:
  implement:
    command: cargo build
    if:
      no-file-changes: retry
";
        // When: parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // Then: the no_file_changes condition holds the `retry` action
        let nfc = config
            .steps
            .get("implement")
            .unwrap_or_else(|| panic!("step not found"))
            .if_condition
            .as_ref()
            .unwrap_or_else(|| panic!("if_condition not set"))
            .no_file_changes
            .as_ref()
            .unwrap_or_else(|| panic!("no_file_changes not set"));
        assert_eq!(*nfc, NoFileChangesAction::Retry);
    }

    #[test]
    fn test_if_no_file_changes_and_file_changed_coexist_in_parse() {
        // Given: a step with both if.file-changed and if.no-file-changes
        let yaml = r"
command: [echo]
steps:
  implement:
    command: cargo build
    if:
      file-changed: implement
      no-file-changes: retry
";
        // When: parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // Then: both fields are present
        let implement = config
            .steps
            .get("implement")
            .unwrap_or_else(|| panic!("step not found"));
        let if_cond = implement
            .if_condition
            .as_ref()
            .unwrap_or_else(|| panic!("if_condition not set"));
        assert_eq!(if_cond.file_changed, Some("implement".to_string()));
        assert_eq!(if_cond.no_file_changes, Some(NoFileChangesAction::Retry));
    }

    #[test]
    fn test_if_no_file_changes_rejects_legacy_object_form() {
        // Given: a step using the removed object form { fail: true }
        let yaml = r"
command: [echo]
steps:
  implement:
    command: cargo build
    if:
      no-file-changes:
        fail: true
";
        // When: parsed
        let result = WorkflowConfig::from_yaml(yaml);
        // Then: parsing fails -- the object form was removed without backward compatibility
        assert!(
            result.is_err(),
            "legacy object form must be rejected, got: {result:?}"
        );
    }

    #[test]
    fn test_if_no_file_changes_rejects_removed_legacy_field() {
        // Given: a step using the removed top-level legacy field
        let yaml = r"
command: [echo]
steps:
  implement:
    command: cargo build
    fail-if-no-file-changes: true
";
        // When: parsed
        let result = WorkflowConfig::from_yaml(yaml);
        // Then: parsing fails instead of silently ignoring the removed field
        let err = result.map_or_else(|e| e, |_| panic!("removed legacy field must be rejected"));
        assert!(
            err.to_string().contains("fail-if-no-file-changes"),
            "error should name the removed field, got: {err}"
        );
    }

    #[test]
    fn test_if_no_file_changes_serializes_as_lowercase_string() {
        // Given: each supported action
        // When: serialized for a workflow config
        let retry =
            serde_yaml::to_value(NoFileChangesAction::Retry).unwrap_or_else(|e| panic!("{e:?}"));
        let failed =
            serde_yaml::to_value(NoFileChangesAction::Failed).unwrap_or_else(|e| panic!("{e:?}"));
        // Then: actions use the public YAML strings, not Rust variant names or objects
        assert_eq!(retry.as_str(), Some("retry"));
        assert_eq!(failed.as_str(), Some("failed"));
    }

    #[test]
    fn test_if_no_file_changes_rejects_invalid_value() {
        // Given: a step with an unknown no-file-changes value ('fail' instead of 'failed')
        let yaml = r"
command: [echo]
steps:
  implement:
    command: cargo build
    if:
      no-file-changes: fail
";
        // When: parsed
        let result = WorkflowConfig::from_yaml(yaml);
        // Then: parsing fails because only 'retry' and 'failed' are accepted
        assert!(
            result.is_err(),
            "invalid no-file-changes value must be rejected, got: {result:?}"
        );
    }

    // --- if.fail deserialization tests ---

    #[test]
    fn test_if_fail_string_form_parses() {
        let yaml = r"
command: [echo]
steps:
  build:
    command: cargo build
    if:
      fail: rollback
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let step = config
            .steps
            .get("build")
            .unwrap_or_else(|| panic!("step not found"));
        let if_cond = step
            .if_condition
            .as_ref()
            .unwrap_or_else(|| panic!("if_condition not set"));
        match if_cond
            .fail
            .as_ref()
            .unwrap_or_else(|| panic!("fail not set"))
        {
            FailAction::Goto(name) => assert_eq!(name, "rollback"),
            FailAction::Detailed(_) => panic!("Expected FailAction::Goto"),
        }
    }

    #[test]
    fn test_if_fail_retry_object_form_parses() {
        let yaml = r"
command: [echo]
steps:
  flaky:
    command: ./flaky-test.sh
    if:
      fail:
        retry: true
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let step = config
            .steps
            .get("flaky")
            .unwrap_or_else(|| panic!("step not found"));
        let if_cond = step
            .if_condition
            .as_ref()
            .unwrap_or_else(|| panic!("if_condition not set"));
        match if_cond
            .fail
            .as_ref()
            .unwrap_or_else(|| panic!("fail not set"))
        {
            FailAction::Detailed(d) => {
                assert!(d.retry, "retry should be true");
            }
            FailAction::Goto(_) => panic!("Expected FailAction::Detailed"),
        }
    }

    #[test]
    fn test_if_fail_defaults_none() {
        let yaml = r"
command: [echo]
steps:
  build:
    command: cargo build
    if:
      file-changed: implement
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let step = config
            .steps
            .get("build")
            .unwrap_or_else(|| panic!("step not found"));
        let if_cond = step
            .if_condition
            .as_ref()
            .unwrap_or_else(|| panic!("if_condition not set"));
        assert!(if_cond.fail.is_none(), "fail should default to None");
    }

    // --- if.no-file-changes validation tests ---

    #[test]
    fn test_validate_if_conditions_rejects_no_file_changes_in_after_pr() {
        // Given: an after-pr step with if.no-file-changes: failed
        let yaml = r"
command: [echo]
steps:
  build:
    command: cargo build
after-pr:
  notify:
    command: echo done
    if:
      no-file-changes: failed
";
        // When: validate_if_conditions is called
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_if_conditions(&config);
        // Then: returns an error because no-file-changes in after-pr is unsupported
        assert!(
            result.is_err(),
            "expected Err for after-pr + no-file-changes"
        );
        let msg = err_string(result);
        assert!(
            msg.contains("after-pr") || msg.contains("notify"),
            "error should mention after-pr step, got: {msg}"
        );
    }

    #[test]
    fn test_validate_if_conditions_rejects_no_file_changes_in_group_if() {
        // Given: a group with if.no-file-changes set (group-level no-file-changes is unsupported)
        let yaml = r"
command: [echo]
groups:
  review:
    if:
      no-file-changes: failed
    steps:
      simplify:
        prompt: /simplify
steps:
  test:
    command: cargo test
  review-pass:
    group: review
";
        // When: validate_if_conditions is called
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_if_conditions(&config);
        // Then: returns an error because no-file-changes in group-level if is unsupported
        assert!(
            result.is_err(),
            "expected Err for group-level no-file-changes"
        );
        let msg = err_string(result);
        assert!(
            msg.contains("group") || msg.contains("review"),
            "error should mention group, got: {msg}"
        );
    }

    #[test]
    fn test_validate_if_conditions_rejects_head_changed_in_group_if() {
        let yaml = r"
command: [echo]
groups:
  review:
    if:
      head-changed: test
    steps:
      simplify:
        prompt: /simplify
steps:
  test:
    command: cargo test
  review-pass:
    group: review
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let message = err_string(validate_if_conditions(&config));
        assert!(
            message.contains("if.head-changed") && message.contains("group"),
            "unexpected validation error: {message}"
        );
    }

    #[test]
    fn test_validate_if_conditions_rejects_head_with_file_change_conditions() {
        for (condition, conflicting_condition) in [
            ("file-changed: test", "if.file-changed"),
            ("no-file-changes: failed", "if.no-file-changes"),
        ] {
            let yaml = format!(
                "command: [echo]\nsteps:\n  test:\n    command: cargo test\n    if:\n      {condition}\n      head-changed: test\n"
            );
            let config =
                WorkflowConfig::from_yaml(&yaml).unwrap_or_else(|error| panic!("{error:?}"));
            let message = err_string(validate_if_conditions(&config));
            assert!(
                message.contains("if.head-changed") && message.contains(conflicting_condition),
                "unexpected validation error: {message}"
            );
        }
    }

    #[test]
    fn test_validate_if_conditions_ok_for_failed() {
        // Given: a step with if.no-file-changes: failed (valid)
        let yaml = r"
command: [echo]
steps:
  implement:
    command: cargo build
    if:
      no-file-changes: failed
";
        // When: validate_if_conditions is called
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_if_conditions(&config);
        // Then: no error
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
    }

    #[test]
    fn test_validate_if_conditions_ok_for_retry() {
        // Given: a step with if.no-file-changes: retry (valid)
        let yaml = r"
command: [echo]
steps:
  implement:
    command: cargo build
    if:
      no-file-changes: retry
  done:
    command: echo done
";
        // When: validate_if_conditions is called
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_if_conditions(&config);
        // Then: no error
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
    }

    // --- timeout validation tests ---

    #[test]
    fn test_validate_rejects_invalid_timeout_string() {
        let yaml = r"
command: [echo]
steps:
  build:
    command: cargo build
    timeout: abc
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_timeouts(&config);
        assert!(result.is_err(), "expected Err for invalid timeout 'abc'");
        let msg = err_string(result);
        assert!(
            msg.contains("timeout"),
            "error should mention timeout, got: {msg}"
        );
    }

    #[test]
    fn test_validate_rejects_zero_timeout() {
        let yaml = r"
command: [echo]
steps:
  build:
    command: cargo build
    timeout: '0'
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_timeouts(&config);
        assert!(result.is_err(), "expected Err for zero timeout");
    }

    #[test]
    fn test_validate_accepts_valid_timeout() {
        let yaml = r"
command: [echo]
steps:
  build:
    command: cargo build
    timeout: '30'
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_timeouts(&config);
        assert!(
            result.is_ok(),
            "expected Ok for valid timeout, got: {result:?}"
        );
    }

    #[test]
    fn test_validate_accepts_timeout_with_suffix() {
        let yaml = r"
command: [echo]
steps:
  build:
    command: cargo build
    timeout: 5m
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_timeouts(&config);
        assert!(result.is_ok(), "expected Ok for '5m', got: {result:?}");
    }

    // --- if.fail validation tests ---

    #[test]
    fn test_validate_rejects_if_fail_on_after_pr_prompt_or_retry() {
        for step in [
            "prompt: summarize\n    if:\n      fail: notify",
            "command: echo done\n    if:\n      fail:\n        retry: true",
        ] {
            let yaml = format!(
                "command: [echo]\nsteps:\n  build:\n    command: cargo build\nafter-pr:\n  notify:\n    command: echo notify\n  report:\n    {step}\n"
            );
            let config = WorkflowConfig::from_yaml(&yaml).unwrap_or_else(|e| panic!("{e:?}"));
            let msg = err_string(validate_if_conditions(&config));
            assert!(
                msg.contains("after-pr") && msg.contains("report"),
                "error should mention the after-pr step, got: {msg}"
            );
        }
    }

    #[test]
    fn test_validate_accepts_if_fail_jump_on_after_pr_command() {
        let yaml = r"
command: [echo]
steps:
  build:
    command: cargo build
after-pr:
  check:
    command: echo check
    next: done
    if:
      fail: repair
  repair:
    command: echo repair
  done:
    command: echo done
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_config(&config);
        assert!(
            result.is_ok(),
            "expected an after-pr command jump to validate: {result:?}"
        );
    }

    #[test]
    fn test_validate_accepts_if_fail_on_native_squash_merge() {
        let yaml = r"
command: [echo]
flags:
  merge: {}
steps:
  build:
    command: cargo build
after-pr:
  sync:
    command: echo sync
  squash-merge:
    squash-merge: true
    flag: merge
    if:
      fail: sync
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_config(&config);
        assert!(
            result.is_ok(),
            "expected native squash-merge recovery route to validate: {result:?}"
        );
    }

    #[test]
    fn test_validate_rejects_if_fail_at_group_level() {
        let yaml = r"
command: [echo]
groups:
  review:
    if:
      fail: rollback
    steps:
      simplify:
        prompt: /simplify
steps:
  test:
    command: cargo test
  review-pass:
    group: review
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_if_conditions(&config);
        assert!(result.is_err(), "expected Err for if.fail at group level");
        let msg = err_string(result);
        assert!(
            msg.contains("group"),
            "error should mention group, got: {msg}"
        );
    }

    #[test]
    fn test_validate_accepts_if_fail_retry_only() {
        let yaml = r"
command: [echo]
steps:
  flaky:
    command: ./test.sh
    if:
      fail:
        retry: true
  done:
    command: echo done
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_if_conditions(&config);
        assert!(
            result.is_ok(),
            "expected Ok for valid if.fail.retry, got: {result:?}"
        );
    }

    #[test]
    fn test_validate_accepts_if_fail_goto_only() {
        let yaml = r"
command: [echo]
steps:
  build:
    command: cargo build
    if:
      fail: rollback
  rollback:
    command: echo rolled back
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_if_conditions(&config);
        assert!(
            result.is_ok(),
            "expected Ok for valid if.fail string, got: {result:?}"
        );
    }

    // --- JSON Schema tests ---

    fn load_schema() -> &'static serde_json::Value {
        use std::sync::OnceLock;
        static SCHEMA: OnceLock<serde_json::Value> = OnceLock::new();
        SCHEMA.get_or_init(|| {
            serde_json::from_str(include_str!("../cruise-schema.json"))
                .unwrap_or_else(|e| panic!("cruise-schema.json is not valid JSON: {e}"))
        })
    }

    /// Returns the "properties" object from a `$defs/{def_name}` definition.
    fn def_properties<'a>(
        schema: &'a serde_json::Value,
        def_name: &str,
    ) -> &'a serde_json::Map<String, serde_json::Value> {
        schema["$defs"][def_name]["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{def_name} properties not found in schema $defs"))
    }

    /// Asserts that all `expected_fields` exist as keys in `props`.
    fn assert_has_fields(
        props: &serde_json::Map<String, serde_json::Value>,
        expected_fields: &[&str],
        type_name: &str,
    ) {
        for field in expected_fields {
            assert!(
                props.contains_key(*field),
                "{type_name} schema must contain field '{field}'"
            );
        }
    }

    /// Asserts that `field_def` uses `oneOf` containing the given type variants.
    fn assert_oneof_types(
        field_def: &serde_json::Value,
        expected_types: &[&str],
        field_name: &str,
    ) {
        assert!(
            field_def.get("oneOf").is_some(),
            "{field_name} must use 'oneOf'; got: {field_def}"
        );
        let one_of = field_def["oneOf"]
            .as_array()
            .unwrap_or_else(|| panic!("{field_name} oneOf must be a JSON array"));
        for expected in expected_types {
            assert!(
                one_of.iter().any(|v| v["type"].as_str() == Some(expected)),
                "{field_name} oneOf must include '{expected}' variant"
            );
        }
    }

    #[test]
    fn test_schema_is_valid_json() {
        let schema = load_schema();
        assert!(schema.is_object(), "schema root must be a JSON object");
    }

    #[test]
    fn test_schema_has_meta_fields() {
        let schema = load_schema();
        assert!(
            schema.get("$schema").is_some(),
            "schema must have a $schema field"
        );
        assert_eq!(
            schema["type"].as_str(),
            Some("object"),
            "root type must be 'object'"
        );
        assert!(
            schema.get("properties").is_some(),
            "schema must have properties"
        );
    }

    #[test]
    fn test_schema_workflow_config_required_fields() {
        let schema = load_schema();
        let required = schema["required"]
            .as_array()
            .unwrap_or_else(|| panic!("schema must have a 'required' array"));
        // `command` is optional: a jcode SDK-backed config omits it.
        // Only `steps` is always required.
        assert!(
            required.iter().any(|v| v.as_str() == Some("steps")),
            "'steps' must be in required"
        );
        assert!(
            schema["properties"].get("sdk").is_some(),
            "schema must expose an 'sdk' property"
        );
        assert_eq!(
            schema["properties"]["sdk"]["enum"],
            serde_json::json!(["jcode", "devin"])
        );
    }

    #[test]
    fn test_schema_workflow_config_has_expected_properties() {
        let schema = load_schema();
        let props = schema["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("schema must have a 'properties' object"));
        assert_has_fields(
            props,
            &[
                "command",
                "model",
                "plan_model",
                "interactive_planning",
                "pr_language",
                "plan_language",
                "languages",
                "commit_message_template",
                "pr_body_template",
                "env",
                "force_exec",
                "disallowed_tools",
                "computer_use",
                "groups",
                "returns",
                "steps",
                "after-pr",
                "mcp_servers",
                "flags",
            ],
            "WorkflowConfig",
        );
    }

    #[test]
    fn test_schema_mcp_servers_is_a_named_server_map() {
        let schema = load_schema();
        let mcp_servers = &schema["properties"]["mcp_servers"];
        assert_eq!(mcp_servers["type"].as_str(), Some("object"));
        assert_eq!(
            mcp_servers["propertyNames"]["pattern"].as_str(),
            Some("^[A-Za-z0-9_-]+$")
        );
        assert_eq!(
            mcp_servers["propertyNames"]["not"]["const"].as_str(),
            Some("cruise")
        );
        assert_eq!(
            mcp_servers["additionalProperties"]["$ref"].as_str(),
            Some("#/$defs/McpServerConfig")
        );
    }

    #[test]
    fn test_schema_mcp_server_config_has_expected_fields() {
        let schema = load_schema();
        let server = &schema["$defs"]["McpServerConfig"];
        let props = def_properties(schema, "McpServerConfig");
        assert_has_fields(
            props,
            &["type", "command", "args", "env", "headers"],
            "McpServerConfig",
        );
        assert_eq!(server["additionalProperties"].as_bool(), Some(false));
        assert_eq!(server["required"], serde_json::json!(["command"]));
        assert_eq!(
            server["properties"]["type"]["enum"],
            serde_json::json!(["stdio"])
        );
        assert_eq!(server["properties"]["headers"]["maxProperties"], 0);
        assert!(server["properties"].get("url").is_none());
    }

    #[test]
    fn test_schema_mcp_stdio_requires_command_and_rejects_remote_fields() {
        let schema = load_schema();
        let server = &schema["$defs"]["McpServerConfig"];
        assert_eq!(server["required"], serde_json::json!(["command"]));
        assert_eq!(
            server["properties"]["type"]["enum"],
            serde_json::json!(["stdio"])
        );
        assert!(server["properties"].get("url").is_none());
        assert_eq!(server["properties"]["headers"]["maxProperties"], 0);
    }

    #[test]
    fn test_schema_command_is_array_of_strings() {
        let schema = load_schema();
        let command_prop = &schema["properties"]["command"];
        assert_eq!(
            command_prop["type"].as_str(),
            Some("array"),
            "command must have type 'array'"
        );
        assert_eq!(
            command_prop["items"]["type"].as_str(),
            Some("string"),
            "command items must have type 'string'"
        );
    }

    fn assert_object_map_property(schema: &serde_json::Value, prop_name: &str) {
        let prop = &schema["properties"][prop_name];
        assert_eq!(
            prop["type"].as_str(),
            Some("object"),
            "{prop_name} must have type 'object'"
        );
        assert!(
            prop.get("additionalProperties").is_some(),
            "{prop_name} must define additionalProperties"
        );
    }

    #[test]
    fn test_schema_steps_is_object_with_step_config() {
        let schema = load_schema();
        assert_object_map_property(schema, "steps");
    }

    #[test]
    fn test_schema_step_config_has_expected_properties() {
        let schema = load_schema();
        let step_props = def_properties(schema, "StepConfig");
        assert_has_fields(
            step_props,
            &[
                "model",
                "prompt",
                "allow_commit",
                "disallowed_tools",
                "computer_use",
                "instruction",
                "plan",
                "option",
                "command",
                "next",
                "skip",
                "when",
                "if",
                "env",
                "group",
                "workflow_call",
                "on_return",
                "return",
                "timeout",
                "prompt_file",
                "output_file",
                "flag",
            ],
            "StepConfig",
        );
        assert!(
            !step_props.contains_key("fail-if-no-file-changes"),
            "removed fail-if-no-file-changes must not remain in the StepConfig schema"
        );
    }

    #[test]
    fn test_schema_disallowed_tools_constrains_prompt_and_parallel_children() {
        let schema = load_schema();
        for properties in [
            &schema["properties"],
            &schema["$defs"]["StepConfig"]["properties"],
        ] {
            assert_eq!(properties["disallowed_tools"]["type"], "array");
            assert_eq!(
                properties["disallowed_tools"]["items"]["$ref"],
                "#/$defs/ToolRestriction"
            );
        }
        assert_eq!(schema["$defs"]["ToolRestriction"]["type"], "string");
        let rules = schema["$defs"]["StepConfig"]["allOf"]
            .as_array()
            .unwrap_or_else(|| panic!("StepConfig rules must exist"));
        let rule = rules
            .iter()
            .find(|rule| rule["if"]["required"] == serde_json::json!(["disallowed_tools"]))
            .unwrap_or_else(|| panic!("disallowed_tools must require prompts"));
        assert_eq!(
            rule["then"]["oneOf"],
            serde_json::json!([
                {"required": ["prompt"]}, {"required": ["prompt_file"]}
            ])
        );
        for field in ["parallel", "group", "workflow_call", "squash-merge"] {
            let rule = rules
                .iter()
                .find(|rule| rule["if"]["required"] == serde_json::json!([field]))
                .unwrap_or_else(|| panic!("missing rule for {field}"));
            assert_eq!(
                rule["then"]["properties"]["disallowed_tools"]["maxItems"],
                0
            );
        }
        assert_eq!(
            schema["$defs"]["ParallelChild"]["properties"]["disallowed_tools"]["$ref"],
            "#/$defs/StepConfig/properties/disallowed_tools"
        );
        assert_eq!(
            schema["$defs"]["ParallelChild"]["allOf"][0]["then"]["properties"]["disallowed_tools"]
                ["maxItems"],
            0
        );
    }

    #[test]
    fn test_schema_computer_use_is_boolean_and_available_to_parallel_children() {
        let schema = load_schema();
        assert_eq!(
            schema["properties"]["computer_use"]["type"].as_str(),
            Some("boolean")
        );
        let description = schema["properties"]["computer_use"]["description"]
            .as_str()
            .unwrap_or_else(|| panic!("computer_use schema description must be a string"))
            .to_lowercase();
        for required_term in ["false", "jcode", "macos", "command"] {
            assert!(
                description.contains(required_term),
                "computer_use schema description must mention {required_term}"
            );
        }
        let child_property = &schema["$defs"]["ParallelChild"]["properties"]["computer_use"];
        assert_eq!(
            child_property["$ref"].as_str(),
            Some("#/$defs/StepConfig/properties/computer_use")
        );
    }

    #[test]
    fn test_schema_computer_use_requires_prompt_and_excludes_non_prompt_steps() {
        let schema = load_schema();
        let rules = schema["$defs"]["StepConfig"]["allOf"]
            .as_array()
            .unwrap_or_else(|| panic!("StepConfig allOf must be an array"));

        let rule = rules
            .iter()
            .find(|rule| {
                rule["if"]["required"]
                    .as_array()
                    .is_some_and(|required| required.iter().any(|value| value == "computer_use"))
            })
            .unwrap_or_else(|| panic!("StepConfig schema must constrain computer_use steps"));
        let prompt_alternatives = rule["then"]["oneOf"]
            .as_array()
            .unwrap_or_else(|| panic!("computer_use steps must require a prompt form"));
        for prompt_field in ["prompt", "prompt_file"] {
            assert!(
                prompt_alternatives
                    .iter()
                    .any(|alternative| alternative["required"] == serde_json::json!([prompt_field])),
                "computer_use steps must accept {prompt_field} prompts"
            );
        }

        for context in ["command", "option", "parallel", "group", "workflow_call"] {
            assert_eq!(
                rule["then"]["properties"][context]["type"].as_str(),
                Some("null"),
                "StepConfig schema must reject computer_use on {context} steps"
            );
        }
    }

    #[test]
    fn test_schema_no_file_changes_is_string_enum() {
        // Given: the IfCondition schema definition
        let schema = load_schema();
        let if_props = def_properties(schema, "IfCondition");
        let nfc = &if_props["no-file-changes"];
        // Then: no-file-changes is a string enum restricted to retry|failed
        assert_eq!(
            nfc["type"].as_str(),
            Some("string"),
            "no-file-changes must have type 'string'; got: {nfc}"
        );
        let variants = nfc["enum"]
            .as_array()
            .unwrap_or_else(|| panic!("no-file-changes must declare an enum; got: {nfc}"));
        let mut names: Vec<&str> = variants
            .iter()
            .map(|v| {
                v.as_str()
                    .unwrap_or_else(|| panic!("enum entry must be a string"))
            })
            .collect();
        names.sort_unstable();
        assert_eq!(names, vec!["failed", "retry"]);
    }

    #[test]
    fn test_schema_prompt_file_has_expected_type_and_exclusion_rule() {
        let schema = load_schema();
        let step = &schema["$defs"]["StepConfig"];
        let prompt_file = &step["properties"]["prompt_file"];
        assert_eq!(
            prompt_file["type"].as_array().map(|types| {
                types
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect::<Vec<_>>()
            }),
            Some(vec!["string", "null"]),
            "prompt_file must accept strings and YAML null (`~`)"
        );

        let exclusions = step["allOf"]
            .as_array()
            .unwrap_or_else(|| panic!("StepConfig allOf must be an array"));
        assert!(exclusions.iter().any(|rule| {
            rule["not"]["required"].as_array().is_some_and(|required| {
                required.iter().any(|v| v.as_str() == Some("prompt"))
                    && required.iter().any(|v| v.as_str() == Some("prompt_file"))
            })
        }));
    }

    #[test]
    fn parallel_config_round_trips_and_rejects_unsupported_children() {
        let valid = WorkflowConfig::from_yaml(
            "steps:\n  checks:\n    parallel:\n      lint: { command: cargo clippy }\n      review: { prompt: Review changes }\n",
        ).unwrap_or_else(|e| panic!("{e}"));
        validate_config(&valid).unwrap_or_else(|e| panic!("{e}"));
        let serialized = serde_yaml::to_string(&valid).unwrap_or_else(|e| panic!("{e}"));
        let restored = WorkflowConfig::from_yaml(&serialized).unwrap_or_else(|e| panic!("{e}"));
        validate_config(&restored).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            restored.steps["checks"]
                .parallel
                .as_ref()
                .map(IndexMap::len),
            Some(2)
        );

        for child in [
            "{}",
            "{ command: [] }",
            "{ prompt: review, command: 'true' }",
            "{ prompt: review, prompt_file: review.md }",
            "{ command: 'true', next: done }",
            "{ command: 'true', if: { fail: done } }",
            "{ command: 'true', instruction: input }",
            "{ command: 'true', plan: plan.md }",
            "{ prompt: review, allow_commit: true }",
            "{ option: [] }",
            "{ group: review }",
            "{ workflow_call: review.yml }",
            "{ parallel: { nested: { command: 'true' } } }",
            "{ command: 'true', timeout: '0' }",
            "{ command: 'true', when: { exists: '[' } }",
            "{ command: 'true', when: { exists: '' } }",
        ] {
            let yaml = format!("steps:\n  checks:\n    parallel:\n      bad: {child}\n");
            let config =
                WorkflowConfig::from_yaml(&yaml).unwrap_or_else(|e| panic!("{child}: {e}"));
            let error = validate_config(&config)
                .err()
                .unwrap_or_else(|| panic!("accepted {child}"));
            assert!(error.to_string().contains("checks/bad"), "{error}");
            assert!(
                crate::workflow::compile(config).is_err(),
                "compile accepted {child}"
            );
        }
    }

    #[test]
    fn parallel_validation_covers_parent_groups_and_after_pr() {
        for body in [
            "parallel: {}",
            "parallel: { child: { command: 'true' } }\n    command: 'true'",
            "parallel: { child: { command: 'true' } }\n    workflow_call: child.yml",
            "parallel: { child: { command: 'true' } }\n    group: review",
            "parallel: { child: { command: 'true' } }\n    allow_commit: true",
            "parallel: { 'bad/name': { command: 'true' } }",
            "parallel: { ' ': { command: 'true' } }",
        ] {
            let config = WorkflowConfig::from_yaml(&format!("steps:\n  checks:\n    {body}\n"))
                .unwrap_or_else(|e| panic!("{e}"));
            assert!(validate_config(&config).is_err(), "accepted {body}");
        }
        for yaml in [
            "steps: {}\nafter-pr:\n  checks:\n    parallel: {}\n",
            "steps: {}\ngroups:\n  review:\n    steps:\n      checks:\n        parallel: {}\n",
        ] {
            let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e}"));
            assert!(validate_config(&config).is_err());
        }
    }

    #[test]
    fn parallel_schema_has_named_children() {
        let schema = load_schema();
        let parallel = &schema["$defs"]["StepConfig"]["properties"]["parallel"];
        assert_eq!(parallel["minProperties"], 1);
        assert_eq!(
            parallel["additionalProperties"]["$ref"],
            "#/$defs/ParallelChild"
        );
        assert_eq!(
            schema["$defs"]["ParallelChild"]["additionalProperties"],
            false
        );
    }

    #[test]
    fn test_schema_step_command_is_string_or_array() {
        let schema = load_schema();
        let step_props = def_properties(schema, "StepConfig");
        assert_oneof_types(&step_props["command"], &["string", "array"], "step command");
    }

    #[test]
    fn test_schema_workflow_models_accept_string_or_array_of_entries() {
        let schema = load_schema();
        for field in ["model", "plan_model"] {
            let property = &schema["properties"][field];
            assert_oneof_types(property, &["string", "array"], field);
            let array_variant = property["oneOf"]
                .as_array()
                .and_then(|variants| variants.iter().find(|variant| variant["type"] == "array"))
                .unwrap_or_else(|| panic!("{field} must have an array variant"));
            assert_eq!(
                array_variant["items"]["$ref"].as_str(),
                Some("#/$defs/ModelEntry"),
                "{field} array items must share the mixed-entry definition"
            );
            assert_oneof_types(&schema["$defs"]["ModelEntry"], &["string", "object"], field);
            let candidate = schema["$defs"]["ModelEntry"]["oneOf"]
                .as_array()
                .and_then(|variants| variants.iter().find(|variant| variant["type"] == "object"))
                .unwrap_or_else(|| panic!("candidate model object schema is missing"));
            assert_eq!(candidate["required"], serde_json::json!(["model"]));
            for key in ["sdk", "command", "disabled_during"] {
                assert!(
                    candidate["properties"].get(key).is_some(),
                    "{field} candidate schema is missing {key}"
                );
            }
        }
        assert_eq!(
            schema["properties"]["advisor_model"]["$ref"],
            "#/$defs/AdvisorModelSpec"
        );
    }
    #[test]
    fn test_schema_step_skip_is_boolean_or_string() {
        let schema = load_schema();
        let step_props = def_properties(schema, "StepConfig");
        assert_oneof_types(&step_props["skip"], &["boolean", "string"], "step skip");
    }

    #[test]
    fn test_schema_when_condition_has_expected_properties() {
        let schema = load_schema();
        let when_props = def_properties(schema, "WhenCondition");
        assert_has_fields(when_props, &["exists"], "WhenCondition");
    }

    #[test]
    fn test_schema_if_condition_has_expected_properties() {
        let schema = load_schema();
        let if_props = def_properties(schema, "IfCondition");
        assert_has_fields(
            if_props,
            &["file-changed", "head-changed", "no-file-changes", "fail"],
            "IfCondition",
        );
    }

    #[test]
    fn test_schema_option_item_has_expected_properties() {
        let schema = load_schema();
        let option_item_props = def_properties(schema, "OptionItem");
        assert_has_fields(
            option_item_props,
            &["selector", "text-input", "next", "return"],
            "OptionItem",
        );
    }

    #[test]
    fn test_schema_group_config_has_expected_properties() {
        let schema = load_schema();
        let group_props = def_properties(schema, "GroupConfig");
        assert_has_fields(group_props, &["if", "max_retries", "steps"], "GroupConfig");
    }

    #[test]
    fn test_schema_after_pr_is_object_with_step_config() {
        let schema = load_schema();
        assert_object_map_property(schema, "after-pr");
    }

    // -- LlmApiConfigYaml ----------------------------------------------------

    // ---- description field ----

    #[test]
    fn test_description_omitted_parses_as_none() {
        // Given: a YAML without description
        let yaml = r"
command: [claude, -p]
steps:
  s1:
    command: echo hi
";
        // When: parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: description is None
        assert_eq!(config.description, None);
    }

    #[test]
    fn test_description_field_parses() {
        // Given: a YAML with a description
        let yaml = r"
command: [claude, -p]
description: 'team-shared: parallel implement + auto-PR'
steps:
  s1:
    command: echo hi
";
        // When: parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: description is Some with the given value
        assert_eq!(
            config.description,
            Some("team-shared: parallel implement + auto-PR".to_string())
        );
    }

    #[test]
    fn test_when_exists_parses() {
        // Given: a step with when.exists
        let yaml = r#"
command: [claude, -p]
steps:
  format-rust:
    command: cargo fmt
    when:
      exists: "**/*.rs"
"#;
        // When: parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: when.exists is Some with the correct pattern
        let step = config
            .steps
            .get("format-rust")
            .unwrap_or_else(|| panic!("step not found"));
        let when = step.when.as_ref().unwrap_or_else(|| panic!("when is None"));
        assert_eq!(when.exists, Some("**/*.rs".to_string()));
    }

    #[test]
    fn test_when_exists_defaults_none() {
        // Given: a step without a when field
        let yaml = r"
command: [claude, -p]
steps:
  build:
    command: cargo build
";
        // When: parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: when is None
        let step = config
            .steps
            .get("build")
            .unwrap_or_else(|| panic!("step not found"));
        assert!(step.when.is_none(), "when should default to None");
    }

    #[test]
    fn test_validate_when_empty_glob_rejects() {
        let yaml = r#"
command: [claude, -p]
steps:
  build:
    command: cargo build
    when:
      exists: ""
"#;
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_when(&config);
        assert!(result.is_err(), "empty when.exists glob should be rejected");
    }

    #[test]
    fn test_validate_when_valid_glob_ok() {
        let yaml = r#"
command: [claude, -p]
steps:
  build:
    command: cargo build
    when:
      exists: "**/*.rs"
"#;
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_when(&config);
        assert!(result.is_ok(), "valid when.exists glob should be accepted");
    }

    #[test]
    fn test_validate_when_invalid_glob_syntax_rejects() {
        let yaml = r#"
command: [claude, -p]
steps:
  build:
    command: cargo build
    when:
      exists: "[invalid"
"#;
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_when(&config);
        assert!(result.is_err(), "invalid glob syntax should be rejected");
    }

    #[test]
    fn test_validate_when_glob_with_variable_skips_static_check() {
        let yaml = r#"
command: [claude, -p]
steps:
  build:
    command: cargo build
    when:
      exists: "{input}/**/*.rs"
"#;
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_when(&config);
        assert!(
            result.is_ok(),
            "glob with variable reference should skip static validation"
        );
    }

    // ---- sdk field ----

    #[test]
    fn test_sdk_field_parses_without_command() {
        // Given: a YAML with `sdk` and no `command`
        let yaml = r#"
sdk: jcode
steps:
  s1:
    prompt: "Do: {input}"
"#;
        // When: parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // Then: sdk is set and command defaults to empty
        assert_eq!(config.sdk.as_deref(), Some("jcode"));
        assert_eq!(
            config.command,
            [] as [String; 0],
            "command should default to empty"
        );
    }

    #[test]
    fn test_sdk_field_defaults_none() {
        let yaml = r"
command: [claude, -p]
steps:
  s1:
    command: echo hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(config.sdk.is_none(), "sdk should default to None");
    }

    #[test]
    fn test_validate_sdk_rejects_both_sdk_and_command() {
        // Given: both sdk and command set at the top level
        let yaml = r"
sdk: jcode
command: [claude, -p]
steps:
  s1:
    prompt: hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_sdk(&config);
        assert!(
            result.is_err(),
            "expected Err when both sdk and command set"
        );
        let msg = err_string(result);
        assert!(
            msg.contains("sdk") && msg.contains("command"),
            "error should mention both sdk and command, got: {msg}"
        );
    }

    #[test]
    fn test_validate_sdk_accepts_neither_as_the_default_backend() {
        // Given: neither sdk nor command (command defaults to empty)
        let yaml = r"
steps:
  s1:
    prompt: hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            validate_sdk(&config).is_ok(),
            "omitting both must fall back to the default backend"
        );
    }

    #[test]
    fn test_validate_sdk_ok_sdk_only() {
        let yaml = r"
sdk: jcode
steps:
  s1:
    prompt: hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(validate_sdk(&config).is_ok(), "sdk-only should be valid");
    }

    #[test]
    fn test_validate_sdk_ok_command_only() {
        let yaml = r"
command: [claude, -p]
steps:
  s1:
    command: echo hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            validate_sdk(&config).is_ok(),
            "command-only should be valid"
        );
    }

    #[test]
    fn test_validate_sdk_rejects_removed_values() {
        for removed in ["claude", "opencode"] {
            let yaml = format!("sdk: {removed}\nsteps:\n  s1:\n    prompt: hi\n");
            let config = WorkflowConfig::from_yaml(&yaml).unwrap_or_else(|error| panic!("{error}"));
            let message = err_string(validate_sdk(&config));
            assert!(
                message.contains(&format!("unsupported SDK \"{removed}\"")),
                "error must name the unsupported SDK, got: {message}"
            );
            assert!(
                message.contains("only \"jcode\" and \"devin\" are supported"),
                "error must give the supported SDK, got: {message}"
            );
        }
    }
    #[test]
    fn test_validate_sdk_ok_jcode() {
        let yaml = r"
sdk: jcode
steps:
  s1:
    prompt: hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(validate_sdk(&config).is_ok(), "sdk: jcode should be valid");
    }

    #[test]
    fn test_validate_sdk_rejects_unknown_value() {
        let yaml = r"
sdk: made-up-sdk
steps:
  s1:
    prompt: hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let result = validate_sdk(&config);
        assert!(result.is_err(), "unknown sdk value should be rejected");
        let msg = err_string(result);
        assert!(
            msg.contains("made-up-sdk"),
            "error should name the offending value, got: {msg}"
        );
    }

    #[test]
    fn test_validate_config_runs_sdk_check() {
        // validate_config should surface the sdk/command mutual-exclusion error.
        let yaml = r"
sdk: jcode
command: [claude, -p]
steps:
  s1:
    prompt: hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            validate_config(&config).is_err(),
            "validate_config should reject sdk+command"
        );
    }

    // --- apply_env_overrides tests ---

    const MINIMAL_YAML: &str = r"
command: [claude, -p]
steps:
  s1:
    command: echo hi
";

    fn clear_all_override_envs() -> Vec<EnvGuard> {
        let mut guards = crate::test_support::clear_config_override_envs();
        guards.extend([
            EnvGuard::remove("CRUISE_UI_LANGUAGE"),
            EnvGuard::remove("LC_ALL"),
            EnvGuard::remove("LC_MESSAGES"),
            EnvGuard::remove("LANG"),
            EnvGuard::remove("LANGUAGE"),
            EnvGuard::remove("CRUISE_CREATE_PR"),
        ]);
        guards
    }

    #[test]
    fn test_env_contract_model_overrides_filled_defaults() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let root = tempfile::tempdir().unwrap_or_else(|error| panic!("{error:?}"));
        let _home = EnvGuard::set(
            "HOME",
            root.path()
                .to_str()
                .unwrap_or_else(|| panic!("temporary path is not UTF-8")),
        );
        let _xdg = EnvGuard::set(
            "XDG_CONFIG_HOME",
            root.path()
                .to_str()
                .unwrap_or_else(|| panic!("temporary path is not UTF-8")),
        );
        let project = root.path().join("project");
        std::fs::create_dir_all(project.join(".cruise"))
            .unwrap_or_else(|error| panic!("{error:?}"));
        std::fs::write(project.join(".cruise/default.yaml"), "model: a\n")
            .unwrap_or_else(|error| panic!("{error:?}"));
        let defaults = crate::workflow_defaults::WorkflowDefaults::load(Some(&project))
            .unwrap_or_else(|error| panic!("{error:?}"));
        let mut resolution =
            crate::workflow_defaults::WorkflowConfigResolution::from_yaml(MINIMAL_YAML)
                .unwrap_or_else(|error| panic!("{error:?}"));
        defaults
            .apply_to(&mut resolution)
            .unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(resolution.config.model, Some(ModelSpec::Single("a".into())));

        let _model = EnvGuard::set("CRUISE_MODEL", "b");
        resolution
            .config
            .apply_env_overrides()
            .unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(resolution.config.model, Some(ModelSpec::Single("b".into())));
    }

    #[test]
    fn test_env_contract_new_scalar_and_json_overrides() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _envs: Vec<_> = [
            ("CRUISE_MAX_RETRIES", "7"),
            ("CRUISE_COMPUTER_USE", "true"),
            ("CRUISE_PERMISSION", "read-only"),
            ("CRUISE_DISALLOWED_TOOLS", "[]"),
        ]
        .into_iter()
        .map(|(k, v)| EnvGuard::set(k, v))
        .collect();
        let mut config = WorkflowConfig::from_yaml(
            "sdk: jcode\nmax_retries: 5\ndisallowed_tools: [web]\nsteps:\n  s1:\n    prompt: hi\n",
        )
        .unwrap_or_else(|error| panic!("{error:?}"));
        config
            .apply_env_overrides()
            .unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(config.max_retries, Some(7));
        assert!(config.computer_use);
        assert_eq!(config.permission, PermissionMode::ReadOnly);
        assert_eq!(config.disallowed_tools.as_ref().map(Vec::len), Some(0));
    }

    #[test]
    fn test_env_contract_command_sdk_exclusivity() {
        let _lock = lock_process();
        for (command, sdk, expected_command, expected_sdk, is_error) in [
            ("[\"x\"]", None, vec!["x"], None, false),
            ("[]", None, vec![], Some("jcode"), false),
            ("[\"x\"]", Some("claude"), vec![], None, true),
            ("[]", Some("claude"), vec![], None, true),
        ] {
            let _guards = clear_all_override_envs();
            let _command = EnvGuard::set("CRUISE_COMMAND", command);
            let _sdk = sdk.map(|value| EnvGuard::set("CRUISE_SDK", value));
            let mut config =
                WorkflowConfig::from_yaml("sdk: jcode\nsteps:\n  s1:\n    prompt: hi\n")
                    .unwrap_or_else(|error| panic!("{error:?}"));
            let result = config.apply_env_overrides();
            if is_error {
                assert!(err_string(result).contains("mutually exclusive"));
            } else {
                result.unwrap_or_else(|error| panic!("{error:?}"));
                assert_eq!(config.command, expected_command);
                assert_eq!(config.sdk.as_deref(), expected_sdk);
                if command == "[]" {
                    validate_config(&config).unwrap_or_else(|error| panic!("{error:?}"));
                }
            }
        }
    }

    #[test]
    fn test_env_contract_retry_child_creates_defaults_and_overrides_parent() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _base = EnvGuard::set("CRUISE_RETRY_BASE_DELAY_MS", "100");
        let mut config =
            WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|error| panic!("{error:?}"));
        config
            .apply_env_overrides()
            .unwrap_or_else(|error| panic!("{error:?}"));
        let retry = config
            .retry
            .unwrap_or_else(|| panic!("retry configuration missing"));
        assert_eq!(retry.base_delay_ms, 100);
        assert_eq!(retry.max_delay_ms, default_max_delay_ms());
        assert!(retry.model_fallback);
        assert!(retry.fallback_chains.is_empty());
    }

    #[test]
    fn test_env_contract_retry_null_and_parent_child_precedence() {
        let _lock = lock_process();
        for child in [None, Some("900")] {
            let _guards = clear_all_override_envs();
            let _parent = EnvGuard::set("CRUISE_RETRY", "null");
            let _child = child.map(|v| EnvGuard::set("CRUISE_RETRY_MAX_DELAY_MS", v));
            let mut config = WorkflowConfig::from_yaml("command: [claude, -p]\nretry: {model_fallback: false}\nsteps:\n  s1:\n    command: echo hi\n").unwrap_or_else(|error| panic!("{error:?}"));
            config
                .apply_env_overrides()
                .unwrap_or_else(|error| panic!("{error:?}"));
            if child.is_some() {
                assert_eq!(
                    config
                        .retry
                        .unwrap_or_else(|| panic!("retry configuration missing"))
                        .max_delay_ms,
                    900
                );
            } else {
                assert!(config.retry.is_none());
            }
        }
    }

    #[test]
    fn test_env_contract_retry_model_fallback_override() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _env = EnvGuard::set("CRUISE_RETRY_MODEL_FALLBACK", "true");
        let mut config = WorkflowConfig::from_yaml("command: [claude, -p]\nretry: {model_fallback: false}\nsteps:\n  s1:\n    command: echo hi\n").unwrap_or_else(|error| panic!("{error:?}"));
        config
            .apply_env_overrides()
            .unwrap_or_else(|error| panic!("{error:?}"));
        assert!(
            config
                .retry
                .unwrap_or_else(|| panic!("retry configuration missing"))
                .model_fallback
        );
    }

    #[test]
    fn test_env_contract_model_array_enables_fallback() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _env = EnvGuard::set("CRUISE_MODEL", "[\"a\",\"b\"]");
        let mut config =
            WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|error| panic!("{error:?}"));
        config
            .apply_env_overrides()
            .unwrap_or_else(|error| panic!("{error:?}"));
        assert!(matches!(config.model, Some(ModelSpec::Multiple(ref values)) if values.len() == 2));
        assert!(
            config
                .retry
                .unwrap_or_else(|| panic!("retry configuration missing"))
                .model_fallback
        );
    }

    #[test]
    fn test_env_contract_array_respects_explicit_retry_fallback() {
        let _lock = lock_process();
        for model_key in ["CRUISE_MODEL", "CRUISE_PLAN_MODEL"] {
            for (parent, child, expected) in [
                (None, None, true),
                (Some("{\"model_fallback\":false}"), None, false),
                (None, Some("false"), false),
                (Some("{\"model_fallback\":true}"), Some("false"), false),
                (Some("{\"model_fallback\":false}"), Some("true"), true),
            ] {
                let _guards = clear_all_override_envs();
                let _model = EnvGuard::set(model_key, "[\"a\",\"b\"]");
                let _parent = parent.map(|v| EnvGuard::set("CRUISE_RETRY", v));
                let _child = child.map(|v| EnvGuard::set("CRUISE_RETRY_MODEL_FALLBACK", v));
                let mut config = WorkflowConfig::from_yaml(MINIMAL_YAML)
                    .unwrap_or_else(|error| panic!("{error:?}"));
                config
                    .apply_env_overrides()
                    .unwrap_or_else(|error| panic!("{error:?}"));
                assert_eq!(
                    config
                        .retry
                        .unwrap_or_else(|| panic!("retry configuration missing"))
                        .model_fallback,
                    expected
                );
            }
        }
    }

    #[test]
    fn test_env_contract_languages_parent_then_child_and_blank() {
        let _lock = lock_process();
        for (child, expected) in [("Japanese", "Japanese"), ("  ", "French")] {
            let _guards = clear_all_override_envs();
            let _parent = EnvGuard::set(
                "CRUISE_LANGUAGES",
                "{\"pr\":\"French\",\"plan\":\"German\"}",
            );
            let _child = EnvGuard::set("CRUISE_LANGUAGE_PR", child);
            let mut config =
                WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|error| panic!("{error:?}"));
            config
                .apply_env_overrides()
                .unwrap_or_else(|error| panic!("{error:?}"));
            assert_eq!(config.effective_pr_language(), expected);
            assert_eq!(config.effective_plan_language(), "German");
        }
    }

    #[test]
    fn test_env_contract_excluded_create_pr_and_atomic_error() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _excluded = EnvGuard::set("CRUISE_CREATE_PR", "false");
        let mut config =
            WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|error| panic!("{error:?}"));
        let original_create_pr = config.create_pr;
        config
            .apply_env_overrides()
            .unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(config.create_pr, original_create_pr);

        let _valid = EnvGuard::set("CRUISE_MAX_RETRIES", "3");
        let _invalid = EnvGuard::set("CRUISE_PERMISSION", "bogus");
        let before = serde_json::to_value(&config).unwrap_or_else(|error| panic!("{error:?}"));
        let error = err_string(config.apply_env_overrides());
        assert!(error.contains("CRUISE_PERMISSION"));
        assert_eq!(
            serde_json::to_value(&config).unwrap_or_else(|error| panic!("{error:?}")),
            before
        );
    }

    #[test]
    fn test_apply_env_overrides_sets_model() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _model = EnvGuard::set("CRUISE_MODEL", "opus");

        // Given: config has no model set
        let mut config =
            WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(config.model, None);

        // When: env overrides are applied
        config
            .apply_env_overrides()
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: model is overridden to the env var value
        assert_eq!(config.model, Some(ModelSpec::Single("opus".to_string())));
    }

    #[test]
    fn test_apply_env_overrides_empty_value_is_ignored() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _model = EnvGuard::set("CRUISE_MODEL", "");

        // Given: config has model=sonnet and CRUISE_MODEL is set to empty string
        let yaml = r"
command: [claude, -p]
model: sonnet
steps:
  s1:
    command: echo hi
";
        let mut config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(config.model, Some(ModelSpec::Single("sonnet".to_string())));

        // When: env overrides are applied
        config
            .apply_env_overrides()
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: model is unchanged (empty env var is treated as unset)
        assert_eq!(config.model, Some(ModelSpec::Single("sonnet".to_string())));
    }

    #[test]
    fn test_apply_env_overrides_language_pr_writes_to_languages_struct() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _lang_pr = EnvGuard::set("CRUISE_LANGUAGE_PR", "Japanese");

        // Given: config has old-style pr_language=English in YAML
        let yaml = r"
command: [claude, -p]
pr_language: English
steps:
  s1:
    command: echo hi
";
        let mut config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(config.effective_pr_language(), "English");

        // When: CRUISE_LANGUAGE_PR env override is applied
        config
            .apply_env_overrides()
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: effective_pr_language returns env var value (new-style languages.pr beats old pr_language)
        assert_eq!(config.effective_pr_language(), "Japanese");
        assert_eq!(
            config.languages.as_ref().and_then(|l| l.pr.as_deref()),
            Some("Japanese")
        );
    }

    #[test]
    fn test_apply_env_overrides_infers_locale_language() {
        let _lock = lock_process();
        for (variables, expected) in [
            (vec![("LANG", "ja_JP.UTF-8")], "Japanese"),
            (
                vec![
                    ("LC_ALL", "de_DE.UTF-8"),
                    ("LC_MESSAGES", "fr_FR.UTF-8"),
                    ("LANG", "ja_JP.UTF-8"),
                    ("LANGUAGE", "ko:en"),
                ],
                "German",
            ),
            (
                vec![("LC_MESSAGES", "fr_FR.UTF-8"), ("LANG", "ja_JP.UTF-8")],
                "French",
            ),
            (
                vec![("LC_ALL", "   "), ("LC_MESSAGES", "de_DE.UTF-8")],
                "German",
            ),
            (vec![("LANGUAGE", "ko:en")], "Korean"),
            (
                vec![("LC_ALL", "C.UTF-8"), ("LANG", "ja_JP.UTF-8")],
                DEFAULT_PLAN_LANGUAGE,
            ),
            (vec![("LANG", "C.UTF-8")], DEFAULT_PLAN_LANGUAGE),
            (vec![("LANG", "POSIX")], DEFAULT_PLAN_LANGUAGE),
            (vec![("LANG", "xx_YY")], DEFAULT_PLAN_LANGUAGE),
        ] {
            let _guards = clear_all_override_envs();
            let _envs: Vec<_> = variables
                .into_iter()
                .map(|(name, value)| EnvGuard::set(name, value))
                .collect();
            let mut config =
                WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|e| panic!("{e:?}"));
            config
                .apply_env_overrides()
                .unwrap_or_else(|e| panic!("{e:?}"));
            assert_eq!(config.effective_plan_language(), expected);
            assert_eq!(config.effective_pr_language(), expected);
        }
    }

    #[test]
    fn test_apply_env_overrides_preserves_explicit_plan_language() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _lang = EnvGuard::set("LANG", "ja_JP.UTF-8");

        for field in ["languages:\n  plan: English", "plan_language: English"] {
            let yaml =
                format!("command: [claude, -p]\n{field}\nsteps:\n  s1:\n    command: echo hi\n");
            let mut config = WorkflowConfig::from_yaml(&yaml).unwrap_or_else(|e| panic!("{e:?}"));
            config
                .apply_env_overrides()
                .unwrap_or_else(|e| panic!("{e:?}"));
            assert_eq!(config.effective_plan_language(), "English");
        }
    }

    #[test]
    fn test_apply_env_overrides_explicit_pr_language_prevents_pr_inference() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _lang = EnvGuard::set("LANG", "ja_JP.UTF-8");

        // Given: the PR language is explicitly configured while plan language is not
        let mut config = WorkflowConfig::from_yaml(
            "command: [claude, -p]\nlanguages:\n  pr: English\nsteps:\n  s1:\n    command: echo hi\n",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));

        // When: environment overrides are applied
        config
            .apply_env_overrides()
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the explicit PR language wins and planning still follows the locale
        assert_eq!(config.effective_pr_language(), "English");
        assert_eq!(config.effective_plan_language(), "Japanese");
    }

    #[test]
    fn test_apply_env_overrides_keeps_inferred_languages_out_of_deprecated_fields() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _lang = EnvGuard::set("LANG", "ja_JP.UTF-8");

        // Given: a workflow with no new or deprecated language fields
        let mut config =
            WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|e| panic!("{e:?}"));

        // When: locale inference is applied
        config
            .apply_env_overrides()
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: inferred values are stored only in the new language settings
        assert_eq!(config.pr_language, None);
        assert_eq!(config.plan_language, None);
        assert_eq!(config.effective_pr_language(), "Japanese");
        assert_eq!(config.effective_plan_language(), "Japanese");
    }

    #[test]
    fn test_apply_env_overrides_explicit_pr_env_wins_over_locale() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _lang = EnvGuard::set("LANG", "ja_JP.UTF-8");
        let _pr_language = EnvGuard::set("CRUISE_LANGUAGE_PR", "French");

        // Given: locale inference suggests Japanese and the explicit PR env selects French
        let mut config =
            WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|e| panic!("{e:?}"));

        // When: environment overrides are applied
        config
            .apply_env_overrides()
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: only the PR language is overridden explicitly
        assert_eq!(config.effective_pr_language(), "French");
        assert_eq!(config.effective_plan_language(), "Japanese");
    }

    #[test]
    fn test_apply_env_overrides_explicit_plan_env_wins_over_locale() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _lang = EnvGuard::set("LANG", "ja_JP.UTF-8");
        let _plan_language = EnvGuard::set("CRUISE_LANGUAGE_PLAN", "French");

        // Given: locale inference suggests Japanese and the explicit plan env selects French
        let mut config =
            WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|e| panic!("{e:?}"));

        // When: environment overrides are applied
        config
            .apply_env_overrides()
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the explicit plan environment override wins
        assert_eq!(config.effective_plan_language(), "French");
    }

    #[test]
    fn test_builtin_config_infers_plan_and_pr_language_from_locale() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _lang = EnvGuard::set("LANG", "ja_JP.UTF-8");

        // Given: the built-in config leaves both languages unspecified
        let mut config = WorkflowConfig::from_yaml(BUILTIN_CONFIG_YAML)
            .unwrap_or_else(|e| panic!("built-in config YAML must parse: {e}"));

        // When: environment overrides are applied
        config
            .apply_env_overrides()
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: both planning and PR generation follow the locale
        assert_eq!(config.effective_plan_language(), "Japanese");
        assert_eq!(config.effective_pr_language(), "Japanese");
    }

    #[test]
    fn test_locale_to_language_name_parses_supported_locale_forms() {
        for (locale, expected) in [
            ("en-US", Some("English")),
            ("zh_CN.UTF-8", Some("Chinese")),
            ("pt_BR@latin", Some("Portuguese")),
            ("", None),
        ] {
            assert_eq!(
                locale_to_language_name(locale).as_deref(),
                expected,
                "locale: {locale}"
            );
        }
    }

    #[test]
    fn test_apply_env_overrides_bool_parses_true_false_1_0() {
        for (value, expected) in [("true", true), ("1", true), ("false", false), ("0", false)] {
            let _lock = lock_process();
            let _guards = clear_all_override_envs();
            let _cleanup = EnvGuard::set("CRUISE_CLEANUP_AFTER_PR", value);

            // Given: config with default cleanup_after_pr=false
            let mut config =
                WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|e| panic!("{e:?}"));

            // When: bool env override is applied
            config
                .apply_env_overrides()
                .unwrap_or_else(|e| panic!("{e:?}"));

            // Then: cleanup_after_pr reflects the parsed bool value
            assert_eq!(
                config.cleanup_after_pr(),
                expected,
                "CRUISE_CLEANUP_AFTER_PR={value:?} should parse to {expected}"
            );
        }
    }

    #[test]
    fn test_apply_env_overrides_force_exec_parses_true_false_1_0() {
        for (value, expected) in [("true", true), ("1", true), ("false", false), ("0", false)] {
            let _lock = lock_process();
            let _guards = clear_all_override_envs();
            let _force_exec = EnvGuard::set("CRUISE_FORCE_EXEC", value);

            // Given: config with default force_exec=false
            let mut config =
                WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|e| panic!("{e:?}"));

            // When: bool env override is applied
            config
                .apply_env_overrides()
                .unwrap_or_else(|e| panic!("{e:?}"));

            // Then: force_exec reflects the parsed bool value
            assert_eq!(
                config.force_exec(),
                expected,
                "CRUISE_FORCE_EXEC={value:?} should parse to {expected}"
            );
        }
    }

    #[test]
    fn test_apply_env_overrides_invalid_bool_returns_error() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _cleanup = EnvGuard::set("CRUISE_CLEANUP_AFTER_PR", "yes");

        // Given: CRUISE_CLEANUP_AFTER_PR is set to an invalid value
        let mut config =
            WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|e| panic!("{e:?}"));

        // When: env overrides are applied
        let result = config.apply_env_overrides();

        // Then: an error is returned naming the variable and the invalid value
        assert!(result.is_err(), "invalid bool should return an error");
        let msg = err_string(result);
        assert!(
            msg.contains("CRUISE_CLEANUP_AFTER_PR"),
            "error should name the env var, got: {msg}"
        );
        assert!(
            msg.contains("yes"),
            "error should include the invalid value, got: {msg}"
        );
    }

    #[test]
    fn test_apply_env_overrides_force_exec_invalid_bool_returns_error() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _force_exec = EnvGuard::set("CRUISE_FORCE_EXEC", "yes");

        // Given: CRUISE_FORCE_EXEC is set to an invalid value
        let mut config =
            WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|e| panic!("{e:?}"));

        // When: env overrides are applied
        let result = config.apply_env_overrides();

        // Then: an error is returned naming the env var and invalid value
        assert!(result.is_err(), "invalid bool should return an error");
        let msg = err_string(result);
        assert!(
            msg.contains("CRUISE_FORCE_EXEC"),
            "error should name the env var, got: {msg}"
        );
        assert!(
            msg.contains("yes"),
            "error should include the invalid value, got: {msg}"
        );
    }

    #[test]
    fn test_apply_env_overrides_no_env_vars_is_noop() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();

        // Given: a fully configured workflow and no env overrides set
        let yaml = r"
command: [claude, -p]
model: sonnet
plan_model: opus
cleanup_after_pr: true
pr_language: Japanese
steps:
  s1:
    command: echo hi
";
        let mut config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let original = config.clone();

        // When: env overrides are applied with no env vars set
        config
            .apply_env_overrides()
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: all fields remain unchanged
        assert_eq!(config.model, original.model);
        assert_eq!(config.plan_model, original.plan_model);
        assert_eq!(config.sdk, original.sdk);
        assert_eq!(config.cleanup_after_pr, original.cleanup_after_pr);
        assert_eq!(config.interactive_planning, original.interactive_planning);
        assert_eq!(
            config.effective_pr_language(),
            original.effective_pr_language()
        );
        assert_eq!(
            config.effective_plan_language(),
            original.effective_plan_language()
        );
    }

    #[test]
    fn test_apply_env_overrides_cruise_sdk_clears_command() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _sdk = EnvGuard::set("CRUISE_SDK", "jcode");

        // Given: config has command set (the default case when loaded from YAML)
        let mut config =
            WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|e| panic!("{e:?}"));
        assert_ne!(
            config.command,
            [] as [String; 0],
            "precondition: command is set"
        );

        // When: CRUISE_SDK env var is applied
        config
            .apply_env_overrides()
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: sdk is set and command is cleared so validate_sdk passes
        assert_eq!(config.sdk, Some("jcode".to_string()));
        assert_eq!(
            config.command,
            [] as [String; 0],
            "command must be cleared when sdk is set via env"
        );
        assert!(
            validate_sdk(&config).is_ok(),
            "validate_sdk must pass after env override"
        );
    }

    #[test]
    fn test_apply_env_overrides_rejects_removed_sdk() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _sdk = EnvGuard::set("CRUISE_SDK", "claude");
        let mut config =
            WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|error| panic!("{error:?}"));
        config
            .apply_env_overrides()
            .unwrap_or_else(|error| panic!("{error:?}"));
        let message = err_string(validate_sdk(&config));
        assert!(message.contains("unsupported SDK \"claude\""), "{message}");
        assert!(
            message.contains("only \"jcode\" and \"devin\" are supported"),
            "{message}"
        );
    }

    // --- top-level `max_retries` field ---

    #[test]
    fn test_max_retries_field_parses_when_present() {
        // Given: workflow YAML sets a top-level max_retries ceiling
        let yaml = r"
command: [claude, -p]
max_retries: 5
steps:
  s1:
    command: echo hi
";
        // When: parsed
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // Then: the field is Some(5)
        assert_eq!(config.max_retries, Some(5));
    }

    #[test]
    fn test_max_retries_field_defaults_to_none_when_omitted() {
        // Given: workflow YAML omits max_retries
        let config = WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|e| panic!("{e:?}"));
        // When/Then: the field defaults to None
        assert_eq!(config.max_retries, None);
    }

    #[test]
    fn test_max_retries_field_round_trips_through_serialize() {
        // Given: a parsed config with max_retries set
        let yaml = r"
command: [claude, -p]
max_retries: 7
steps:
  s1:
    command: echo hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // When: serialized back to YAML and re-parsed (mirrors session config.yaml snapshots)
        let serialized = serde_yaml::to_string(&config).unwrap_or_else(|e| panic!("{e:?}"));
        let reparsed = WorkflowConfig::from_yaml(&serialized).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the value survives the round trip
        assert_eq!(reparsed.max_retries, Some(7));
    }

    // --- top-level `retry` block ---

    const RETRY_YAML: &str = r#"
sdk: jcode
retry:
  base_delay_ms: 250
  max_delay_ms: 60000
  model_fallback: true
  fallback_chains:
    default:
      - openai/gpt-5.5
    "anthropic/*":
      - openrouter/*
steps:
  s1:
    prompt: hi
"#;

    #[test]
    fn test_retry_block_parses_and_validates() {
        let config = WorkflowConfig::from_yaml(RETRY_YAML).unwrap_or_else(|e| panic!("{e:?}"));
        let retry = config
            .retry
            .clone()
            .unwrap_or_else(|| panic!("retry block missing"));
        assert_eq!(retry.base_delay_ms, 250);
        assert_eq!(retry.max_delay_ms, 60_000);
        assert!(retry.model_fallback);
        assert_eq!(
            retry.fallback_chains.get("anthropic/*").map(Vec::as_slice),
            Some(["openrouter/*".to_string()].as_slice())
        );
        validate_config(&config).unwrap_or_else(|e| panic!("{e:?}"));
    }

    #[test]
    fn test_retry_block_defaults_apply_to_omitted_keys() {
        let yaml = "sdk: jcode\nretry: {}\nsteps:\n  s1:\n    prompt: hi\n";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        let retry = config
            .retry
            .unwrap_or_else(|| panic!("retry block missing"));
        assert_eq!(retry.base_delay_ms, 500);
        assert_eq!(retry.max_delay_ms, 300_000);
        assert!(retry.model_fallback);
        assert_eq!(retry.fallback_chains, HashMap::new());
    }

    #[test]
    fn test_retry_omitted_stays_none_and_is_not_serialized() {
        let config = WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(config.retry, None);
        let serialized = serde_yaml::to_string(&config).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(!serialized.contains("retry"), "{serialized}");
    }

    #[test]
    fn test_retry_block_round_trips_through_serialize() {
        let config = WorkflowConfig::from_yaml(RETRY_YAML).unwrap_or_else(|e| panic!("{e:?}"));
        let serialized = serde_yaml::to_string(&config).unwrap_or_else(|e| panic!("{e:?}"));
        let reparsed = WorkflowConfig::from_yaml(&serialized).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(reparsed.retry, config.retry);
    }

    #[test]
    fn test_retry_validation_rejects_unusable_delays_and_chains() {
        for (yaml, expected) in [
            (
                "sdk: jcode\nretry:\n  base_delay_ms: 0\nsteps:\n  s1:\n    prompt: hi\n",
                "`retry.base_delay_ms` must be at least 1",
            ),
            (
                "sdk: jcode\nretry:\n  base_delay_ms: 5000\n  max_delay_ms: 100\nsteps:\n  s1:\n    prompt: hi\n",
                "`retry.max_delay_ms` (100) must be at least `retry.base_delay_ms` (5000)",
            ),
            (
                "sdk: jcode\nretry:\n  fallback_chains:\n    \"*\":\n      - openai/gpt-5.5\nsteps:\n  s1:\n    prompt: hi\n",
                "invalid `retry.fallback_chains` key '*'",
            ),
            (
                "sdk: jcode\nretry:\n  fallback_chains:\n    default: []\nsteps:\n  s1:\n    prompt: hi\n",
                "`retry.fallback_chains` entry 'default' lists no fallback models",
            ),
            (
                "sdk: jcode\nretry:\n  fallback_chains:\n    default:\n      - \"openai/\"\nsteps:\n  s1:\n    prompt: hi\n",
                "invalid `retry.fallback_chains` model 'openai/' under 'default'",
            ),
        ] {
            let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
            let message = err_string(validate_config(&config));
            assert!(message.contains(expected), "got: {message}");
        }
    }

    #[test]
    fn test_retry_block_rejects_unknown_keys() {
        let yaml = "sdk: jcode\nretry:\n  max_attempts: 5\nsteps:\n  s1:\n    prompt: hi\n";
        assert!(
            WorkflowConfig::from_yaml(yaml).is_err(),
            "unknown retry keys must not be silently ignored"
        );
    }

    fn assert_mcp_validation_error(yaml: &str, expected_fragment: &str) {
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|error| panic!("{error:?}"));
        let Err(error) = validate_config(&config) else {
            panic!("expected MCP validation error containing {expected_fragment:?}");
        };
        assert!(
            matches!(&error, crate::error::CruiseError::InvalidStepConfig(_)),
            "MCP validation must report InvalidStepConfig, got: {error}"
        );
        let message = error.to_string();
        assert!(
            message.contains(expected_fragment),
            "expected {expected_fragment:?} in validation error: {message}"
        );
    }

    fn assert_workflow_has_mcp_servers(config: &WorkflowConfig) {
        let serialized = serde_yaml::to_value(config).unwrap_or_else(|error| panic!("{error:?}"));
        assert!(
            serialized["mcp_servers"].is_mapping(),
            "serialized workflow must retain its mcp_servers map: {serialized:?}"
        );
    }

    #[test]
    fn test_mcp_stdio_entries_parse_without_rewriting_values() {
        let yaml = r#"
sdk: jcode
mcp_servers:
  local_tool:
    command: node
    args: ["server.js", "{input}"]
    env:
      TOKEN: "${TOKEN:-literal}"
steps:
  s1:
    prompt: hi
"#;
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|error| panic!("{error:?}"));
        let serialized = serde_yaml::to_value(&config).unwrap_or_else(|error| panic!("{error:?}"));
        let input: serde_yaml::Value =
            serde_yaml::from_str(yaml).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(serialized["mcp_servers"], input["mcp_servers"]);
    }

    #[test]
    fn test_mcp_backend_json_defaults_type_and_omits_empty_collections() {
        let stdio = McpServerConfig {
            command: Some("node".to_string()),
            ..Default::default()
        }
        .to_backend_json();
        assert_eq!(stdio["type"].as_str(), Some("stdio"));
        assert_eq!(stdio["command"].as_str(), Some("node"));
        assert!(stdio.get("args").is_none());
        assert!(stdio.get("env").is_none());
        assert!(stdio.get("headers").is_none());

        let stdio_with_env = McpServerConfig {
            command: Some("node".to_string()),
            env: IndexMap::from([("SEARCH_ROOT".to_string(), "./docs".to_string())]),
            ..Default::default()
        }
        .to_backend_json();
        assert_eq!(
            stdio_with_env["env"]["SEARCH_ROOT"].as_str(),
            Some("./docs")
        );
    }

    #[test]
    fn test_mcp_servers_omitted_by_default_and_not_serialized() {
        let config =
            WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|error| panic!("{error:?}"));
        let serialized = serde_yaml::to_value(&config).unwrap_or_else(|error| panic!("{error:?}"));
        assert!(
            serialized.get("mcp_servers").is_none(),
            "an omitted MCP map must remain omitted: {serialized:?}"
        );
    }

    #[test]
    fn test_mcp_servers_round_trip_through_yaml() {
        let yaml = r"
sdk: jcode
mcp_servers:
  local_tool:
    type: stdio
    command: node
    args: [server.js]
steps:
  s1:
    prompt: hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|error| panic!("{error:?}"));
        let serialized = serde_yaml::to_string(&config).unwrap_or_else(|error| panic!("{error:?}"));
        let reparsed =
            WorkflowConfig::from_yaml(&serialized).unwrap_or_else(|error| panic!("{error:?}"));
        let first = serde_yaml::to_value(config).unwrap_or_else(|error| panic!("{error:?}"));
        let second = serde_yaml::to_value(reparsed).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(first["mcp_servers"], second["mcp_servers"]);
    }

    #[test]
    fn test_mcp_server_entry_rejects_unknown_keys() {
        let yaml = r"
sdk: jcode
mcp_servers:
  local_tool:
    command: node
    arg: [server.js]
steps:
  s1:
    prompt: hi
";
        assert!(
            WorkflowConfig::from_yaml(yaml).is_err(),
            "unknown MCP entry fields must not be silently ignored"
        );
    }

    #[test]
    fn test_mcp_servers_reject_command_backend() {
        assert_mcp_validation_error(
            r"
command: [echo]
mcp_servers:
  local_tool:
    command: node
steps:
  s1:
    prompt: hi
",
            "command backend cannot receive MCP servers",
        );
    }

    #[test]
    fn test_mcp_servers_reject_reserved_cruise_name() {
        assert_mcp_validation_error(
            r"
sdk: jcode
mcp_servers:
  cruise:
    command: node
steps:
  s1:
    prompt: hi
",
            "cruise",
        );
    }

    #[test]
    fn test_mcp_servers_reject_empty_name() {
        assert_mcp_validation_error(
            r#"
sdk: jcode
mcp_servers:
  "":
    command: node
steps:
  s1:
    prompt: hi
"#,
            "name",
        );
    }

    #[test]
    fn test_mcp_servers_reject_names_outside_allowed_characters() {
        assert_mcp_validation_error(
            r"
sdk: jcode
mcp_servers:
  bad.name:
    command: node
steps:
  s1:
    prompt: hi
",
            "bad.name",
        );
    }

    #[test]
    fn test_mcp_stdio_rejects_missing_command() {
        assert_mcp_validation_error(
            r"
sdk: jcode
mcp_servers:
  local_tool: {}
steps:
  s1:
    prompt: hi
",
            "command",
        );
    }

    #[test]
    fn test_mcp_stdio_requires_nonblank_command() {
        assert_mcp_validation_error(
            r#"
sdk: jcode
mcp_servers:
  local_tool:
    command: "  "
steps:
  s1:
    prompt: hi
"#,
            "command",
        );
    }

    #[test]
    fn test_mcp_stdio_rejects_url_and_hints_transport_type() {
        assert_mcp_validation_error(
            r"
sdk: jcode
mcp_servers:
  local_tool:
    command: node
    url: https://example.test/mcp
steps:
  s1:
    prompt: hi
",
            "url",
        );
    }

    #[test]
    fn test_mcp_stdio_rejects_headers() {
        assert_mcp_validation_error(
            r"
sdk: jcode
mcp_servers:
  local_tool:
    command: node
    headers:
      Authorization: token
steps:
  s1:
    prompt: hi
",
            "headers",
        );
    }

    #[test]
    fn test_mcp_empty_optional_stdio_collections_are_accepted() {
        let yaml = r"
sdk: jcode
mcp_servers:
  implicit_stdio:
    command: node
    args: []
    env: {}
    headers: {}
  explicit_stdio:
    type: stdio
    command: node
    args: []
    env: {}
    headers: {}
steps:
  s1:
    prompt: hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|error| panic!("{error:?}"));
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn test_explicit_mcp_stdio_rejects_url_and_nonempty_headers() {
        assert_mcp_validation_error(
            r"
sdk: jcode
mcp_servers:
  local_tool:
    type: stdio
    command: node
    url: https://example.test/mcp
steps:
  s1:
    prompt: hi
",
            "url",
        );
        assert_mcp_validation_error(
            r"
sdk: jcode
mcp_servers:
  local_tool:
    type: stdio
    command: node
    headers:
      Authorization: token
steps:
  s1:
    prompt: hi
",
            "headers",
        );
    }

    fn assert_candidate_values(
        candidates: crate::model_selection::ModelCandidates,
        expected: &[(crate::model_selection::Sdk, Option<&str>)],
    ) {
        let actual: std::collections::HashSet<_> = candidates
            .into_iter()
            .map(|candidate| (candidate.backend, candidate.model))
            .collect();
        let expected: std::collections::HashSet<_> = expected
            .iter()
            .map(|(sdk, model)| ((*sdk).into(), model.map(str::to_owned)))
            .collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn planning_model_candidates_inherit_global_when_plan_model_is_absent_or_empty() {
        use crate::model_selection::Sdk;
        for planning in ["", "plan_model: []\n"] {
            let config = WorkflowConfig::from_yaml(&format!(
                "model: [claude/main, claude/sonnet]\n{planning}steps:\n  run:\n    prompt: hi\n    model: execution-only\n",
            )).unwrap_or_else(|error| panic!("{error:?}"));
            assert_candidate_values(
                planning_model_candidates(&config),
                &[
                    (Sdk::Jcode, Some("claude/main")),
                    (Sdk::Jcode, Some("claude/sonnet")),
                ],
            );
        }
    }

    #[test]
    fn execution_model_candidates_include_step_overrides_in_every_container() {
        use crate::model_selection::Sdk;
        let config = WorkflowConfig::from_yaml(
            r"
sdk: jcode
model: openai/base
plan_model: planning-only
steps:
  direct:
    prompt: hi
    model: openai/direct
  concurrent:
    parallel:
      child:
        prompt: hi
        model: openai/parallel
after-pr:
  post:
    prompt: hi
    model: openai/after
  concurrent:
    parallel:
      child:
        prompt: hi
        model: openai/after-parallel
groups:
  review:
    steps:
      nested:
        prompt: hi
        model: openai/group
      concurrent:
        parallel:
          child:
            prompt: hi
            model: openai/group-parallel
",
        )
        .unwrap_or_else(|error| panic!("{error:?}"));
        assert_candidate_values(
            execution_model_candidates(&config, &crate::flags::NO_FLAGS, &[]),
            &[
                (Sdk::Jcode, Some("openai/base")),
                (Sdk::Jcode, Some("openai/direct")),
                (Sdk::Jcode, Some("openai/parallel")),
                (Sdk::Jcode, Some("openai/after")),
                (Sdk::Jcode, Some("openai/after-parallel")),
                (Sdk::Jcode, Some("openai/group")),
                (Sdk::Jcode, Some("openai/group-parallel")),
            ],
        );
        assert_candidate_values(
            planning_model_candidates(&config),
            &[(Sdk::Jcode, Some("planning-only"))],
        );
    }

    #[test]
    fn execution_model_candidates_respect_disabled_fallback_for_step_overrides() {
        use crate::model_selection::Sdk;
        let config = WorkflowConfig::from_yaml(
            "sdk: jcode\nmodel: [openai/main, claude/sonnet]\nretry:\n  model_fallback: false\nsteps:\n  run:\n    prompt: hi\n    model: openai/main:high\n",
        ).unwrap_or_else(|error| panic!("{error:?}"));
        assert_candidate_values(
            execution_model_candidates(&config, &crate::flags::NO_FLAGS, &[]),
            &[
                (Sdk::Jcode, Some("openai/main")),
                (Sdk::Jcode, Some("openai/main:high")),
            ],
        );
    }

    #[test]
    fn model_candidate_scopes_replace_implicit_retry_tails() {
        use crate::model_selection::Sdk;
        let config = WorkflowConfig::from_yaml(
            r"
sdk: jcode
model: [openai/run, claude/unreachable-run]
plan_model: [openai/plan, claude/unreachable-plan]
retry:
  fallback_chains:
    openai/run: [claude/run-fallback]
    openai/plan: [claude/plan-fallback]
    openai/override: [claude/override-fallback]
steps:
  run:
    prompt: hi
    model: openai/override
",
        )
        .unwrap_or_else(|error| panic!("{error:?}"));
        assert_candidate_values(
            planning_model_candidates(&config),
            &[
                (Sdk::Jcode, Some("openai/plan")),
                (Sdk::Jcode, Some("claude/plan-fallback")),
            ],
        );
        assert_candidate_values(
            execution_model_candidates(&config, &crate::flags::NO_FLAGS, &[]),
            &[
                (Sdk::Jcode, Some("openai/run")),
                (Sdk::Jcode, Some("claude/run-fallback")),
                (Sdk::Jcode, Some("openai/override")),
                (Sdk::Jcode, Some("claude/override-fallback")),
            ],
        );
    }

    #[test]
    fn test_mcp_remote_transports_are_rejected_by_jcode() {
        for transport in ["http", "sse"] {
            let yaml = format!(
                "sdk: jcode\nmcp_servers:\n  remote_tool:\n    type: {transport}\n    url: https://example.test/mcp\nsteps:\n  s1:\n    prompt: hi\n"
            );
            assert_mcp_validation_error(&yaml, "only stdio is supported");
        }
    }

    #[test]
    fn test_mcp_remote_transports_are_rejected_by_default_backend() {
        assert_mcp_validation_error(
            r"
mcp_servers:
  remote_tool:
    type: http
    url: https://example.test/mcp
steps:
  s1:
    prompt: hi
",
            "only stdio is supported",
        );
    }

    #[test]
    fn test_mcp_stdio_is_accepted_by_default_backend() {
        let config = WorkflowConfig::from_yaml(
            "mcp_servers:\n  local_tool:\n    command: node\nsteps:\n  s1:\n    prompt: hi\n",
        )
        .unwrap_or_else(|error| panic!("{error:?}"));
        assert_workflow_has_mcp_servers(&config);
        assert!(validate_config(&config).is_ok());
    }

    #[test]
    fn test_mcp_servers_survive_sdk_environment_override() {
        let _lock = lock_process();
        let _guards = clear_all_override_envs();
        let _sdk = EnvGuard::set("CRUISE_SDK", "jcode");
        let mut config = WorkflowConfig::from_yaml(
            "command: [echo]\nmcp_servers:\n  local_tool:\n    command: node\nsteps:\n  s1:\n    prompt: hi\n",
        )
        .unwrap_or_else(|error| panic!("{error:?}"));
        config
            .apply_env_overrides()
            .unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(config.sdk.as_deref(), Some("jcode"));
        assert_eq!(config.command, Vec::<String>::new());
        assert_workflow_has_mcp_servers(&config);
        assert!(validate_config(&config).is_ok());
    }

    // --- resolve_effective_max_retries ---

    #[test]
    fn test_resolve_effective_max_retries_cli_flag_wins_over_config() {
        // Given: config sets max_retries: 5, and the CLI flag is explicitly 7
        let yaml = r"
command: [claude, -p]
max_retries: 5
steps:
  s1:
    command: echo hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // When/Then: the explicit CLI value takes precedence
        assert_eq!(resolve_effective_max_retries(Some(7), &config), 7);
    }

    #[test]
    fn test_resolve_effective_max_retries_uses_config_value_when_cli_omitted() {
        // Given: config sets max_retries: 5, and no CLI flag was passed
        let yaml = r"
command: [claude, -p]
max_retries: 5
steps:
  s1:
    command: echo hi
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // When/Then: the config value is used
        assert_eq!(resolve_effective_max_retries(None, &config), 5);
    }

    #[test]
    fn test_resolve_effective_max_retries_falls_back_to_default_when_neither_set() {
        // Given: config has no max_retries, and no CLI flag was passed
        let config = WorkflowConfig::from_yaml(MINIMAL_YAML).unwrap_or_else(|e| panic!("{e:?}"));
        // When/Then: DEFAULT_MAX_RETRIES governs
        assert_eq!(
            resolve_effective_max_retries(None, &config),
            DEFAULT_MAX_RETRIES
        );
    }

    // --- validate_group_retry_budget ---

    fn group_config_with_max_retries(max_retries: usize) -> String {
        format!(
            r"
command: [claude, -p]
groups:
  review:
    max_retries: {max_retries}
    steps:
      simplify:
        prompt: /simplify
steps:
  build:
    command: cargo build
  review-pass:
    group: review
"
        )
    }

    #[test]
    fn test_validate_group_retry_budget_rejects_unreachable_group() {
        // Given: group 'review' has max_retries: 4, effective ceiling is 3 (R > G)
        let config = WorkflowConfig::from_yaml(&group_config_with_max_retries(4))
            .unwrap_or_else(|e| panic!("{e:?}"));
        // When
        let result = validate_group_retry_budget(&config, 3);
        // Then: rejected, naming the group and both values
        assert!(result.is_err());
        let msg = err_string(result);
        assert!(msg.contains("review"), "expected group name in: {msg}");
        assert!(
            msg.contains('4'),
            "expected configured max_retries in: {msg}"
        );
        assert!(msg.contains('3'), "expected effective ceiling in: {msg}");
    }

    #[test]
    fn test_validate_group_retry_budget_boundary_equal_is_accepted() {
        // Given: group max_retries exactly equals the effective ceiling (R == G)
        let config = WorkflowConfig::from_yaml(&group_config_with_max_retries(3))
            .unwrap_or_else(|e| panic!("{e:?}"));
        // When/Then: the graceful skip at R fires exactly when the edge count reaches R,
        // which is still <= G, so the hard LoopProtection failure never triggers.
        assert!(
            validate_group_retry_budget(&config, 3).is_ok(),
            "R == G should be accepted: the graceful skip at R fires before the hard failure at G+1"
        );
    }

    #[test]
    fn test_validate_group_retry_budget_accepts_value_below_ceiling() {
        // Given: group max_retries is strictly below the effective ceiling (R < G)
        let config = WorkflowConfig::from_yaml(&group_config_with_max_retries(2))
            .unwrap_or_else(|e| panic!("{e:?}"));
        // When/Then: reachable, so validation passes
        assert!(validate_group_retry_budget(&config, 3).is_ok());
    }

    #[test]
    fn test_validate_group_retry_budget_ok_when_group_has_no_max_retries() {
        // Given: group 'review' is referenced by a step but sets no max_retries of its own
        let yaml = r"
command: [claude, -p]
groups:
  review:
    steps:
      simplify:
        prompt: /simplify
steps:
  build:
    command: cargo build
  review-pass:
    group: review
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // When/Then: the global ceiling governs; nothing to validate for this group
        assert!(validate_group_retry_budget(&config, 3).is_ok());
    }

    #[test]
    fn test_validate_group_retry_budget_ignores_unreferenced_group() {
        // Given: group 'review' has an unreachable max_retries but no step references it
        let yaml = r"
command: [claude, -p]
groups:
  review:
    max_retries: 99
    steps:
      simplify:
        prompt: /simplify
steps:
  build:
    command: cargo build
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // When/Then: unused group definitions are harmless
        assert!(validate_group_retry_budget(&config, 3).is_ok());
    }

    #[test]
    fn test_validate_group_retry_budget_checks_after_pr_referenced_group() {
        // Given: group 'review' is referenced only from an after-pr step
        let yaml = r"
command: [claude, -p]
groups:
  review:
    max_retries: 4
    steps:
      simplify:
        prompt: /simplify
steps:
  build:
    command: cargo build
after-pr:
  review-pass:
    group: review
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // When/Then: after-pr references are validated the same way as regular steps
        assert!(validate_group_retry_budget(&config, 3).is_err());
    }

    // --- validate_group_retry_budget: case 1 vs case 2 (retry-target location) ---

    /// Case 1, target == the call-site step name itself (`review-pass`).
    fn group_config_case1_call_site_target(max_retries: usize) -> String {
        format!(
            r"
command: [claude, -p]
groups:
  review:
    if:
      file-changed: review-pass
    max_retries: {max_retries}
    steps:
      simplify:
        prompt: /simplify
steps:
  review-pass:
    group: review
"
        )
    }

    #[test]
    fn test_validate_group_retry_budget_case1_boundary_r_equals_g_is_accepted() {
        // Given: case 1 (retry target is the call site itself), R == G.
        // Regression guard: this exact boundary was the site of a past off-by-one bug.
        let config = WorkflowConfig::from_yaml(&group_config_case1_call_site_target(3))
            .unwrap_or_else(|e| panic!("{e:?}"));
        // When/Then: lock-step holds for case 1, so R == G is safe.
        assert!(
            validate_group_retry_budget(&config, 3).is_ok(),
            "case 1 with R == G must be accepted (lock-step boundary regression check)"
        );
    }

    #[test]
    fn test_validate_group_retry_budget_case1_r_greater_than_g_is_rejected() {
        // Given: case 1 (retry target is the call site itself), R > G.
        let config = WorkflowConfig::from_yaml(&group_config_case1_call_site_target(4))
            .unwrap_or_else(|e| panic!("{e:?}"));
        // When
        let result = validate_group_retry_budget(&config, 3);
        // Then: rejected, naming the group and both values
        assert!(result.is_err());
        let msg = err_string(result);
        assert!(msg.contains("review"), "expected group name in: {msg}");
        assert!(
            msg.contains('4'),
            "expected configured max_retries in: {msg}"
        );
        assert!(msg.contains('3'), "expected effective ceiling in: {msg}");
    }

    #[test]
    fn test_validate_group_retry_budget_case1_first_substep_target_form_is_accepted() {
        // Given: case 1's other shape -- target is "<call-site>/<first-sub-step>"
        // instead of the bare call-site name -- with R == G.
        let yaml = r"
command: [claude, -p]
groups:
  review:
    if:
      file-changed: review-pass/simplify
    max_retries: 3
    steps:
      simplify:
        prompt: /simplify
      ai-antipattern:
        prompt: /ai-antipattern
steps:
  review-pass:
    group: review
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // When/Then: still case 1 (re-enters the group's own first step), R == G is safe.
        assert!(validate_group_retry_budget(&config, 3).is_ok());
    }

    #[test]
    fn test_validate_group_retry_budget_rejects_external_target_overflow() {
        // Given: the largest representable retry budget with an external target.
        let max = usize::MAX;
        let yaml = format!(
            "command: [claude, -p]\ngroups:\n  review:\n    if:\n      file-changed: build\n    max_retries: {max}\n    steps:\n      simplify:\n        prompt: /simplify\nsteps:\n  build:\n    command: echo build\n  review-pass:\n    group: review\n"
        );
        let config = WorkflowConfig::from_yaml(&yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // When/Then: validation reports the impossible extra edge instead of overflowing.
        let result = validate_group_retry_budget(&config, max);
        assert!(
            result.is_err(),
            "max retry budget with an external target must be rejected"
        );
        assert!(err_string(result).contains("external retry target"));
    }

    #[test]
    fn test_validate_group_retry_budget_case2_r_plus_1_equals_g_is_accepted() {
        // Given: case 2 (retry target is an external step 'build'), R + 1 == G.
        let yaml = r"
command: [claude, -p]
groups:
  review:
    if:
      file-changed: build
    max_retries: 2
    steps:
      simplify:
        prompt: /simplify
steps:
  build:
    command: cargo build
  review-pass:
    group: review
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // When/Then: the extra sequential edge back into the group costs one unit of
        // budget, so R + 1 <= G (2 + 1 == 3) is the safe boundary for case 2.
        assert!(
            validate_group_retry_budget(&config, 3).is_ok(),
            "case 2 with R + 1 == G must be accepted"
        );
    }

    #[test]
    fn test_validate_group_retry_budget_case2_r_equals_g_is_rejected() {
        // Given: the real-world failure this function was hardened for --
        // groups.review has max_retries: 3, retry target 'test' is outside the
        // group, and the effective ceiling is 3 (R == G, R + 1 > G).
        let yaml = r"
command: [claude, -p]
groups:
  review:
    if:
      file-changed: test
    max_retries: 3
    steps:
      simplify:
        prompt: /simplify
steps:
  test:
    command: cargo test
  review-pass:
    group: review
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // When
        let result = validate_group_retry_budget(&config, 3);
        // Then: rejected -- R == G is not enough budget once the extra external
        // edge is accounted for -- and the message names both the group and the
        // external retry target so the user knows exactly which edge is at fault.
        assert!(result.is_err());
        let msg = err_string(result);
        assert!(msg.contains("review"), "expected group name in: {msg}");
        assert!(msg.contains("test"), "expected retry target in: {msg}");
    }

    #[test]
    fn test_validate_group_retry_budget_no_file_changed_keeps_old_rule() {
        // Given: the group has an `if:` block, but it does not set `file-changed`
        // (so no retry can structurally ever happen). R > G would be rejected
        // under the original rule regardless of what the group's steps look like.
        let yaml = r"
command: [claude, -p]
groups:
  review:
    if: {}
    max_retries: 4
    steps:
      simplify:
        prompt: /simplify
steps:
  build:
    command: cargo build
  review-pass:
    group: review
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // When/Then: falls back to the original `R > G` guard (no case-2 penalty
        // applies since there is no retry target to jump to at all).
        assert!(validate_group_retry_budget(&config, 3).is_err());
        assert!(validate_group_retry_budget(&config, 4).is_ok());
    }

    #[test]
    fn test_validate_group_retry_budget_ignores_unreferenced_group_with_external_target() {
        // Given: an unreferenced group definition that would fail case 2 if it were
        // ever wired up (R == G with an external-looking retry target).
        let yaml = r"
command: [claude, -p]
groups:
  review:
    if:
      file-changed: nonexistent-external-step
    max_retries: 3
    steps:
      simplify:
        prompt: /simplify
steps:
  build:
    command: cargo build
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // When/Then: unused group definitions are harmless regardless of shape
        assert!(validate_group_retry_budget(&config, 3).is_ok());
    }

    #[test]
    fn test_validate_group_retry_budget_multiple_call_sites_requires_all_to_reenter() {
        // Given: group 'review' is invoked from two call sites, but its single
        // shared if.file-changed target can only match one of their names
        // ('review-after-lib'). From 'review-after-doc's perspective the retry
        // target is an unrelated external step, so the group as a whole must be
        // held to case 2's stricter bound (safe side). R == G should therefore
        // be rejected even though it would pass under case 1.
        let yaml = r"
command: [claude, -p]
groups:
  review:
    if:
      file-changed: review-after-lib
    max_retries: 3
    steps:
      simplify:
        prompt: /simplify
steps:
  test1:
    command: cargo test --lib
  review-after-lib:
    group: review
  test2:
    command: cargo test --doc
  review-after-doc:
    group: review
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));
        // When/Then: rejected under case 2's R + 1 <= G bound, not accepted under case 1
        assert!(
            validate_group_retry_budget(&config, 3).is_err(),
            "a shared target matching only one of several call sites must not get case 1's looser bound"
        );
    }

    // -----------------------------------------------------------------------
    // validate_mixed_conditional_cycles
    // -----------------------------------------------------------------------

    #[test]
    fn test_validate_config_allows_mixed_cycle_for_execution_time_analysis() {
        // Given: a cycle a -> b -> c ->(if.file-changed) a mixing one
        // conditional back-edge with unconditional sequential edges (the
        // shared fixture reproduces the failed session's flat step cycle).
        // Whether the graph has a normal exit is decided after the actual
        // execution entry point and skipped-step set are known.
        let config = WorkflowConfig::from_yaml(&mixed_conditional_cycle_config())
            .unwrap_or_else(|e| panic!("{e:?}"));

        // When/Then: static config validation accepts the shape. Execution-time
        // graph validation is responsible for rejecting only cycles that have
        // no proven normal exit.
        assert!(
            validate_config(&config).is_ok(),
            "mixed conditional cycles must be deferred to execution-time graph validation"
        );
    }

    #[test]
    fn test_validate_mixed_conditional_cycles_builtin_config_ok() {
        // Given: the built-in default workflow (its review loop is safely
        // confined inside groups.verify-review with max_retries)
        let yaml = crate::workflow_call::materialize_embedded_workflow("tdd.yaml")
            .unwrap_or_else(|e| panic!("{e:?}"));
        let config = WorkflowConfig::from_yaml(&yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // When/Then: the mixed-cycle validator accepts it
        assert!(
            validate_config(&config).is_ok(),
            "the built-in config must not be rejected as a mixed cycle"
        );
    }

    #[test]
    fn test_validate_mixed_conditional_cycles_allows_pure_unconditional_cycle() {
        // Given: a cycle made of unconditional `next` edges only (runtime loop
        // protection is the designed safety net for this shape)
        let yaml = r"
command: [claude, -p]
steps:
  a:
    prompt: a
    next: b
  b:
    prompt: b
    next: a
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // When/Then: the mixed-cycle validator accepts it
        assert!(
            validate_config(&config).is_ok(),
            "a purely unconditional cycle must not be rejected by the mixed-cycle check"
        );
    }

    #[test]
    fn test_validate_mixed_conditional_cycles_allows_group_backedge_cycle() {
        // Given: a group whose if.file-changed retry target is outside the
        // group (x -> group call -> back to x on file-changed), with a
        // max_retries that satisfies validate_group_retry_budget under the
        // default ceiling of 3 (R + 1 <= G)
        let yaml = r"
command: [claude, -p]
groups:
  review:
    if:
      file-changed: x
    max_retries: 2
    steps:
      review-it:
        prompt: review
steps:
  x:
    command: cargo test
  do-review:
    group: review
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // When/Then: the grouped back-edge is treated as safe (already guarded
        // by validate_group_retry_budget) and the cycle is accepted
        assert!(
            validate_config(&config).is_ok(),
            "a group-confined retry cycle must not be rejected as a mixed cycle"
        );
    }

    #[test]
    fn test_validate_mixed_conditional_cycles_ignores_self_retry() {
        // Given: a single step whose only conditional edge is a self-retry
        let yaml = r"
command: [claude, -p]
steps:
  implement:
    prompt: implement
    if:
      no-file-changes: retry
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // When/Then: self-retries fall through sequentially when the condition
        // stops firing, so they are not part of any cycle
        assert!(
            validate_config(&config).is_ok(),
            "an if.no-file-changes.retry self-edge must be ignored"
        );
    }

    #[test]
    fn test_validate_mixed_conditional_cycles_allows_forward_file_changed_jump() {
        // Given: an if.file-changed jump that does not close a cycle (forward
        // edge only, no way back)
        let yaml = r"
command: [claude, -p]
steps:
  a:
    prompt: a
    if:
      file-changed: b
  b:
    prompt: b
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // When/Then: no SCC contains both kinds of edges, so it is accepted
        assert!(
            validate_config(&config).is_ok(),
            "a forward if.file-changed jump without a return edge must be accepted"
        );
    }

    #[test]
    fn test_validate_mixed_conditional_cycles_allows_if_fail_goto_cycle() {
        // Given: a cycle whose back-edge is an if.fail goto target
        let yaml = r"
command: [claude, -p]
steps:
  build:
    prompt: build
  test:
    command: exit 1
    if:
      fail: build
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // Plan 5.3: parsing preserves references but does not reject mixed cycles.
        assert!(validate_config(&config).is_ok());
        let compiled = crate::workflow::compile(config).unwrap_or_else(|e| panic!("{e:?}"));
        let graph = crate::graph::build_graph(&compiled, 3).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            crate::graph::validation::validate_workflow(&compiled, &graph, &graph.start, &[])
                .is_ok()
        );
    }

    #[test]
    fn test_validate_mixed_conditional_cycles_ignores_option_step_next_edges() {
        // Given: an option step whose interactive choice loops back to an
        // earlier step (`next` on option items)
        let yaml = r"
command: [claude, -p]
steps:
  start:
    prompt: start
  choose:
    plan: '{{plan}}'
    option:
      - selector: redo
        next: start
      - selector: continue
        next: finish
  finish:
    prompt: finish
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // When/Then: option-step next edges are user-driven choices, out of
        // scope for this check, so the graph is accepted
        assert!(
            validate_config(&config).is_ok(),
            "option-step next edges must be excluded from cycle detection"
        );
    }

    #[test]
    fn test_validate_mixed_conditional_cycles_allows_group_without_max_retries() {
        // Given: a group whose if.file-changed retry target closes a top-level
        // cycle, but which sets no max_retries -- at runtime the jump fires
        // unboundedly and never degrades into a graceful skip (see
        // check_group_retry_skip), so this is exactly the deadlocking shape
        let yaml = r"
command: [claude, -p]
groups:
  g:
    if:
      file-changed: build
    steps:
      inner:
        prompt: r
steps:
  build:
    prompt: b
  review:
    group: g
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // Plan 5.3: parsing preserves references but does not reject mixed cycles.
        assert!(validate_config(&config).is_ok());
        let compiled = crate::workflow::compile(config).unwrap_or_else(|e| panic!("{e:?}"));
        let graph = crate::graph::build_graph(&compiled, 3).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            crate::graph::validation::validate_workflow(&compiled, &graph, &graph.start, &[])
                .is_ok()
        );
    }

    #[test]
    fn test_validate_mixed_conditional_cycles_ignores_unreachable_option_fallthrough() {
        // Given: an option step where every choice carries an explicit `next`,
        // so the runtime always follows the selected choice and the sequential
        // fall-through edge can never fire; the only cycle would go through it
        let yaml = r"
command: [claude, -p]
steps:
  start:
    prompt: start
  menu:
    prompt: choose
    option:
      - selector: restart
        next: start
  guard:
    prompt: guard
    if:
      fail:
        goto: start
";
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"));

        // When/Then: the unreachable fall-through edge must not create a
        // false-positive mixed cycle
        assert!(
            validate_config(&config).is_ok(),
            "an option step whose choices all set next has no reachable \
             fall-through edge"
        );
    }

    // -- subagent_model contract ---------------------------------------------

    fn assert_subagent_fixture_baseline(yaml: &str) {
        fn strip_subagent_model(value: &mut serde_yaml::Value) {
            match value {
                serde_yaml::Value::Mapping(mapping) => {
                    mapping.remove(serde_yaml::Value::String("subagent_model".into()));
                    for child in mapping.values_mut() {
                        strip_subagent_model(child);
                    }
                }
                serde_yaml::Value::Sequence(sequence) => {
                    for child in sequence {
                        strip_subagent_model(child);
                    }
                }
                _ => {}
            }
        }

        let mut baseline: serde_yaml::Value = serde_yaml::from_str(yaml)
            .unwrap_or_else(|error| panic!("invalid fixture YAML: {yaml}: {error}"));
        strip_subagent_model(&mut baseline);
        let config: WorkflowConfig = serde_yaml::from_value(baseline)
            .unwrap_or_else(|error| panic!("invalid fixture baseline: {yaml}: {error}"));
        validate_config(&config)
            .unwrap_or_else(|error| panic!("invalid fixture baseline: {yaml}: {error}"));
    }

    fn assert_subagent_invalid(yaml: &str, fragments: &[&str]) -> String {
        assert_subagent_fixture_baseline(yaml);
        let config: WorkflowConfig =
            serde_yaml::from_str(yaml).unwrap_or_else(|error| panic!("{yaml}: {error}"));
        let message = match validate_config(&config) {
            Err(error) => error.to_string(),
            Ok(()) => panic!("must reject subagent_model: {yaml}"),
        };
        assert!(message.contains("subagent_model"), "{yaml}: {message}");
        for fragment in fragments {
            assert!(
                message.contains(fragment),
                "expected {fragment:?}: {message}"
            );
        }
        message
    }

    fn assert_subagent_retained(yaml: &str, pointer: &str, expected: serde_json::Value) {
        assert_subagent_fixture_baseline(yaml);
        let config: WorkflowConfig =
            serde_yaml::from_str(yaml).unwrap_or_else(|error| panic!("{yaml}: {error}"));
        validate_config(&config).unwrap_or_else(|error| panic!("{yaml}: {error}"));
        let value = serde_json::to_value(&config).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(value.pointer(pointer), Some(&expected), "{yaml}");
        let serialized = serde_yaml::to_string(&config).unwrap_or_else(|error| panic!("{error}"));
        let round_trip: WorkflowConfig =
            serde_yaml::from_str(&serialized).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(
            serde_json::to_value(round_trip)
                .unwrap_or_else(|error| panic!("{error}"))
                .pointer(pointer)
                .cloned(),
            Some(expected)
        );
    }

    #[test]
    fn test_subagent_model_string_round_trip() {
        assert_subagent_retained(
            "sdk: jcode\nsubagent_model: openai/haiku\nsteps:\n  run:\n    prompt: hi\n",
            "/subagent_model",
            serde_json::json!("openai/haiku"),
        );
        assert_subagent_retained(
            "sdk: jcode\nsteps:\n  run:\n    prompt: hi\n    subagent_model: openai/haiku\n",
            "/steps/run/subagent_model",
            serde_json::json!("openai/haiku"),
        );
    }

    #[test]
    fn test_subagent_model_absent_is_omitted() {
        let config: WorkflowConfig = serde_yaml::from_str("steps:\n  run:\n    prompt: hi\n")
            .unwrap_or_else(|error| panic!("{error}"));
        let value = serde_json::to_value(config).unwrap_or_else(|error| panic!("{error}"));
        assert!(value.get("subagent_model").is_none());
        assert!(value["steps"]["run"].get("subagent_model").is_none());
    }

    #[test]
    fn test_subagent_model_arrays_and_fallback_objects_are_not_entries() {
        for entry in ["[haiku]", "[]", "{fallback: [haiku]}"] {
            for yaml in [
                format!("subagent_model: {entry}\nsteps: {{}}\n"),
                format!("steps:\n  run:\n    prompt: hi\n    subagent_model: {entry}\n"),
            ] {
                assert!(
                    serde_yaml::from_str::<WorkflowConfig>(&yaml).is_err(),
                    "accepted: {yaml}"
                );
            }
        }
    }

    #[test]
    fn test_subagent_model_step_still_rejects_unknown_fields() {
        assert!(serde_yaml::from_str::<WorkflowConfig>("steps:\n  run:\n    prompt: hi\n    subagent_model: haiku\n    subagent_modle: typo\n").is_err());
    }

    fn assert_subagent_invalid_in_workflow_and_step(
        sdk: &str,
        entry: &str,
        fragments: &[&str],
    ) -> [String; 2] {
        [
            assert_subagent_invalid(
                &format!("sdk: {sdk}\nsubagent_model: {entry}\nsteps:\n  run:\n    prompt: hi\n"),
                fragments,
            ),
            assert_subagent_invalid(
                &format!(
                    "sdk: {sdk}\nsteps:\n  run:\n    prompt: hi\n    subagent_model: {entry}\n"
                ),
                fragments,
            ),
        ]
    }

    #[test]
    fn test_subagent_model_rejects_sdk_qualified_objects() {
        for sdk in ["claude", "opencode", "jcode", "nonexistent"] {
            let entry = format!("{{sdk: {sdk}, model: openai/haiku}}");
            for message in assert_subagent_invalid_in_workflow_and_step(
                "jcode",
                &entry,
                &["SDK-qualified model objects are unsupported; use a plain model string"],
            ) {
                assert!(message.contains("subagent_model"), "{message}");
            }
        }
    }

    #[test]
    fn test_subagent_model_rejects_blank_models() {
        for entry in ["'   '", "''"] {
            assert_subagent_invalid_in_workflow_and_step("jcode", entry, &[]);
        }
    }

    #[test]
    fn test_subagent_model_rejects_recognized_effort_suffix() {
        assert_subagent_invalid_in_workflow_and_step("jcode", "openai/model:high", &[]);
    }

    #[test]
    fn test_subagent_model_rejects_malformed_jcode_refs() {
        for message in assert_subagent_invalid_in_workflow_and_step(
            "jcode",
            "'provider/'",
            &[
                "invalid model reference 'provider/'",
                "sdk: jcode",
                "expected 'provider/model' or 'model'",
                "effort suffixes are not supported",
            ],
        ) {
            assert!(!message.contains("[:effort]"), "{message}");
        }
        let message = crate::backend::jcode::parse_model_ref(Some("provider/"))
            .err()
            .unwrap_or_else(|| panic!("malformed main-model reference must fail"))
            .to_string();
        assert!(message.contains("provider/model[:effort]"), "{message}");
        assert!(message.contains("model[:effort]"), "{message}");
    }

    #[test]
    fn test_subagent_model_unknown_effort_suffix_is_model_id() {
        assert_subagent_retained(
            "sdk: jcode\nsubagent_model: openai/model:free\nsteps:\n  run:\n    prompt: hi\n",
            "/subagent_model",
            serde_json::json!("openai/model:free"),
        );
    }

    #[test]
    fn test_subagent_model_command_backend_rejected_at_all_depths() {
        for body in [
            "subagent_model: haiku\nsteps:\n  run:\n    prompt: hi\n",
            "steps:\n  run:\n    prompt: hi\n    subagent_model: haiku\n",
            "steps:\n  run:\n    prompt: hi\nafter-pr:\n  review:\n    prompt: hi\n    subagent_model: haiku\n",
            "groups:\n  checks:\n    steps:\n      inner:\n        prompt: hi\n        subagent_model: haiku\nsteps:\n  run:\n    group: checks\n",
            "steps:\n  checks:\n    parallel:\n      inner:\n        prompt: hi\n        subagent_model: haiku\n",
        ] {
            assert_subagent_invalid(&format!("command: [echo]\n{body}"), &["command"]);
        }
    }

    #[test]
    fn test_subagent_model_rejected_on_non_prompt_steps() {
        for body in [
            "command: echo",
            "option:\n      - label: finish\n        next: end",
            "parallel:\n      child:\n        prompt: hi",
            "group: checks",
            "workflow_call: ./callee.yaml",
        ] {
            assert_subagent_invalid(
                &format!(
                    "sdk: jcode\ngroups:\n  checks:\n    steps:\n      inner:\n        prompt: hi\nsteps:\n  run:\n    {body}\n    subagent_model: haiku\n"
                ),
                &[],
            );
        }
        assert_subagent_invalid(
            "sdk: jcode\nflags: {merge: {}}\nsteps:\n  run:\n    prompt: hi\nafter-pr:\n  merge:\n    squash-merge: true\n    flag: merge\n    subagent_model: haiku\n",
            &[],
        );
        assert_subagent_invalid(
            "sdk: jcode\nsteps:\n  checks:\n    parallel:\n      child:\n        command: echo\n        subagent_model: haiku\n",
            &[],
        );
    }

    #[test]
    fn test_subagent_model_nested_prompt_steps_retain_entries() {
        for (yaml, pointer) in [
            (
                "steps:\n  checks:\n    parallel:\n      child:\n        prompt: hi\n        subagent_model: haiku\n",
                "/steps/checks/parallel/child/subagent_model",
            ),
            (
                "groups:\n  checks:\n    steps:\n      inner:\n        prompt: hi\n        subagent_model: haiku\nsteps:\n  run:\n    group: checks\n",
                "/groups/checks/steps/inner/subagent_model",
            ),
            (
                "steps:\n  run:\n    prompt: hi\nafter-pr:\n  review:\n    prompt: hi\n    subagent_model: haiku\n",
                "/after-pr/review/subagent_model",
            ),
        ] {
            assert_subagent_retained(
                &format!("sdk: jcode\n{yaml}"),
                pointer,
                serde_json::json!("haiku"),
            );
        }
    }

    #[test]
    fn test_subagent_model_planning_only_candidate_accepts_workflow_entry() {
        assert_subagent_retained(
            "sdk: jcode\nplan_model: openai/sonnet\nsubagent_model: openai/haiku\nsteps:\n  run:\n    prompt: hi\n",
            "/subagent_model",
            serde_json::json!("openai/haiku"),
        );
    }
    #[test]
    fn test_subagent_model_step_override_with_planning_model() {
        assert_subagent_retained(
            "sdk: jcode\nplan_model: openai/sonnet\nsteps:\n  run:\n    prompt: hi\n    subagent_model: openai/haiku\n",
            "/steps/run/subagent_model",
            serde_json::json!("openai/haiku"),
        );
    }

    #[test]
    fn test_subagent_model_default_jcode_string_is_retained() {
        assert_subagent_retained(
            "subagent_model: openai/mini\nsteps:\n  run:\n    prompt: hi\n",
            "/subagent_model",
            serde_json::json!("openai/mini"),
        );
    }

    #[test]
    fn test_subagent_model_prompt_file_is_allowed() {
        assert_subagent_retained(
            "sdk: jcode\nsteps:\n  run:\n    prompt_file: prompt.md\n    subagent_model: haiku\n",
            "/steps/run/subagent_model",
            serde_json::json!("haiku"),
        );
    }

    #[test]
    fn test_subagent_model_github_review_is_allowed() {
        assert_subagent_retained(
            "sdk: jcode\nsteps:\n  run:\n    prompt: hi\nafter-pr:\n  review:\n    github-review:\n      bots: [reviewbot]\n    prompt: fix\n    timeout: 30m\n    subagent_model: haiku\n",
            "/after-pr/review/subagent_model",
            serde_json::json!("haiku"),
        );
    }

    #[test]
    fn test_subagent_model_nested_entries_are_validated() {
        for body in [
            "steps:\n  run:\n    prompt: hi\nafter-pr:\n  review:\n    prompt: hi\n    subagent_model: '   '\n",
            "groups:\n  checks:\n    steps:\n      inner:\n        prompt: hi\n        subagent_model: '   '\nsteps:\n  run:\n    group: checks\n",
            "steps:\n  checks:\n    parallel:\n      inner:\n        prompt: hi\n        subagent_model: '   '\n",
            "steps:\n  run:\n    prompt: hi\nafter-pr:\n  checks:\n    parallel:\n      inner:\n        prompt: hi\n        subagent_model: '   '\n",
        ] {
            assert_subagent_invalid(&format!("sdk: jcode\n{body}"), &[]);
        }
    }

    #[test]
    fn disallowed_tools_validate_locations_and_command_backend() {
        for yaml in [
            "steps:\n  a:\n    command: echo\n    disallowed_tools: [web]\n",
            "steps:\n  a:\n    option:\n      - label: x\n        next: end\n    disallowed_tools: [web]\n",
            "steps:\n  a:\n    disallowed_tools: [web]\n    parallel:\n      b:\n        prompt: hi\n",
            "steps:\n  a:\n    parallel:\n      b:\n        command: echo\n        disallowed_tools: [web]\n",
            "command: [echo]\ndisallowed_tools: [web]\nsteps:\n  a:\n    prompt: hi\n",
            "command: [echo]\nsteps:\n  a:\n    prompt: hi\nafter-pr:\n  b:\n    prompt: hi\n    disallowed_tools: [web]\n",
            "command: [echo]\ngroups:\n  g:\n    steps:\n      b:\n        prompt: hi\n        disallowed_tools: [web]\nsteps:\n  a:\n    group: g\n",
        ] {
            assert_permission_invalid(yaml, &["disallowed_tools"]);
        }
        assert_permission_valid("command: [echo]\nsteps:\n  a:\n    prompt: hi\n");
        assert_permission_valid(
            "disallowed_tools: [web]\nsteps:\n  a:\n    parallel:\n      b:\n        prompt: hi\n        disallowed_tools: [subagent]\n",
        );
    }

    #[test]
    fn disallowed_tools_validate_mcp_server_names() {
        for yaml in [
            "disallowed_tools: [mcp:missing]\nsteps:\n  a:\n    prompt: hi\n",
            "steps:\n  a:\n    prompt: hi\n    disallowed_tools: [mcp:missing]\n",
        ] {
            assert_permission_invalid(yaml, &["disallowed_tools", "missing", "mcp_servers"]);
        }
        assert_permission_valid(
            "mcp_servers:\n  github:\n    command: echo\ndisallowed_tools: [mcp:github]\nsteps:\n  a:\n    prompt: hi\n",
        );
    }

    // -- permission ----------------------------------------------------------

    fn assert_permission_invalid(yaml: &str, fragments: &[&str]) {
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|error| panic!("{error}"));
        match validate_config(&config) {
            Err(crate::error::CruiseError::InvalidStepConfig(message)) => {
                for fragment in fragments {
                    assert!(
                        message.contains(fragment),
                        "expected {fragment:?} in: {message}"
                    );
                }
            }
            other => panic!("expected InvalidStepConfig for {yaml}, got {other:?}"),
        }
    }

    fn assert_permission_valid(yaml: &str) {
        let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|error| panic!("{error}"));
        validate_config(&config).unwrap_or_else(|error| panic!("{yaml}: {error}"));
    }

    #[test]
    fn test_permission_defaults_to_full_and_step_override_round_trips() {
        let config = WorkflowConfig::from_yaml("steps:\n  a:\n    prompt: hi\n")
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(config.permission(), PermissionMode::Full);
        assert_eq!(config.steps["a"].permission, None);
        let serialized = serde_json::to_value(&config).unwrap_or_else(|error| panic!("{error}"));
        assert!(serialized["steps"]["a"].get("permission").is_none());

        let config = WorkflowConfig::from_yaml(
            "permission: edit\nsteps:\n  a:\n    prompt: hi\n    permission: read-only\n  b:\n    prompt: hi\n    permission: full\n",
        )
        .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(config.permission(), PermissionMode::Edit);
        assert_eq!(config.steps["a"].permission, Some(PermissionMode::ReadOnly));
        assert_eq!(config.steps["b"].permission, Some(PermissionMode::Full));
        let yaml = serde_yaml::to_string(&config).unwrap_or_else(|error| panic!("{error}"));
        let again = WorkflowConfig::from_yaml(&yaml).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(again.permission(), PermissionMode::Edit);
        assert_eq!(again.steps["a"].permission, Some(PermissionMode::ReadOnly));
        assert_eq!(again.steps["b"].permission, Some(PermissionMode::Full));
    }

    #[test]
    fn test_permission_rejects_unknown_value() {
        assert!(WorkflowConfig::from_yaml("permission: root\nsteps: {}\n").is_err());
        assert!(
            WorkflowConfig::from_yaml("steps:\n  a:\n    prompt: hi\n    permission: readonly\n")
                .is_err()
        );
    }

    #[test]
    fn test_permission_command_backend_rejects_restricted_workflow_default() {
        for mode in ["read-only", "edit"] {
            assert_permission_invalid(
                &format!("command: [echo]\npermission: {mode}\nsteps:\n  a:\n    prompt: hi\n"),
                &[],
            );
        }
    }

    #[test]
    fn test_permission_command_backend_rejects_restricted_step_override() {
        assert_permission_invalid(
            "command: [echo]\nsteps:\n  review:\n    prompt: hi\n    permission: read-only\n",
            &[],
        );
    }

    #[test]
    fn test_permission_command_backend_allows_full_and_command_steps_under_restricted_default() {
        assert_permission_valid(
            "command: [echo]\nsteps:\n  a:\n    prompt: hi\n    permission: full\n",
        );
        assert_permission_valid("command: [echo]\nsteps:\n  a:\n    prompt: hi\n");
        // A step-level `full` rescues a restricted workflow default.
        assert_permission_valid(
            "command: [echo]\npermission: read-only\nsteps:\n  a:\n    prompt: hi\n    permission: full\n",
        );
    }

    #[test]
    fn test_permission_command_backend_rejects_restricted_after_pr_prompt() {
        assert_permission_invalid(
            "command: [echo]\nsteps:\n  a:\n    prompt: hi\nafter-pr:\n  p:\n    prompt: hi\n    permission: edit\n",
            &[],
        );
    }

    #[test]
    fn test_permission_mixed_chain_needs_one_jcode_candidate() {
        let chain = |second: &str| {
            format!(
                "model:\n  - {{model: cli, command: [echo]}}\n  - {second}\nsteps:\n  review:\n    prompt: hi\n    permission: read-only\n"
            )
        };
        assert_permission_valid(&chain("{model: test/sdk, sdk: jcode}"));
        assert_permission_invalid(
            &chain("{model: cli-2, command: [echo]}"),
            &["step 'review'", "every model candidate"],
        );
    }

    #[test]
    fn test_permission_jcode_backend_accepts_restricted_modes() {
        assert_permission_valid(
            "sdk: jcode\npermission: read-only\nsteps:\n  a:\n    prompt: hi\n  b:\n    prompt: hi\n    permission: edit\n",
        );
    }

    #[test]
    fn test_permission_rejected_on_non_prompt_steps() {
        assert_permission_invalid(
            "sdk: jcode\nsteps:\n  c:\n    command: echo\n    permission: full\n",
            &["permission"],
        );
        assert_permission_invalid(
            "sdk: jcode\nsteps:\n  o:\n    option:\n      - label: x\n        next: end\n    permission: full\n",
            &["permission"],
        );
    }

    #[test]
    fn test_permission_rejected_on_group_call_and_workflow_call_sites() {
        assert_permission_invalid(
            "sdk: jcode\ngroups:\n  g:\n    steps:\n      i:\n        prompt: hi\nsteps:\n  run:\n    group: g\n    permission: read-only\n",
            &["run", "permission"],
        );
        assert_permission_invalid(
            "sdk: jcode\nsteps:\n  shared:\n    workflow_call: ./callee.yaml\n    permission: read-only\n",
            &["permission"],
        );
    }

    #[test]
    fn test_permission_rejected_on_parallel_wrapper_but_allowed_on_prompt_child() {
        assert_permission_invalid(
            "sdk: jcode\nsteps:\n  checks:\n    permission: read-only\n    parallel:\n      a:\n        prompt: hi\n",
            &["checks", "permission"],
        );
        assert_permission_valid(
            "sdk: jcode\nsteps:\n  checks:\n    parallel:\n      a:\n        prompt: hi\n        permission: read-only\n",
        );
    }

    #[test]
    fn test_permission_parallel_all_read_only_prompt_children_is_valid() {
        assert_permission_valid(
            "sdk: jcode\npermission: read-only\nsteps:\n  checks:\n    parallel:\n      a:\n        prompt: one\n      b:\n        prompt: two\n",
        );
    }

    #[test]
    fn test_permission_parallel_rejects_read_only_mixed_with_writable_child() {
        assert_permission_invalid(
            "sdk: jcode\nsteps:\n  checks:\n    parallel:\n      reader:\n        prompt: one\n        permission: read-only\n      writer:\n        prompt: two\n        permission: edit\n",
            &["checks", "writer"],
        );
        // Workflow default full makes the unannotated sibling writable.
        assert_permission_invalid(
            "sdk: jcode\nsteps:\n  checks:\n    parallel:\n      reader:\n        prompt: one\n        permission: read-only\n      other:\n        prompt: two\n",
            &["checks", "other"],
        );
    }

    #[test]
    fn test_permission_parallel_rejects_read_only_mixed_with_command_child() {
        assert_permission_invalid(
            "sdk: jcode\nsteps:\n  checks:\n    parallel:\n      reader:\n        prompt: one\n        permission: read-only\n      cmd:\n        command: echo\n",
            &["checks", "cmd"],
        );
    }

    #[test]
    fn test_permission_parallel_rejects_read_only_mixed_with_skipped_writable_child() {
        assert_permission_invalid(
            "sdk: jcode\nsteps:\n  checks:\n    parallel:\n      reader:\n        prompt: one\n        permission: read-only\n      writer:\n        prompt: two\n        skip: true\n",
            &["checks", "writer"],
        );
    }

    #[test]
    fn test_permission_parallel_without_read_only_child_keeps_existing_rules() {
        assert_permission_valid(
            "sdk: jcode\nsteps:\n  checks:\n    parallel:\n      a:\n        prompt: one\n        permission: edit\n      b:\n        prompt: two\n      c:\n        command: echo\n",
        );
    }

    #[test]
    fn test_permission_read_only_with_allow_commit_is_invalid_for_step_and_default() {
        assert_permission_invalid(
            "sdk: jcode\nsteps:\n  a:\n    prompt: hi\n    permission: read-only\n    allow_commit: true\n",
            &["allow_commit"],
        );
        assert_permission_invalid(
            "sdk: jcode\npermission: read-only\nsteps:\n  a:\n    prompt: hi\n    allow_commit: true\n",
            &["allow_commit"],
        );
    }

    #[test]
    fn test_permission_allow_commit_is_valid_with_edit_and_full() {
        assert_permission_valid(
            "sdk: jcode\nsteps:\n  a:\n    prompt: hi\n    permission: edit\n    allow_commit: true\n  b:\n    prompt: hi\n    allow_commit: true\n",
        );
        // A step-level override rescues a read-only workflow default.
        assert_permission_valid(
            "sdk: jcode\npermission: read-only\nsteps:\n  a:\n    prompt: hi\n    permission: edit\n    allow_commit: true\n",
        );
    }

    #[test]
    fn test_permission_applies_to_group_inner_steps_and_after_pr() {
        assert_permission_invalid(
            "command: [echo]\npermission: read-only\ngroups:\n  g:\n    steps:\n      i:\n        prompt: hi\nsteps:\n  run:\n    group: g\n",
            &[],
        );
        assert_permission_invalid(
            "sdk: jcode\npermission: read-only\ngroups:\n  g:\n    steps:\n      i:\n        prompt: hi\n        allow_commit: true\nsteps:\n  run:\n    group: g\n",
            &["allow_commit"],
        );
        assert_permission_invalid(
            "sdk: jcode\npermission: read-only\nsteps:\n  m:\n    prompt: hi\nafter-pr:\n  p:\n    prompt: hi\n    allow_commit: true\n",
            &["allow_commit"],
        );
    }
}
