//! Effective prompt models and scheduled availability.
use crate::config::{ModelEntry, ModelSpec};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sdk {
    Jcode,
    Devin,
}

impl Sdk {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Jcode => "jcode",
            Self::Devin => "devin",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "jcode" => Some(Self::Jcode),
            "devin" => Some(Self::Devin),
            _ => None,
        }
    }
}
impl std::fmt::Display for Sdk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub enum PromptBackend {
    Sdk(Sdk),
    Command(Arc<[String]>),
}

impl PromptBackend {
    #[cfg(test)]
    pub(crate) fn from_config(command: &[String]) -> Self {
        if command.is_empty() {
            Sdk::Jcode.into()
        } else {
            Self::Command(Arc::from(command))
        }
    }

    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Sdk(sdk) => sdk.as_str(),
            Self::Command(_) => "command",
        }
    }

    pub(crate) fn is_command(&self) -> bool {
        matches!(self, Self::Command(_))
    }

    /// Only jcode runs inside Cruise's Bubblewrap sandbox.
    pub(crate) fn supports_bubblewrap(&self) -> bool {
        matches!(self, Self::Sdk(Sdk::Jcode))
    }

    pub(crate) fn identity<'a>(&self, model: &'a str) -> &'a str {
        match self {
            Self::Sdk(Sdk::Jcode) => crate::backend::effort::split_thinking_suffix(model).0,
            Self::Sdk(Sdk::Devin) | Self::Command(_) => model,
        }
    }
}

impl std::fmt::Debug for PromptBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

impl From<Sdk> for PromptBackend {
    fn from(sdk: Sdk) -> Self {
        Self::Sdk(sdk)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelCandidate {
    pub backend: PromptBackend,
    pub model: Option<String>,
}
pub type ModelCandidates = Vec<ModelCandidate>;

fn entry_backend(entry: &ModelEntry, base: &PromptBackend) -> PromptBackend {
    if let ModelEntry::SdkModel(object) = entry {
        if let Some(command) = &object.command {
            return PromptBackend::Command(Arc::from(command.as_slice()));
        }
        if let Some(sdk) = object.sdk.as_deref() {
            return Sdk::from_name(sdk).unwrap_or(Sdk::Jcode).into();
        }
    }
    base.clone()
}

/// Resolve one entry against the workflow's default backend.
#[must_use]
pub fn resolve_entry(entry: &ModelEntry, base: impl Into<PromptBackend>) -> ModelCandidate {
    ModelCandidate {
        backend: entry_backend(entry, &base.into()),
        model: Some(entry.model().to_owned()),
    }
}
/// User-declared unavailability keyed by backend and normalized model identity.
#[derive(Default, Clone)]
pub(crate) struct ModelAvailability {
    entries: Vec<(PromptBackend, String, ScheduledWindows)>,
}

type ScheduledWindows = Vec<(String, crate::model_schedule::TimeWindow)>;

pub(crate) fn availability(
    spec: Option<&ModelSpec>,
    base: impl Into<PromptBackend>,
) -> crate::error::Result<ModelAvailability> {
    let mut availability = ModelAvailability::default();
    if let Some(spec) = spec {
        spec.validate("model")?;
        if let ModelSpec::Multiple(entries) = spec {
            let base = base.into();
            for entry in entries {
                let ModelEntry::SdkModel(object) = entry else {
                    continue;
                };
                if object.disabled_during.is_empty() {
                    continue;
                }
                let backend = entry_backend(entry, &base);
                let model = backend.identity(&object.model).to_owned();
                let windows = object
                    .disabled_during
                    .iter()
                    .map(|raw| {
                        crate::model_schedule::parse_time_window(raw)
                            .map(|window| (raw.clone(), window))
                    })
                    .collect::<crate::error::Result<Vec<_>>>()?;
                availability.entries.push((backend, model, windows));
            }
        }
    }
    Ok(availability)
}

impl ModelAvailability {
    pub(crate) fn disabled_by(
        &self,
        backend: &PromptBackend,
        model: &str,
        unix_secs: i64,
    ) -> Option<&str> {
        let base = backend.identity(model);
        self.entries
            .iter()
            .filter(|(owner, candidate, _)| owner == backend && candidate == base)
            .flat_map(|(_, _, windows)| windows)
            .find(|(_, window)| window.contains(unix_secs))
            .map(|(raw, _)| raw.as_str())
    }
}

/// An empty planning list is accepted configuration, not a model override.
pub(crate) fn planning_spec<'a>(
    plan: Option<&'a ModelSpec>,
    global: Option<&'a ModelSpec>,
) -> Option<&'a ModelSpec> {
    plan.filter(|spec| spec.primary().is_some()).or(global)
}

