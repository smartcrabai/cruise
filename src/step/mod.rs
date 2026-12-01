use crate::config::{OptionItem, StepConfig, StringOrVec};
use crate::error::{CruiseError, Result};

pub mod command;
pub mod option;
pub mod prompt;

/// Discriminated union of all step kinds.
#[derive(Debug, Clone)]
pub enum StepKind {
    /// Calls an LLM via the configured command.
    Prompt(PromptStep),
    /// Runs one or more shell commands.
    Command(CommandStep),
    /// Presents an interactive selection menu.
    Option(OptionStep),
    /// Executes named children concurrently and waits for every child.
    Parallel(indexmap::IndexMap<String, StepConfig>),
    /// Opt-in GitHub review bot loop (after-pr only).
    GitHubReview(GitHubReviewStep),
    /// Workflow-owned squash merge action (after-pr only).
    SquashMerge,
}

/// Parameters for a `github-review` step.
#[derive(Debug, Clone)]
pub struct GitHubReviewStep {
    pub review: crate::config::GitHubReviewConfig,
    /// Prompt run once per iteration; its `output_file` is always `None`.
    pub prompt: PromptStep,
    /// Session artifact receiving the iteration report.
    pub report_file: Option<String>,
}

/// Parameters for a prompt step.
#[derive(Debug, Clone)]
pub struct PromptStep {
    pub model: Option<String>,
    pub subagent_model: Option<crate::config::ModelEntry>,
    pub prompt: String,
    pub quality_gates: Vec<crate::config::QualityGateConfig>,
    pub instruction: Option<String>,
    pub output_file: Option<String>,
    pub computer_use: Option<bool>,
    pub permission: Option<crate::config::PermissionMode>,
    pub disallowed_tools: Vec<crate::tool_policy::ToolRestriction>,
}

/// Parameters for a command step.
#[derive(Debug, Clone)]
pub struct CommandStep {
    /// One or more shell commands to run sequentially.
    pub command: Vec<String>,
}

/// A single choice in an option step.
#[derive(Debug, Clone)]
pub enum OptionChoice {
    /// A regular selector item.
    Selector { label: String, next: Option<String> },
    /// A free-text input item.
    TextInput { label: String, next: Option<String> },
}

impl OptionChoice {
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            OptionChoice::Selector { label, .. } | OptionChoice::TextInput { label, .. } => label,
        }
    }
}

/// Parameters for an option step.
#[derive(Debug, Clone)]
pub struct OptionStep {
    pub choices: Vec<OptionChoice>,
    /// Template string that resolves to a file path; contents shown as context.
    pub plan: Option<String>,
}

impl TryFrom<StepConfig> for StepKind {
    type Error = CruiseError;

    #[expect(
        clippy::too_many_lines,
        reason = "one flat dispatch over every step kind"
    )]
    fn try_from(config: StepConfig) -> Result<Self> {
        if config.quality_gates.is_some()
            && (config.prompt.is_none() && config.prompt_file.is_none()
                || config.command.is_some()
                || config.option.is_some()
                || config.parallel.is_some()
                || config.group.is_some()
                || config.workflow_call.is_some()
                || config.squash_merge.is_some()
                || config.github_review.is_some())
        {
            return Err(CruiseError::InvalidStepConfig(
                "quality_gates are only supported on ordinary prompt steps".to_string(),
            ));
        }
        if config.squash_merge.is_some() {
            crate::config::validate_squash_merge_step("step", &config)?;
            return Ok(StepKind::SquashMerge);
        }
        crate::config::validate_parallel_step("parallel", &config)?;
        if let Some(output_file) = config.output_file.as_deref() {
            crate::artifacts::validate_name(output_file).map_err(|error| {
                CruiseError::InvalidStepConfig(format!(
                    "invalid output_file '{output_file}': {error}"
                ))
            })?;
            if config.parallel.is_none() && config.prompt.is_none() && config.prompt_file.is_none()
            {
                let kind = if config.command.is_some() {
                    "command"
                } else if config.option.is_some() {
                    "option"
                } else if config.group.is_some() {
                    "group"
                } else if config.workflow_call.is_some() {
                    "workflow_call"
                } else {
                    "non-prompt"
                };
                return Err(CruiseError::InvalidStepConfig(format!(
                    "output_file is only supported on prompt steps (found {kind})"
                )));
            }
        }
        let is_prompt_step = config.parallel.is_none()
            && config.group.is_none()
            && config.workflow_call.is_none()
            && config.command.is_none()
            && config.option.is_none()
            && (config.prompt.is_some() || config.prompt_file.is_some());
        if config.computer_use.is_some() && !is_prompt_step {
            return Err(CruiseError::InvalidStepConfig(
                "computer_use is only supported on prompt steps".to_string(),
            ));
        }
        if config.subagent_model.is_some() && !is_prompt_step {
            return Err(CruiseError::InvalidStepConfig(
                "subagent_model is only supported on prompt steps".to_string(),
            ));
        }
        if !config.disallowed_tools.is_empty() && !is_prompt_step {
            return Err(CruiseError::InvalidStepConfig(
                "disallowed_tools is only supported on prompt steps".to_string(),
            ));
        }
        if config.permission.is_some() && !is_prompt_step {
            return Err(CruiseError::InvalidStepConfig(
                "permission is only supported on prompt steps".to_string(),
            ));
        }
        if let Some(children) = config.parallel {
            return Ok(StepKind::Parallel(children));
        }
        if let Some(review) = config.github_review {
            let Some(prompt) = config.prompt else {
                return Err(CruiseError::InvalidStepConfig(
                    "github-review requires a prompt (prompt_file must be resolved before execution)"
                        .to_string(),
                ));
            };
            return Ok(StepKind::GitHubReview(GitHubReviewStep {
                review,
                prompt: PromptStep {
                    model: config.model,
                    subagent_model: config.subagent_model,
                    prompt,
                    quality_gates: Vec::new(),
                    instruction: config.instruction,
                    output_file: None,
                    computer_use: config.computer_use,
                    permission: config.permission,
                    disallowed_tools: config.disallowed_tools,
                },
                report_file: config.output_file,
            }));
        }
        if config.prompt_file.is_some() {
            return Err(CruiseError::InvalidStepConfig(
                "prompt_file must be resolved before execution (internal error)".to_string(),
            ));
        }

        // Prompt step: `prompt` is present (a `prompt_file` was inlined earlier).
        if let Some(prompt) = config.prompt {
            return Ok(StepKind::Prompt(PromptStep {
                model: config.model,
                subagent_model: config.subagent_model,
                prompt,
                quality_gates: config.quality_gates.unwrap_or_default(),
                instruction: config.instruction,
                output_file: config.output_file,
                computer_use: config.computer_use,
                permission: config.permission,
                disallowed_tools: config.disallowed_tools,
            }));
        }

        if config.allow_commit {
            return Err(CruiseError::InvalidStepConfig(
                "allow_commit is only supported on prompt steps".to_string(),
            ));
        }
        // Command step: `command` field is present without `option`.
        if let Some(cmd) = config.command
            && config.option.is_none()
        {
            let commands = match cmd {
                StringOrVec::Single(s) => vec![s],
                StringOrVec::Multiple(v) => v,
            };
            if commands.is_empty() {
                return Err(CruiseError::InvalidStepConfig(
                    "command step must have at least one command".to_string(),
                ));
            }
            return Ok(StepKind::Command(CommandStep { command: commands }));
        }

        // Option step: `option` field is present.
        if let Some(items) = config.option {
            let choices = items_to_choices(items)?;
            return Ok(StepKind::Option(OptionStep {
                choices,
                plan: config.plan,
            }));
        }

        Err(CruiseError::InvalidStepConfig(
            "step must have a prompt, prompt_file, command, option, or parallel field".to_string(),
        ))
    }
}