/// Select the advisor role's model before applying the usual step override.
pub(crate) fn advisor_spec<'a>(
    advisor: Option<&'a ModelSpec>,
    plan: Option<&'a ModelSpec>,
    global: Option<&'a ModelSpec>,
) -> Option<&'a ModelSpec> {
    planning_spec(advisor, planning_spec(plan, global))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SdkSessionId {
    pub sdk: Sdk,
    pub id: String,
}

/// Resolve strings against the workflow backend, never the preceding entry.
#[must_use]
pub fn resolve_candidates(
    spec: Option<&ModelSpec>,
    base: impl Into<PromptBackend>,
) -> ModelCandidates {
    let base = base.into();
    match spec {
        Some(ModelSpec::Single(model)) => vec![ModelCandidate {
            backend: base,
            model: Some(model.clone()),
        }],
        Some(ModelSpec::Multiple(entries)) if !entries.is_empty() => entries
            .iter()
            .take(
                if base.is_command() && !spec.is_some_and(|s| s.uses_candidate_backends(true)) {
                    1
                } else {
                    entries.len()
                },
            )
            .map(|entry| resolve_entry(entry, base.clone()))
            .collect(),
        _ => vec![ModelCandidate {
            backend: base,
            model: None,
        }],
    }
}

/// A matching step override retains the workflow's model chain.
#[must_use]
pub fn select_step_model(
    workflow: Option<&ModelSpec>,
    step: Option<&str>,
    base: impl Into<PromptBackend>,
) -> ModelCandidates {
    let base = base.into();
    match step {
        None => resolve_candidates(workflow, base),
        Some(_) => resolve_candidates(step_model_spec(workflow, step, base.clone()).as_ref(), base),
    }
}

pub(crate) fn step_keeps_chain(
    workflow: Option<&ModelSpec>,
    model: &str,
    base: &PromptBackend,
) -> bool {
    workflow
        .and_then(ModelSpec::primary)
        .is_some_and(|primary| {
            let same_backend = match workflow {
                Some(ModelSpec::Multiple(entries)) => entries
                    .first()
                    .is_some_and(|entry| entry_backend(entry, base) == *base),
                _ => true,
            };
            same_backend && base.identity(primary) == base.identity(model)
        })
}

pub(crate) fn step_model_spec(
    workflow: Option<&ModelSpec>,
    step: Option<&str>,
    base: impl Into<PromptBackend>,
) -> Option<ModelSpec> {
    let base = base.into();
    match step {
        None => workflow.cloned(),
        Some(model) if step_keeps_chain(workflow, model, &base) => {
            let mut selected = workflow.cloned()?;
            match &mut selected {
                ModelSpec::Single(primary) => model.clone_into(primary),
                ModelSpec::Multiple(entries) => match entries.first_mut()? {
                    ModelEntry::String(primary) => model.clone_into(primary),
                    ModelEntry::SdkModel(primary) => model.clone_into(&mut primary.model),
                },
            }
            Some(selected)
        }
        Some(model) => Some(ModelSpec::Single(model.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_window_step_effort_override_preserves_object_and_fallbacks() {
        let primary = "test-window-step/model:low";
        let overridden = "test-window-step/model:high";
        let workflow: ModelSpec = serde_json::from_value(serde_json::json!([
            {"model": primary, "disabled_during": ["00:00-24:00"]},
            "test-window-step/spare"
        ]))
        .unwrap_or_else(|error| panic!("disabled_during fixture must deserialize: {error}"));
        let selected = step_model_spec(Some(&workflow), Some(overridden), Sdk::Jcode)
            .unwrap_or_else(|| panic!("matching base identity retains the workflow spec"));
        let mut expected =
            serde_json::to_value(&workflow).unwrap_or_else(|error| panic!("{error}"));
        expected[0]["model"] = serde_json::json!(overridden);
        assert_eq!(
            serde_json::to_value(&selected).unwrap_or_else(|error| panic!("{error}")),
            expected
        );
        let candidates = resolve_candidates(Some(&selected), Sdk::Jcode);
        assert_eq!(candidates[0].backend, Sdk::Jcode.into());
        assert_eq!(candidates[0].model.as_deref(), Some(overridden));
        assert_eq!(candidates[1].backend, Sdk::Jcode.into());
    }

    #[test]
    fn disabled_window_is_applied_to_the_single_sdk() {
        let workflow: ModelSpec = serde_json::from_value(serde_json::json!([
            {"model": "test-window-identity/model:low", "disabled_during": ["00:00-24:00"]},
            "test-window-identity/spare"
        ]))
        .unwrap_or_else(|error| panic!("disabled_during fixture must deserialize: {error}"));
        let availability =
            availability(Some(&workflow), Sdk::Jcode).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(
            availability.disabled_by(&Sdk::Jcode.into(), "test-window-identity/model:high", 0),
            Some("00:00-24:00")
        );
    }

    #[test]
    fn command_primary_does_not_lend_backend_to_sdk_step_override() {
        let workflow: ModelSpec = serde_json::from_value(serde_json::json!([
            {"model": "same/model", "command": ["runner"]},
            {"model": "spare", "sdk": "jcode"}
        ]))
        .unwrap_or_else(|error| panic!("{error}"));
        let selected = step_model_spec(Some(&workflow), Some("same/model"), Sdk::Jcode)
            .unwrap_or_else(|| panic!("a step override always selects a model"));
        let candidates = resolve_candidates(Some(&selected), Sdk::Jcode);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].backend, Sdk::Jcode.into());
        assert_eq!(candidates[0].model.as_deref(), Some("same/model"));
    }

    #[test]
    fn inherited_command_chain_step_override_keeps_argv_identity_and_windows() {
        let workflow: ModelSpec = serde_json::from_value(serde_json::json!([
            {"model": "same/model", "disabled_during": ["00:00-24:00"]},
            "spare"
        ]))
        .unwrap_or_else(|error| panic!("{error}"));
        let base = PromptBackend::from_config(&["runner".to_owned()]);
        let selected = step_model_spec(Some(&workflow), Some("same/model"), base.clone())
            .unwrap_or_else(|| panic!("matching command identity retains the chain"));
        let candidates = resolve_candidates(Some(&selected), base);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].model.as_deref(), Some("same/model"));
        assert_eq!(candidates[0].backend, candidates[1].backend);
        assert!(candidates[0].backend.is_command());
    }

    #[test]
    fn legacy_command_strings_still_select_only_the_primary() {
        let workflow: ModelSpec = serde_json::from_str("[\"first\", \"second\"]")
            .unwrap_or_else(|error| panic!("{error}"));
        let base = PromptBackend::from_config(&["runner".to_owned()]);
        let candidates = resolve_candidates(Some(&workflow), base);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].model.as_deref(), Some("first"));
        assert!(candidates[0].backend.is_command());
    }

    #[test]
    fn resolve_entry_uses_the_workflow_sdk_for_every_entry() {
        let string = ModelEntry::String("worker".to_owned());
        let scheduled = ModelEntry::SdkModel(crate::config::SdkModel {
            sdk: None,
            command: None,
            model: "worker".to_owned(),
            disabled_during: vec!["00:00-24:00".to_owned()],
        });
        for entry in [&string, &scheduled] {
            assert_eq!(
                resolve_entry(entry, Sdk::Jcode),
                ModelCandidate {
                    backend: Sdk::Jcode.into(),
                    model: Some("worker".to_owned())
                }
            );
        }
    }
}