/// Convert a list of `OptionItem` into `OptionChoice` values.
fn items_to_choices(items: Vec<OptionItem>) -> Result<Vec<OptionChoice>> {
    items
        .into_iter()
        .map(|item| {
            if item.selector.is_some() && item.text_input.is_some() {
                return Err(CruiseError::InvalidStepConfig(
                    "option item must have either 'selector' or 'text-input', not both".to_string(),
                ));
            }
            if let Some(label) = item.selector {
                Ok(OptionChoice::Selector {
                    label,
                    next: item.next,
                })
            } else if let Some(label) = item.text_input {
                Ok(OptionChoice::TextInput {
                    label,
                    next: item.next,
                })
            } else {
                Err(CruiseError::InvalidStepConfig(
                    "option item must have a 'selector' or 'text-input' field".to_string(),
                ))
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{IfCondition, OptionItem, StepConfig, StringOrVec};

    fn make_prompt_step() -> StepConfig {
        StepConfig {
            prompt: Some("Hello {input}".to_string()),
            model: Some("claude-opus-4-5".to_string()),
            instruction: Some("Be helpful".to_string()),
            ..Default::default()
        }
    }

    fn make_command_step() -> StepConfig {
        StepConfig {
            command: Some(StringOrVec::Single("cargo test".to_string())),
            ..Default::default()
        }
    }

    fn make_option_step() -> StepConfig {
        StepConfig {
            option: Some(vec![
                OptionItem {
                    selector: Some("Continue".to_string()),
                    text_input: None,
                    next: Some("next_step".to_string()),
                    return_label: None,
                },
                OptionItem {
                    selector: Some("Cancel".to_string()),
                    text_input: None,
                    next: None,
                    return_label: None,
                },
            ]),
            plan: Some("{plan}".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn squash_merge_converts_to_a_native_unit_step() {
        let config = StepConfig {
            squash_merge: Some(true),
            flag: Some(StringOrVec::from("merge")),
            ..Default::default()
        };
        assert!(matches!(
            StepKind::try_from(config),
            Ok(StepKind::SquashMerge)
        ));
    }

    #[test]
    fn squash_merge_rejects_command_payload() {
        let config = StepConfig {
            squash_merge: Some(true),
            flag: Some(StringOrVec::from("merge")),
            command: Some(StringOrVec::from("gh pr merge")),
            ..Default::default()
        };
        assert!(matches!(
            StepKind::try_from(config),
            Err(CruiseError::InvalidStepConfig(_))
        ));
    }

    #[test]
    fn test_prompt_step_conversion() {
        let config = make_prompt_step();
        let kind = StepKind::try_from(config).unwrap_or_else(|e| panic!("{e:?}"));
        match kind {
            StepKind::Prompt(step) => {
                assert_eq!(step.prompt, "Hello {input}");
                assert_eq!(step.model, Some("claude-opus-4-5".to_string()));
                assert_eq!(step.instruction, Some("Be helpful".to_string()));
            }
            _ => panic!("Expected Prompt step"),
        }
    }

    #[test]
    fn test_command_step_conversion_single() {
        let config = make_command_step();
        let kind = StepKind::try_from(config).unwrap_or_else(|e| panic!("{e:?}"));
        match kind {
            StepKind::Command(step) => {
                assert_eq!(step.command, vec!["cargo test"]);
            }
            _ => panic!("Expected Command step"),
        }
    }

    #[test]
    fn allow_commit_is_rejected_on_command_steps() {
        let mut config = make_command_step();
        config.allow_commit = true;
        let result = StepKind::try_from(config);
        assert!(matches!(result, Err(CruiseError::InvalidStepConfig(_))));
    }

    #[test]
    fn computer_use_is_rejected_on_command_steps_even_when_false() {
        let mut config = make_command_step();
        config.computer_use = Some(false);

        let Err(error) = StepKind::try_from(config) else {
            panic!("computer_use is only supported on prompt steps");
        };
        assert!(matches!(error, CruiseError::InvalidStepConfig(_)));
        assert!(error.to_string().contains("computer_use"));
    }

    #[test]
    fn prompt_step_carries_computer_use_override() {
        let mut config = StepConfig {
            prompt: Some("inspect".to_string()),
            ..StepConfig::default()
        };
        config.computer_use = Some(true);

        let StepKind::Prompt(step) =
            StepKind::try_from(config).unwrap_or_else(|error| panic!("{error}"))
        else {
            panic!("expected a prompt step");
        };
        assert_eq!(step.computer_use, Some(true));
    }

    #[test]
    fn test_command_step_conversion_multiple() {
        let config = StepConfig {
            command: Some(StringOrVec::Multiple(vec![
                "cargo fmt".to_string(),
                "cargo test".to_string(),
            ])),
            ..Default::default()
        };
        let kind = StepKind::try_from(config).unwrap_or_else(|e| panic!("{e:?}"));
        match kind {
            StepKind::Command(step) => {
                assert_eq!(step.command, vec!["cargo fmt", "cargo test"]);
            }
            _ => panic!("Expected Command step"),
        }
    }

    #[test]
    fn test_option_step_conversion() {
        let config = make_option_step();
        let kind = StepKind::try_from(config).unwrap_or_else(|e| panic!("{e:?}"));
        match kind {
            StepKind::Option(step) => {
                assert_eq!(step.choices.len(), 2);
                match &step.choices[0] {
                    OptionChoice::Selector { label, next } => {
                        assert_eq!(label, "Continue");
                        assert_eq!(next, &Some("next_step".to_string()));
                    }
                    OptionChoice::TextInput { .. } => panic!("Expected Selector"),
                }
                match &step.choices[1] {
                    OptionChoice::Selector { next, .. } => {
                        assert_eq!(next, &None);
                    }
                    OptionChoice::TextInput { .. } => panic!("Expected Selector"),
                }
            }
            StepKind::Prompt(_)
            | StepKind::Command(_)
            | StepKind::Parallel(_)
            | StepKind::GitHubReview(_)
            | StepKind::SquashMerge => {
                panic!("Expected Option step")
            }
        }
    }

    #[test]
    fn test_text_input_choice_conversion() {
        let config = StepConfig {
            option: Some(vec![OptionItem {
                selector: None,
                text_input: Some("Enter text".to_string()),
                next: Some("next".to_string()),
                return_label: None,
            }]),
            ..Default::default()
        };
        let kind = StepKind::try_from(config).unwrap_or_else(|e| panic!("{e:?}"));
        match kind {
            StepKind::Option(step) => {
                assert_eq!(step.choices.len(), 1);
                match &step.choices[0] {
                    OptionChoice::TextInput { label, next } => {
                        assert_eq!(label, "Enter text");
                        assert_eq!(next, &Some("next".to_string()));
                    }
                    OptionChoice::Selector { .. } => panic!("Expected TextInput choice"),
                }
            }
            StepKind::Prompt(_)
            | StepKind::Command(_)
            | StepKind::Parallel(_)
            | StepKind::GitHubReview(_)
            | StepKind::SquashMerge => {
                panic!("Expected Option step")
            }
        }
    }

    #[test]
    fn test_option_item_both_fields_error() {
        // error if both selector and text_input are present
        let config = StepConfig {
            option: Some(vec![OptionItem {
                selector: Some("Pick".to_string()),
                text_input: Some("Enter".to_string()),
                next: None,
                return_label: None,
            }]),
            ..Default::default()
        };
        let err = StepKind::try_from(config)
            .map_or_else(|e| e, |v| panic!("expected Err, got Ok({v:?})"));
        assert!(matches!(err, CruiseError::InvalidStepConfig(_)));
    }

    #[test]
    fn test_command_step_empty_list_error() {
        // empty command list is an error
        let config = StepConfig {
            command: Some(StringOrVec::Multiple(vec![])),
            ..Default::default()
        };
        let err = StepKind::try_from(config)
            .map_or_else(|e| e, |v| panic!("expected Err, got Ok({v:?})"));
        assert!(matches!(err, CruiseError::InvalidStepConfig(_)));
    }

    #[test]
    fn test_invalid_option_item() {
        let config = StepConfig {
            option: Some(vec![OptionItem {
                selector: None,
                text_input: None,
                next: None,
                return_label: None,
            }]),
            ..Default::default()
        };
        let err = StepKind::try_from(config)
            .map_or_else(|e| e, |v| panic!("expected Err, got Ok({v:?})"));
        assert!(matches!(err, CruiseError::InvalidStepConfig(_)));
    }

    #[test]
    fn test_unresolved_prompt_file_is_rejected() {
        let config = StepConfig {
            prompt_file: Some("prompts/implement.md".to_string()),
            ..Default::default()
        };
        let err = StepKind::try_from(config)
            .map_or_else(|e| e, |v| panic!("expected Err, got Ok({v:?})"));
        assert_eq!(
            err.to_string(),
            "invalid step config: prompt_file must be resolved before execution (internal error)"
        );
    }

    #[test]
    fn test_invalid_step_conversion() {
        let config = StepConfig::default();
        let err = StepKind::try_from(config)
            .map_or_else(|e| e, |v| panic!("expected Err, got Ok({v:?})"));
        assert!(matches!(err, CruiseError::InvalidStepConfig(_)));
    }

    #[test]
    fn test_prompt_takes_priority_over_command() {
        // When both prompt and command are present, prompt wins.
        let config = StepConfig {
            prompt: Some("Hello".to_string()),
            command: Some(StringOrVec::Single("cargo test".to_string())),
            ..Default::default()
        };
        let kind = StepKind::try_from(config).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(matches!(kind, StepKind::Prompt(_)));
    }

    #[test]
    fn test_step_with_if_condition() {
        let config = StepConfig {
            command: Some(StringOrVec::Single("git commit".to_string())),
            if_condition: Some(IfCondition {
                file_changed: Some("implement".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        // IfCondition does not affect StepKind conversion; the engine handles it.
        let kind = StepKind::try_from(config).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(matches!(kind, StepKind::Command(_)));
    }

    #[test]
    fn test_permission_is_rejected_on_command_steps() {
        let mut config = make_command_step();
        config.permission = Some(crate::config::PermissionMode::Full);
        let Err(error) = StepKind::try_from(config) else {
            panic!("permission is only supported on prompt steps");
        };
        assert!(error.to_string().contains("permission"));
    }

    #[test]
    fn test_subagent_model_is_rejected_by_non_prompt_step_conversion() {
        for body in [
            "command: echo",
            "option: [{label: finish, next: end}]",
            "parallel: {child: {prompt: inspect}}",
            "group: review",
            "workflow_call: ./callee.yaml",
        ] {
            let config: StepConfig =
                serde_yaml::from_str(&format!("{body}\nsubagent_model: haiku\n"))
                    .unwrap_or_else(|error| panic!("step fixture: {error}"));
            let Err(CruiseError::InvalidStepConfig(message)) = StepKind::try_from(config) else {
                panic!("subagent_model must not be silently ignored by {body}");
            };
            assert!(message.contains("subagent_model"), "{message}");
        }
    }

    #[test]
    fn test_prompt_step_carries_permission_override() {
        let mut config = make_prompt_step();
        config.permission = Some(crate::config::PermissionMode::ReadOnly);
        let StepKind::Prompt(step) = StepKind::try_from(config).unwrap_or_else(|e| panic!("{e}"))
        else {
            panic!("expected prompt step");
        };
        assert_eq!(
            step.permission,
            Some(crate::config::PermissionMode::ReadOnly)
        );
    }

    #[test]
    fn disallowed_tools_are_rejected_on_non_prompt_step_conversion() {
        for yaml in [
            "command: echo hello\ndisallowed_tools: [web]\n",
            "option:\n  - selector: continue\ndisallowed_tools: [subagent]\n",
            "parallel:\n  child:\n    prompt: hi\ndisallowed_tools: [web]\n",
        ] {
            let config: StepConfig = serde_yaml::from_str(yaml).unwrap_or_else(|e| panic!("{e}"));
            let Err(error) = StepKind::try_from(config) else {
                panic!("non-prompt steps cannot carry tool restrictions: {yaml}");
            };
            assert!(error.to_string().contains("disallowed_tools"));
        }
    }

    #[test]
    fn consuming_prompt_and_review_conversion_preserves_restriction_order() {
        use crate::tool_policy::ToolRestriction;

        for review in [false, true] {
            for restrictions in [
                "",
                "disallowed_tools: [subagent, web, 'shell:npm publish']\n",
            ] {
                let extra = if review {
                    "github-review:\n  bots: [reviewer]\ntimeout: 30m\n"
                } else {
                    ""
                };
                let yaml = format!("prompt: review\n{extra}{restrictions}");
                let config: StepConfig =
                    serde_yaml::from_str(&yaml).unwrap_or_else(|error| panic!("{error}"));
                let kind = StepKind::try_from(config).unwrap_or_else(|error| panic!("{error}"));
                let prompt = match kind {
                    StepKind::Prompt(prompt) => prompt,
                    StepKind::GitHubReview(review) => review.prompt,
                    _ => panic!("expected prompt or review"),
                };
                let expected = if restrictions.is_empty() {
                    vec![]
                } else {
                    vec![
                        ToolRestriction::Subagent,
                        ToolRestriction::Web,
                        ToolRestriction::ShellPrefix("npm publish".into()),
                    ]
                };
                assert_eq!(prompt.disallowed_tools, expected);
            }
        }
    }
}
