//! Retryable-failure handling for the jcode SDK backend.
//!
//! `FallbackEngine` decides, after a failed turn, whether to retry and how.
//! It runs in one of two modes, selected by whether the workflow declares an
//! explicit `retry:` block or a model array with fallback entries
//! ([`crate::config::RetryConfig`]):
//!
//! - **No policy** — cruise's historical behavior: only a backend-reported
//!   rate limit (`Failure::Limited`) is retryable, always on the same model,
//!   on the command backend's 2s-doubling backoff
//!   ([`crate::step::command::calculate_backoff`]).
//! - **Policy** — 4xx (except 429, 401, 403, 407 and 408), 5xx and network
//!   failures become retryable too ([`jcode_fallback::classify_retryable`]), the backoff
//!   becomes `min(base_delay_ms * 2^(attempt-1), 8s)` with jitter (a server
//!   `Retry-After` hint wins), and a failing model is swapped at once for the
//!   next usable entry of its fallback chain (a rate-limited model is cooled
//!   down first) — with no delay, a fresh budget, and never after the turn already streamed visible text. A
//!   [`RetryClass::ClientError`] only switches and leaves no cooldown behind,
//!   while a [`RetryClass::ModelMissing`] switches *and* cools the model down
//!   so later turns stop re-selecting a model the provider does not have;
//!   see [`jcode_fallback::classify_retryable`] for the per-status rules.
//!
//! The retry *budget* is always the caller's existing `PromptRun::max_retries`,
//! spent per model: this module adds no second retry count, and
//! `max_retries == 0` (`--rate-limit-retries 0`) disables retrying, and
//! therefore switching for retryable responses; an unusable model reference
//! can still move to the next entry because no request was sent.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, PoisonError, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jcode_fallback::{
    CooldownTable, FailedAttempt, NextAction, RetryClass, classify_limited_message,
    classify_retryable, failure_detail, next_action, provider_head,
};

use crate::backend::effort::split_thinking_suffix;
use crate::config::RetryConfig;
use crate::model_selection::{
    ModelAvailability, ModelCandidate, ModelCandidates, PromptBackend, Sdk,
};

/// Fallback-chain key used when no model-specific chain matches.
pub(crate) const DEFAULT_CHAIN_KEY: &str = "default";

/// Suffix marking a chain key or entry as a provider wildcard (`anthropic/*`).
pub(crate) const WILDCARD_SUFFIX: &str = "/*";

/// Backend-selected model syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ModelReferenceFormat {
    LegacyEffort,
    Exact,
}

/// Reasoning effort suffix on a model reference.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ModelSuffix<'a> {
    Effort(&'a str),
}

impl ModelReferenceFormat {
    fn for_backend(backend: &PromptBackend) -> Self {
        if *backend == Sdk::Jcode.into() {
            Self::LegacyEffort
        } else {
            Self::Exact
        }
    }

    pub(crate) fn split(format: Self, model: &str) -> (&str, Option<ModelSuffix<'_>>) {
        match format {
            Self::Exact => (model, None),
            Self::LegacyEffort => {
                let (base, effort) = split_thinking_suffix(model);
                (base, effort.map(ModelSuffix::Effort))
            }
        }
    }

    fn suffix(format: Self, suffix: ModelSuffix<'_>) -> String {
        match (format, suffix) {
            (Self::LegacyEffort, ModelSuffix::Effort(value)) => format!(":{value}"),
            (Self::Exact, _) => String::new(),
        }
    }
}

/// The process-wide fallback policy for calls that are not inside a run task
/// (for example, config inspection and focused unit tests).
///
/// Run tasks must use [`with_active_policy`] instead: `run --all` resolves
/// several configs concurrently, so one process-wide slot cannot identify
/// which policy belongs to a prompt.
static ACTIVE_POLICY: LazyLock<RwLock<Option<Arc<RetryPolicy>>>> =
    LazyLock::new(|| RwLock::new(None));

/// Process-wide cooldowns for models that failed retryably.
///
/// A workflow may recreate its retry policy when a later turn or config reload
/// starts, but the plan requires a failed model to remain skipped for the full
/// cooldown window within this process. The map is deliberately in memory only
/// and is keyed by backend and normalized model identity.
type ModelCooldowns = HashMap<PromptBackend, CooldownTable>;
static MODEL_COOLDOWNS: LazyLock<Mutex<ModelCooldowns>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

// Policy context for one asynchronous run. Tokio task-local storage follows
// the run future without changing the public `crate::executor::PromptRun`
// shape or sharing policies between concurrent sessions.
tokio::task_local! {
    static TASK_POLICY: Option<Arc<RetryPolicy>>;
}

/// A published retry policy, whether explicit or derived from a model array.
///
/// Model cooldowns are process-wide and independent of this policy's config so
/// recreating a policy for a later turn cannot immediately reuse a failed model.
pub struct RetryPolicy {
    config: RetryConfig,
}

impl RetryPolicy {
    /// Wrap `config` as a retry policy.
    #[must_use]
    pub(crate) fn new(config: RetryConfig) -> Self {
        Self { config }
    }

    pub(crate) fn validate_candidates(
        &self,
        candidates: &[ModelCandidate],
    ) -> crate::error::Result<()> {
        validate_candidate_chain(Some(&self.config), candidates)
    }

    /// Validate strict-isolation candidate filtering before any backend starts.
    ///
    /// The original chain is checked first so existing capability and explicit-chain
    /// rejections keep their meaning. A fallback-chain key that selects only command
    /// candidates would silently lose its target once strict isolation removes those
    /// candidates, so it is an explicit configuration error.
    pub(crate) fn validate_strict_isolation_candidates(
        &self,
        original_candidates: &[ModelCandidate],
    ) -> crate::error::Result<()> {
        self.validate_candidates(original_candidates)?;
        for key in self.config.fallback_chains.keys() {
            let mut matches_command = false;
            let mut matches_sdk = false;
            for candidate in original_candidates {
                let Some(model) = candidate.model.as_deref() else {
                    continue;
                };
                if !chain_key_matches(key, &candidate.backend, model) {
                    continue;
                }
                if candidate.backend.supports_bubblewrap() {
                    matches_sdk = true;
                } else {
                    matches_command = true;
                }
            }
            if matches_command && !matches_sdk {
                return Err(crate::error::CruiseError::InvalidStepConfig(format!(
                    "`retry.fallback_chains` key `{key}` names only command or devin candidates, which strict isolation removes"
                )));
            }
        }
        Ok(())
    }

    /// Mark `model` as recently failed, so later turns prefer its fallbacks.
    ///
    /// Keyed by the effort-stripped reference: `provider/m:high` and
    /// `provider/m:low` are the same model behind the same quota.
    #[cfg(test)]
    fn start_cooldown(_format: ModelReferenceFormat, model: &str) {
        Self::start_backend_cooldown(&Sdk::Jcode.into(), model);
    }
    pub(crate) fn start_backend_cooldown(backend: &PromptBackend, model: &str) {
        MODEL_COOLDOWNS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(backend.clone())
            .or_default()
            .start(backend.identity(model));
    }

    /// Whether `model` is still cooling down, dropping expired entries as it
    /// goes.
    #[cfg(test)]
    fn is_cooling(_format: ModelReferenceFormat, model: &str) -> bool {
        Self::is_backend_cooling(&Sdk::Jcode.into(), model)
    }
    fn is_backend_cooling(backend: &PromptBackend, model: &str) -> bool {
        Self::backend_cooldown_remaining(backend, model).is_some()
    }

    pub(crate) fn backend_cooldown_remaining(
        backend: &PromptBackend,
        model: &str,
    ) -> Option<Duration> {
        MODEL_COOLDOWNS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(backend)?
            .remaining(backend.identity(model))
    }
}

/// Build a retry policy for one resolved workflow config.
#[must_use]
pub fn policy_for_config(policy: Option<RetryConfig>) -> Option<Arc<RetryPolicy>> {
    policy.map(|config| Arc::new(RetryPolicy::new(config)))
}

/// Publish `policy` for calls that are not inside a run-task scope.
pub(crate) fn set_active_policy(policy: Option<RetryConfig>) {
    let mut slot = ACTIVE_POLICY
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    *slot = policy_for_config(policy);
}

/// Run `future` with the policy belonging to one workflow session.
pub async fn with_active_policy<F, T>(policy: Option<Arc<RetryPolicy>>, future: F) -> T
where
    F: Future<Output = T>,
{
    TASK_POLICY.scope(policy, future).await
}

/// The retry policy in force, or `None` when no workflow declared one.
///
/// A run-task scope wins over the process-wide fallback, including an explicit
/// `None`, so concurrent sessions cannot observe each other's policy.
#[must_use]
pub fn active_policy() -> Option<Arc<RetryPolicy>> {
    if let Ok(policy) = TASK_POLICY.try_with(Clone::clone) {
        return policy;
    }
    ACTIVE_POLICY
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Stable low-cardinality category for retry telemetry and error types.
#[must_use]
pub(crate) fn telemetry_type(class: RetryClass) -> &'static str {
    match class {
        RetryClass::RateLimit => "rate_limit",
        RetryClass::ServerError => "server_error",
        RetryClass::ClientError => "client_error",
        RetryClass::ModelMissing => "model_missing",
        RetryClass::Network => "network",
        RetryClass::ModelUnusable => "model_unusable",
        RetryClass::LaunchUnavailable => "launch_unavailable",
    }
}

/// How a turn failed, as reported by the backend.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Failure<'a> {
    /// The backend tagged this as a limit; context/output exhaustion must not
    /// be mistaken for a transient provider limit.
    Limited(&'a str),
    /// Any other failure; retryable only when [`classify_retryable`] says so.
    Failed(&'a str),
    /// The backend refused the model reference before sending anything (an
    /// unparseable `provider/model[:effort]`, an unknown effort suffix).
    Unusable(&'a str),
    Unstarted(&'a str),
    /// Devin answered the sent `session/prompt` with a usage limit before any
    /// observed turn activity, on a fresh session. The prompt was sent and may
    /// have run; only an explicit `retry.devin_prompt_limit_resend` lets it reach
    /// the next candidate, and never a same-model retry.
    PromptLimited(&'a str),
    /// Devin refused a prompt whose lack of effects was established by the caller.
    EffectFreeLimit(&'a str),
}
impl<'a> Failure<'a> {
    /// The reported failure text.
    fn message(self) -> &'a str {
        match self {
            Failure::Limited(message)
            | Failure::Failed(message)
            | Failure::Unusable(message)
            | Failure::Unstarted(message)
            | Failure::PromptLimited(message)
            | Failure::EffectFreeLimit(message) => message,
        }
    }
}

/// What the caller should do after a failed turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RetryAction {
    /// Re-run immediately on `to`, with a fresh retry budget.
    Switch {
        from: Option<String>,
        to: String,
        /// Failure detail for the notice: the HTTP status code the provider
        /// named, else the [`RetryClass`] label.
        detail: String,
        /// Retries spent so far, across every model.
        attempt: usize,
        /// Retries this run may spend in total.
        of: usize,
    },
    /// Re-run on the same model after `delay`.
    Backoff {
        delay: Duration,
        class: RetryClass,
        /// Retries spent so far, across every model.
        attempt: usize,
        /// Retries this run may spend in total.
        of: usize,
    },
    /// Surface the failure.
    GiveUp,
}

/// The full positive Devin reset duration, without the generic header clamp.
/// Prefer the longest hint; an invalid numeric hint makes the wait unknown.
pub(crate) fn parse_usage_reset(text: &str) -> Option<Duration> {
    let lower = text.to_ascii_lowercase();
    let head = provider_head(&lower);
    [
        ("retry-after-ms", 1),
        ("retry_after_ms", 1),
        ("retry-after", 1_000),
        ("retry_after", 1_000),
        ("retry after", 1_000),
        ("reset in", 0),
        ("resets in", 0),
    ]
    .into_iter()
    .flat_map(|(marker, scale)| {
        head.match_indices(marker).filter_map(move |(at, _)| {
            if head[..at]
                .ends_with(|ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
            {
                return None;
            }
            let after = &head[at + marker.len()..];
            if !after.starts_with([' ', '\t', ':', '=', '"', '\'']) {
                return None;
            }
            let value = after.trim_start_matches([' ', '\t', ':', '=', '"', '\'']);
            let end = value.bytes().take_while(u8::is_ascii_digit).count();
            if end == 0 {
                return (value.starts_with(['+', '-', '.'])
                    && value.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
                .then_some(Err(()));
            }
            let amount = value[..end].parse::<u64>();
            let tail = &value[end..];
            if scale != 0 {
                // Reject fractional/malformed numbers rather than retrying early.
                let boundary = tail.is_empty()
                    || tail.starts_with([' ', '\t', '\r', '\n', '"', '\'', ';', ')', '}', ']'])
                    || tail.strip_prefix(',').is_some_and(|rest| {
                        !rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
                    })
                    || tail.strip_prefix('.').is_some_and(|rest| {
                        rest.is_empty() || rest.starts_with(char::is_whitespace)
                    });
                return Some(if boundary {
                    amount.map_err(|_| ()).map(if scale == 1 {
                        Duration::from_millis
                    } else {
                        Duration::from_secs
                    })
                } else {
                    Err(())
                });
            }
            if !tail.starts_with(char::is_whitespace) {
                return Some(Err(()));
            }
            let unit = tail.trim_start();
            let end = unit.bytes().take_while(u8::is_ascii_alphabetic).count();
            if unit[end..].starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_') {
                return Some(Err(()));
            }
            let seconds = match &unit[..end] {
                "second" | "seconds" => 1,
                "minute" | "minutes" => 60,
                "hour" | "hours" => 3_600,
                _ => return Some(Err(())),
            };
            Some(
                amount
                    .ok()
                    .and_then(|amount| amount.checked_mul(seconds))
                    .map(Duration::from_secs)
                    .ok_or(()),
            )
        })
    })
    .try_fold(Duration::ZERO, |longest, delay| {
        delay.map(|delay| longest.max(delay))
    })
    .ok()
    .filter(|delay| !delay.is_zero())
}

/// The fallback chain for `model`, most specific key first: the exact
/// `provider/model`, then `provider/*`, then [`DEFAULT_CHAIN_KEY`].
///
/// A `provider/*` **entry** keeps the failing model id and swaps only the
/// provider, carrying the reference's effort or variant suffix along; every other entry
/// is used verbatim. Entries equal to the failing model, and duplicates, are
/// dropped.
fn explicit_chain<'a>(
    format: ModelReferenceFormat,
    config: &'a RetryConfig,
    model: Option<&str>,
) -> Option<&'a Vec<String>> {
    model
        .and_then(|raw| {
            config.fallback_chains.get(raw).or_else(|| {
                let base = ModelReferenceFormat::split(format, raw).0;
                config.fallback_chains.get(base).or_else(|| {
                    base.split_once('/').and_then(|(provider, _)| {
                        config
                            .fallback_chains
                            .get(&format!("{provider}{WILDCARD_SUFFIX}"))
                    })
                })
            })
        })
        .or_else(|| config.fallback_chains.get(DEFAULT_CHAIN_KEY))
}

#[cfg(test)]
fn chain_for(
    format: ModelReferenceFormat,
    config: &RetryConfig,
    model: Option<&str>,
) -> VecDeque<String> {
    chain_for_sdk(format, config, model, true)
}

#[cfg(test)]
fn chain_for_sdk(
    format: ModelReferenceFormat,
    config: &RetryConfig,
    model: Option<&str>,
    same_sdk: bool,
) -> VecDeque<String> {
    chain_for_formats(format, format, config, model, same_sdk)
}

pub(crate) fn chain_for_formats(
    format: ModelReferenceFormat,
    entry_format: ModelReferenceFormat,
    config: &RetryConfig,
    model: Option<&str>,
    same_sdk: bool,
) -> VecDeque<String> {
    let base = model.map(|m| ModelReferenceFormat::split(format, m).0);
    let effort = model
        .and_then(|m| ModelReferenceFormat::split(format, m).1)
        .map(|suffix| ModelReferenceFormat::suffix(entry_format, suffix));
    let entries = explicit_chain(format, config, model);

    let mut chain: VecDeque<String> = VecDeque::new();
    for entry in entries.into_iter().flatten() {
        let Some(candidate) = expand_entry(entry, base, effort.as_deref()) else {
            continue;
        };
        let candidate_base = ModelReferenceFormat::split(entry_format, &candidate).0;
        if (same_sdk && Some(candidate_base) == base)
            || chain.iter().any(|existing| {
                ModelReferenceFormat::split(entry_format, existing).0 == candidate_base
            })
        {
            continue;
        }
        chain.push_back(candidate);
    }
    chain
}

/// Resolve the authoritative sequence before capability validation or cooldowns.
pub(crate) fn effective_candidates(
    config: Option<&RetryConfig>,
    candidates: &[ModelCandidate],
    base: impl Into<PromptBackend>,
) -> ModelCandidates {
    let Some(first) = candidates.first() else {
        return Vec::new();
    };
    let primary = ModelCandidate {
        backend: first.backend.clone(),
        model: first.model.clone().filter(|model| !model.is_empty()),
    };
    if config.is_some_and(|config| !config.model_fallback) {
        return vec![primary];
    }
    let format = ModelReferenceFormat::for_backend(&primary.backend);
    if let Some(config) = config.filter(|config| {
        !candidates
            .iter()
            .any(|candidate| candidate.backend.is_command())
            && explicit_chain(format, config, primary.model.as_deref()).is_some()
    }) {
        let base = base.into();
        let backend = if base.is_command() {
            primary.backend.clone()
        } else {
            base
        };
        let chain = chain_for_formats(
            format,
            ModelReferenceFormat::for_backend(&backend),
            config,
            primary.model.as_deref(),
            primary.backend == backend,
        );
        let mut result = vec![primary];
        result.extend(chain.into_iter().map(|model| ModelCandidate {
            backend: backend.clone(),
            model: Some(model),
        }));
        return result;
    }
    let mut seen = std::collections::HashSet::new();
    if let Some(model) = first.model.as_deref().filter(|m| !m.is_empty()) {
        seen.insert((&first.backend, first.backend.identity(model)));
    }
    let tail = candidates.iter().skip(1).filter(|candidate| {
        candidate.model.as_deref().is_some_and(|model| {
            seen.insert((&candidate.backend, candidate.backend.identity(model)))
        })
    });
    std::iter::once(primary).chain(tail.cloned()).collect()
}

pub(crate) fn validate_candidate_chain(
    config: Option<&RetryConfig>,
    candidates: &[ModelCandidate],
) -> crate::error::Result<()> {
    if let (Some(config), Some(primary)) = (config, candidates.first())
        && candidates
            .iter()
            .any(|candidate| candidate.backend.is_command())
        && explicit_chain(
            ModelReferenceFormat::for_backend(&primary.backend),
            config,
            primary.model.as_deref(),
        )
        .is_some()
    {
        return Err(crate::error::CruiseError::InvalidStepConfig(
            "`retry.fallback_chains` cannot override a model candidate list containing command backends".into(),
        ));
    }
    Ok(())
}
/// Whether a fallback-chain key selects `model` on `backend`, using the same
/// exact/base/provider-wildcard/default lookup order as [`explicit_chain`].
fn chain_key_matches(key: &str, backend: &PromptBackend, model: &str) -> bool {
    if key == DEFAULT_CHAIN_KEY {
        return true;
    }
    let format = ModelReferenceFormat::for_backend(backend);
    let (base, _) = ModelReferenceFormat::split(format, model);
    if key == model || key == base {
        return true;
    }
    let Some(provider) = key.strip_suffix(WILDCARD_SUFFIX) else {
        return false;
    };
    base.split_once('/')
        .is_some_and(|(candidate_provider, _)| candidate_provider == provider)
}

/// Resolve one chain entry against the failing reference.
fn expand_entry(entry: &str, base: Option<&str>, effort: Option<&str>) -> Option<String> {
    let Some(provider) = entry.strip_suffix(WILDCARD_SUFFIX) else {
        return Some(entry.to_string());
    };
    // A provider wildcard has nothing to keep when the failing reference did
    // not name a model at all.
    let failing = base?;
    let model_id = failing.split_once('/').map_or(failing, |(_, model)| model);
    Some(format!(
        "{provider}/{model_id}{}",
        effort.unwrap_or_default()
    ))
}

#[derive(Debug, Clone)]
pub(crate) enum Unavailable {
    CoolingDown(Duration),
    TimeWindow(String),
}

pub(crate) type PermissionRejections = Vec<(usize, ModelCandidate, &'static str)>;

/// Per-run retry state: which model the next attempt uses, what is left of the
/// fallback chain, and how much of the retry budget the current model spent.
pub(crate) struct FallbackEngine {
    policy: Option<Arc<RetryPolicy>>,
    max_retries: usize,
    effective: ModelCandidates,
    current_index: usize,
    next_index: usize,
    unusable: HashMap<usize, &'static str>,
    permission_rejections: PermissionRejections,
    primary_checks_cooldown: bool,
    /// Retries spent on the current model.
    attempts: usize,
    /// Retries spent across every model, for notices.
    total: usize,
    /// Retries the run may spend in total, for notices.
    budget: usize,
    /// An availability-driven model replacement made before the first attempt,
    /// waiting to be reported.
    startup_switch: Option<(String, String)>,
    switch_after_failure: bool,
    availability: ModelAvailability,
    /// Why the primary was unavailable before the first attempt.
    startup_reason: Option<Unavailable>,
    /// No configured model is usable because all are disabled or cooling down.
    startup_blocked: bool,
}

impl FallbackEngine {
    /// Start a run of `model_ref` under `policy`.
    ///
    /// `model_ref` reaches the backend exactly as the caller wrote it (an empty
    /// reference means "backend default"); only a fallback switch replaces it.
    /// When the configured model is still cooling down from an earlier turn,
    /// the run starts on the first usable chain entry instead — reported
    /// through [`FallbackEngine::take_startup_switch`], so a run never silently
    /// uses a model the workflow did not name.
    #[must_use]
    #[cfg(test)]
    pub(crate) fn new(
        policy: Option<Arc<RetryPolicy>>,
        model_ref: Option<&str>,
        max_retries: usize,
    ) -> Self {
        Self::new_candidates(
            ModelAvailability::default(),
            policy,
            crate::model_selection::Sdk::Jcode,
            crate::model_selection::Sdk::Jcode,
            model_ref,
            &[],
            max_retries,
        )
    }

    #[cfg(test)]
    fn new_candidates(
        availability: ModelAvailability,
        policy: Option<Arc<RetryPolicy>>,
        sdk: Sdk,
        base_sdk: Sdk,
        model_ref: Option<&str>,
        candidates: &[ModelCandidate],
        max_retries: usize,
    ) -> Self {
        let mut all = vec![ModelCandidate {
            backend: sdk.into(),
            model: model_ref.map(str::to_owned),
        }];
        all.extend_from_slice(candidates);
        Self::from_candidates(
            availability,
            policy,
            base_sdk.into(),
            &all,
            max_retries,
            false,
        )
    }

    pub(crate) fn from_candidates(
        availability: ModelAvailability,
        policy: Option<Arc<RetryPolicy>>,
        base: PromptBackend,
        candidates: &[ModelCandidate],
        max_retries: usize,
        explicit_backends: bool,
    ) -> Self {
        let config = policy.as_ref().map(|p| &p.config);
        let switch_after_failure = config.is_some_and(|config| config.model_fallback);
        let primary = &candidates[0];
        let effective = if config.is_some() || explicit_backends {
            effective_candidates(
                config.filter(|c| !explicit_backends || c.model_fallback),
                candidates,
                base,
            )
        } else {
            vec![ModelCandidate {
                backend: primary.backend.clone(),
                model: primary.model.clone().filter(|model| !model.is_empty()),
            }]
        };
        let primary_checks_cooldown = policy.is_some() || explicit_backends;
        let mut engine = Self {
            policy,
            max_retries,
            effective,
            current_index: 0,
            next_index: 1,
            unusable: HashMap::new(),
            permission_rejections: Vec::new(),
            primary_checks_cooldown,
            attempts: 0,
            total: 0,
            budget: 0,
            startup_switch: None,
            switch_after_failure,
            availability,
            startup_reason: None,
            startup_blocked: false,
        };
        if let Some(current) = engine.model() {
            let reason = engine
                .availability
                .disabled_by(engine.backend(), current, unix_seconds())
                .map(|window| Unavailable::TimeWindow(window.to_owned()))
                .or_else(|| {
                    if engine.primary_checks_cooldown {
                        RetryPolicy::backend_cooldown_remaining(engine.backend(), current)
                            .map(Unavailable::CoolingDown)
                    } else {
                        None
                    }
                });
            if let Some(reason) = reason {
                let previous = engine.current_index;
                engine.startup_reason = Some(reason);
                if engine.select_candidate() {
                    engine.startup_switch = engine.effective[previous]
                        .model
                        .as_ref()
                        .zip(engine.model())
                        .map(|(from, to)| (from.clone(), to.to_owned()));
                } else {
                    engine.startup_blocked = true;
                }
            }
        }
        // One budget per model, so `max_retries` retries of the primary plus,
        // for every chain entry, its switch and its own `max_retries` retries.
        engine.budget = max_retries
            .saturating_add(1)
            .saturating_mul(1 + engine.effective.len() - engine.next_index)
            .saturating_sub(1);
        engine
    }

    /// The model reference the next attempt must run with.
    #[must_use]
    pub(crate) fn model(&self) -> Option<&str> {
        self.effective[self.current_index].model.as_deref()
    }
    pub(crate) fn backend(&self) -> &PromptBackend {
        &self.effective[self.current_index].backend
    }

    #[cfg(test)]
    fn sdk(&self) -> Sdk {
        match self.backend() {
            PromptBackend::Sdk(sdk) => *sdk,
            PromptBackend::Command(_) => panic!("expected SDK"),
        }
    }

    /// The availability-driven `(from, to)` replacement made at construction, if
    /// any. Yielded once, for the caller to report.
    pub(crate) fn take_startup_switch(&mut self) -> Option<(String, String)> {
        self.startup_switch.take()
    }

    pub(crate) fn startup_reason(&self) -> Option<&Unavailable> {
        self.startup_reason.as_ref()
    }

    /// Whether the run must stop rather than reuse an unavailable model.
    #[must_use]
    pub(crate) fn startup_blocked(&self) -> bool {
        self.startup_blocked
    }

    pub(crate) fn set_permission_rejections(&mut self, rejections: PermissionRejections) {
        self.permission_rejections = rejections;
    }

    /// Decide what to do after a failed turn. `streamed` reports whether the
    /// turn already pushed assistant text to the user's output sink. Returns
    /// both the action and its existing retry class for telemetry.
    ///
    /// A [`RetryClass::ClientError`] only ever switches models: the provider
    /// refused this request, so re-sending it unchanged would fail the same
    /// way, and with no usable candidate the original error surfaces. It is
    /// also the one class that leaves no cooldown on the model it abandons.
    /// A [`RetryClass::ModelMissing`] switches the same way but does cool the
    /// model down: the provider has no such model, so every later turn — and
    /// every later step retrying through `if.fail.retry` — must stop choosing
    /// it instead of burning a request on the same 4xx.
    /// Every other class — including the [`RetryClass::Network`] an HTTP 408
    /// arrives as — switches first too, but falls back to a same-model backoff
    /// when no candidate is usable, the turn already streamed visible text, or
    /// `--rate-limit-retries 0` disabled retrying, and cools the model it
    /// switched away from down.
    pub(crate) fn next_with_class(
        &mut self,
        failure: Failure<'_>,
        streamed: bool,
    ) -> (RetryAction, Option<RetryClass>) {
        match failure {
            Failure::Unstarted(_) => {
                self.unusable
                    .insert(self.current_index, "unusable: backend did not start");
            }
            Failure::Unusable(_) => {
                self.unusable
                    .insert(self.current_index, "unusable model reference");
            }
            _ => {}
        }
        let Some(class) = self.classify(failure) else {
            return (RetryAction::GiveUp, None);
        };
        let message = failure.message();
        // A Devin worker records each typed prompt limit at receipt, before
        // teardown. Settlement must not move that hit's deadline.
        let record_cooldown = !matches!(
            (self.backend(), failure),
            (
                PromptBackend::Sdk(Sdk::Devin),
                Failure::PromptLimited(_) | Failure::EffectFreeLimit(_)
            )
        );

        let refused = matches!(
            failure,
            Failure::PromptLimited(_) | Failure::EffectFreeLimit(_)
        );
        // The shared rules decide every policy-driven failure.
        if !refused && let Some(policy) = self.policy.clone() {
            let failed = FailedAttempt {
                class,
                message,
                attempts: self.attempts,
                max_retries: self.max_retries,
                switching_blocked: !self.switch_after_failure || streamed,
                base_delay_ms: policy.config.base_delay_ms,
                max_delay_ms: policy.config.max_delay_ms,
            };
            let action = match next_action(&failed, || self.switch(class, message, record_cooldown))
            {
                NextAction::Switch(action) => action,
                NextAction::Backoff(delay) => self.backoff(delay, class),
                // Nothing was sent to an unusable reference: no cooldown.
                NextAction::GiveUp if class == RetryClass::ModelUnusable => RetryAction::GiveUp,
                NextAction::GiveUp => self.give_up(class, record_cooldown),
            };
            return (action, Some(class));
        }

        // What is left: a Devin refusal, and the policy-less legacy retry.
        if self.max_retries > 0
            && self.switch_after_failure
            && !streamed
            && let Some(action) = self.switch(class, message, record_cooldown)
        {
            return (action, Some(class));
        }

        // The refused prompt was already sent: re-sending it to the same model
        // is not part of the opt-in, so without a next candidate it stops here.
        if matches!(failure, Failure::PromptLimited(_)) {
            return (self.give_up(class, record_cooldown), Some(class));
        }

        if matches!(failure, Failure::EffectFreeLimit(_)) {
            if record_cooldown {
                self.cool_down(class);
            }
            let action = if !streamed
                && self.attempts < self.max_retries
                && let Some(delay) = self.effect_free_delay(message)
            {
                // A skipped candidate may leave cooldown or its time window
                // while we wait. Recheck only the entries after this model.
                self.next_index = self.current_index + 1;
                self.backoff(delay, class)
            } else {
                RetryAction::GiveUp
            };
            return (action, Some(class));
        }

        if self.attempts < self.max_retries {
            let delay = crate::step::command::calculate_backoff(self.attempts + 1);
            return (self.backoff(delay, class), Some(class));
        }

        (self.give_up(class, record_cooldown), Some(class))
    }

    fn backoff(&mut self, delay: Duration, class: RetryClass) -> RetryAction {
        self.attempts += 1;
        self.total += 1;
        RetryAction::Backoff {
            delay,
            class,
            attempt: self.total,
            of: self.of(),
        }
    }

    /// Stop retrying, cooling the current model down when `class` calls for it.
    fn give_up(&self, class: RetryClass, record_cooldown: bool) -> RetryAction {
        if record_cooldown {
            self.cool_down(class);
        }
        RetryAction::GiveUp
    }

    pub(crate) fn cooldown_applies(&self, class: RetryClass, model: Option<&str>) -> bool {
        self.policy.is_some() && class.cools_down() && model.is_some_and(|model| !model.is_empty())
    }

    /// Record a shared cooldown even when replay is blocked by the caller.
    pub(crate) fn cool_down(&self, class: RetryClass) -> bool {
        self.cool_candidate(self.backend(), self.model(), class)
    }

    fn cool_candidate(
        &self,
        backend: &PromptBackend,
        model: Option<&str>,
        class: RetryClass,
    ) -> bool {
        if let Some(model) = model.filter(|model| self.cooldown_applies(class, Some(model))) {
            RetryPolicy::start_backend_cooldown(backend, model);
            return true;
        }
        false
    }

    /// List every effective candidate's reason if none are currently usable.
    pub(crate) fn exhaustion_detail(&self) -> Option<String> {
        let now = unix_seconds();
        let mut details = String::new();
        let mut rejected = self.permission_rejections.iter().peekable();
        let mut position = 0;
        let write_model = |details: &mut String, candidate: &ModelCandidate| {
            if !details.is_empty() {
                details.push_str(", ");
            }
            write!(
                details,
                "{} '{}' (",
                candidate.backend.label(),
                candidate.model.as_deref().unwrap_or("backend default"),
            )
            .ok()
        };
        for (index, candidate) in self.effective.iter().enumerate() {
            while rejected
                .peek()
                .is_some_and(|(original, _, _)| *original <= position)
            {
                let (_, candidate, reason) = rejected.next()?;
                write_model(&mut details, candidate)?;
                write!(details, "{reason})").ok()?;
                position += 1;
            }
            let model = candidate.model.as_deref();
            let window = model.and_then(|model| {
                self.availability
                    .disabled_by(&candidate.backend, model, now)
            });
            write_model(&mut details, candidate)?;
            if let Some(window) = window {
                write!(details, "disabled during `{window}`)").ok()?;
            } else if let Some(reason) = self.unusable.get(&index) {
                write!(details, "{reason})").ok()?;
            } else {
                let remaining = model
                    .filter(|_| index > 0 || self.primary_checks_cooldown)
                    .and_then(|model| {
                        RetryPolicy::backend_cooldown_remaining(&candidate.backend, model)
                    })?;
                write!(
                    details,
                    "cooling down ({}s remaining))",
                    remaining
                        .as_secs()
                        .saturating_add(u64::from(remaining.subsec_nanos() > 0))
                )
                .ok()?;
            }
            position += 1;
        }
        for (_, candidate, reason) in rejected {
            write_model(&mut details, candidate)?;
            write!(details, "{reason})").ok()?;
        }
        Some(details)
    }

    /// Why an already-proved or legacy refusal stopped rather than replaying.
    pub(crate) fn limit_stop_reason(&self, failure: Failure<'_>) -> &'static str {
        match failure {
            Failure::PromptLimited(_) => "no permitted fallback for an unproven refusal",
            Failure::EffectFreeLimit(_) if self.attempts >= self.max_retries => {
                "retry budget exhausted"
            }
            Failure::EffectFreeLimit(message) if parse_usage_reset(message).is_none() => {
                "no usable reset hint"
            }
            Failure::EffectFreeLimit(_) => "reset exceeds maximum delay",
            _ => "no permitted retry",
        }
    }

    fn effect_free_delay(&self, message: &str) -> Option<Duration> {
        let delay = parse_usage_reset(message)?;
        let max_delay_ms = self.policy.as_ref().map_or_else(
            || RetryConfig::default().max_delay_ms,
            |policy| policy.config.max_delay_ms,
        );
        (delay <= Duration::from_millis(max_delay_ms)).then_some(delay)
    }

    /// Whether the workflow opted into re-sending a Devin prompt refused for a
    /// usage limit to the next candidate (`retry.devin_prompt_limit_resend`).
    pub(crate) fn resends_after_prompt_limit(&self) -> bool {
        self.policy
            .as_deref()
            .is_some_and(|policy| policy.config.devin_prompt_limit_resend)
    }

    /// Classify a failure without applying the retry decision, for the
    /// streamed-output barrier which must never re-run a turn.
    pub(crate) fn classify_failure(&self, failure: Failure<'_>) -> Option<RetryClass> {
        self.classify(failure)
    }

    /// Retryable class of `failure`: without a policy only a backend-reported
    /// limit qualifies, which is what cruise retried before the fallback engine
    /// existed.
    fn classify(&self, failure: Failure<'_>) -> Option<RetryClass> {
        match failure {
            // The backend tagged this as a limit; context/output exhaustion
            // must not inherit the retryable default. Otherwise classify the
            // provider wording so overloaded errors retain their server label.
            Failure::EffectFreeLimit(_) => Some(RetryClass::RateLimit),
            Failure::PromptLimited(_) | Failure::Limited(_)
                if matches!(self.backend(), PromptBackend::Sdk(Sdk::Devin)) =>
            {
                Some(RetryClass::RateLimit)
            }
            Failure::Limited(message) | Failure::PromptLimited(message) => {
                classify_limited_message(message)
            }
            Failure::Failed(message) => self
                .policy
                .as_deref()
                .and_then(|_| classify_retryable(message)),
            Failure::Unusable(_) => self.policy.as_deref().map(|_| RetryClass::ModelUnusable),
            Failure::Unstarted(_) => self
                .policy
                .as_deref()
                .map(|_| RetryClass::LaunchUnavailable),
        }
    }

    /// Move to the next usable chain entry, cooling down the model left behind
    /// — except after a [`RetryClass::ClientError`] (see
    /// [`FallbackEngine::next_with_class`]).
    fn switch(
        &mut self,
        class: RetryClass,
        message: &str,
        record_cooldown: bool,
    ) -> Option<RetryAction> {
        let previous = self.current_index;
        if !self.select_candidate() {
            return None;
        }
        let previous = &self.effective[previous];
        if record_cooldown {
            self.cool_candidate(&previous.backend, previous.model.as_deref(), class);
        }
        let from = previous.model.clone();
        let to = self.model()?.to_owned();
        self.attempts = 0;
        self.total += 1;
        Some(RetryAction::Switch {
            from,
            to,
            detail: failure_detail(class, message),
            attempt: self.total,
            of: self.of(),
        })
    }

    /// Next chain entry that is neither disabled nor cooling down.
    fn select_candidate(&mut self) -> bool {
        while let Some(candidate) = self.effective.get(self.next_index) {
            let index = self.next_index;
            self.next_index += 1;
            let Some(model) = candidate.model.as_deref() else {
                continue;
            };
            if !RetryPolicy::is_backend_cooling(&candidate.backend, model)
                && self
                    .availability
                    .disabled_by(&candidate.backend, model, unix_seconds())
                    .is_none()
            {
                self.current_index = index;
                return true;
            }
        }
        false
    }

    /// Notice denominator: the run's retry budget, never below the retries
    /// already spent (an unusable model reference switches without spending
    /// any).
    fn of(&self) -> usize {
        self.budget.max(self.total)
    }
}

fn unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_selection::{ModelCandidate, Sdk};
    use jcode_fallback::is_limit_message;

    #[test]
    fn disabled_window_startup_reason_and_policy_independence() {
        let spec: crate::config::ModelSpec = serde_json::from_value(serde_json::json!([
            {"model": "test-retry-window/primary:high", "disabled_during": ["00:00-24:00"]},
            "test-retry-window/spare"
        ]))
        .unwrap_or_else(|error| panic!("schedule fixture: {error}"));
        let availability = crate::model_selection::availability(Some(&spec), Sdk::Jcode)
            .unwrap_or_else(|error| panic!("schedule availability: {error}"));
        let candidates = crate::model_selection::resolve_candidates(Some(&spec), Sdk::Jcode);
        let mut engine = FallbackEngine::new_candidates(
            availability.clone(),
            Some(Arc::new(RetryPolicy::new(policy(&[])))),
            Sdk::Jcode,
            Sdk::Jcode,
            candidates[0].model.as_deref(),
            &candidates[1..],
            0,
        );
        assert!(
            matches!(engine.startup_reason(), Some(Unavailable::TimeWindow(raw)) if raw == "00:00-24:00")
        );
        assert_eq!(
            engine.take_startup_switch(),
            Some((
                "test-retry-window/primary:high".to_owned(),
                "test-retry-window/spare".to_owned()
            ))
        );
        assert!(!engine.startup_blocked());
        assert!(!RetryPolicy::is_cooling(
            ModelReferenceFormat::LegacyEffort,
            "test-retry-window/primary"
        ));
        let engine = FallbackEngine::new_candidates(
            availability,
            None,
            Sdk::Jcode,
            Sdk::Jcode,
            candidates[0].model.as_deref(),
            &[],
            0,
        );
        assert!(engine.startup_blocked());
        assert!(matches!(
            engine.startup_reason(),
            Some(Unavailable::TimeWindow(_))
        ));
    }

    #[test]
    fn explicit_chain_lookup_precedence_includes_present_empty_entries() {
        let mut config = policy(&[
            ("provider/main:high", &[]),
            ("provider/main", &["base"]),
            ("provider/*", &["wildcard"]),
            ("default", &["default"]),
        ]);
        let format = ModelReferenceFormat::LegacyEffort;
        for (key, expected) in [
            ("provider/main:high", Vec::<String>::new()),
            ("provider/main", vec!["base".into()]),
            ("provider/*", vec!["wildcard".into()]),
            ("default", vec!["default".into()]),
        ] {
            assert_eq!(
                explicit_chain(format, &config, Some("provider/main:high")),
                Some(&expected)
            );
            config.fallback_chains.remove(key);
        }
        assert_eq!(
            explicit_chain(format, &config, Some("provider/main:high")),
            None
        );
        config
            .fallback_chains
            .insert("default".into(), vec!["next/*".into()]);
        assert!(explicit_chain(format, &config, None).is_some());
        assert!(chain_for(format, &config, None).is_empty());
    }

    #[test]
    fn cooldown_identity_survives_effort_changes() {
        let policy = Some(Arc::new(RetryPolicy::new(policy(&[]))));
        let mut first = FallbackEngine::new_candidates(
            ModelAvailability::default(),
            policy.clone(),
            Sdk::Jcode,
            Sdk::Jcode,
            Some("cooldown/model:high"),
            &[],
            1,
        );
        assert_eq!(
            first
                .next_with_class(Failure::Failed("404 model not found"), false)
                .0,
            RetryAction::GiveUp
        );
        let later = FallbackEngine::new_candidates(
            ModelAvailability::default(),
            policy,
            Sdk::Jcode,
            Sdk::Jcode,
            Some("cooldown/model:low"),
            &[],
            1,
        );
        assert!(later.startup_blocked());
    }

    #[test]
    fn implicit_chains_are_call_local_and_explicit_matches_override_every_tail() {
        let primary = "test-model-scopes/primary:high";
        let exec = [ModelCandidate {
            backend: Sdk::Jcode.into(),
            model: Some("exec-tail".to_owned()),
        }];
        let plan = [ModelCandidate {
            backend: Sdk::Jcode.into(),
            model: Some("plan-tail".to_owned()),
        }];
        let default = Some(Arc::new(RetryPolicy::new(policy(&[]))));
        for (tail, expected_model) in [(&exec, "exec-tail"), (&plan, "plan-tail")] {
            let mut engine = FallbackEngine::new_candidates(
                ModelAvailability::default(),
                default.clone(),
                Sdk::Jcode,
                Sdk::Jcode,
                Some(primary),
                tail,
                1,
            );
            assert!(matches!(
                engine
                    .next_with_class(Failure::Failed("HTTP 400 bad request"), false)
                    .0,
                RetryAction::Switch { .. }
            ));
            assert_eq!(
                (engine.sdk(), engine.model()),
                (Sdk::Jcode, Some(expected_model))
            );
        }
        for key in [
            primary,
            "test-model-scopes/primary",
            "test-model-scopes/*",
            DEFAULT_CHAIN_KEY,
        ] {
            let explicit = Some(Arc::new(RetryPolicy::new(policy(&[(
                key,
                &["explicit-tail"],
            )]))));
            let mut engine = FallbackEngine::new_candidates(
                ModelAvailability::default(),
                explicit,
                Sdk::Jcode,
                Sdk::Jcode,
                Some(primary),
                &exec,
                1,
            );
            assert!(matches!(
                engine
                    .next_with_class(Failure::Failed("HTTP 400 bad request"), false)
                    .0,
                RetryAction::Switch { .. }
            ));
            assert_eq!(
                (engine.sdk(), engine.model()),
                (Sdk::Jcode, Some("explicit-tail"))
            );
        }
    }

    fn policy(chains: &[(&str, &[&str])]) -> RetryConfig {
        RetryConfig {
            devin_prompt_limit_resend: false,
            base_delay_ms: 500,
            max_delay_ms: 300_000,
            model_fallback: true,
            fallback_chains: chains
                .iter()
                .map(|(key, entries)| {
                    (
                        (*key).to_string(),
                        entries.iter().map(|e| (*e).to_string()).collect(),
                    )
                })
                .collect(),
        }
    }

    #[tokio::test]
    async fn active_policy_isolated_between_concurrent_run_scopes() {
        let first = policy_for_config(Some(policy(&[(
            "test-scope/first",
            &["test-scope/first-fallback"],
        )])))
        .unwrap_or_else(|| panic!("policy should exist"));
        let second = policy_for_config(Some(policy(&[(
            "test-scope/second",
            &["test-scope/second-fallback"],
        )])))
        .unwrap_or_else(|| panic!("policy should exist"));
        let gate = Arc::new(tokio::sync::Barrier::new(2));

        let first_seen = {
            let gate = Arc::clone(&gate);
            let first = Arc::clone(&first);
            with_active_policy(Some(first), async move {
                gate.wait().await;
                tokio::task::yield_now().await;
                active_policy()
            })
        };
        let second_seen = {
            let gate = Arc::clone(&gate);
            let second = Arc::clone(&second);
            with_active_policy(Some(second), async move {
                gate.wait().await;
                tokio::task::yield_now().await;
                active_policy()
            })
        };
        let (first_seen, second_seen) = tokio::join!(first_seen, second_seen);

        assert!(Arc::ptr_eq(
            &first,
            &first_seen.unwrap_or_else(|| panic!("first policy missing"))
        ));
        assert!(Arc::ptr_eq(
            &second,
            &second_seen.unwrap_or_else(|| panic!("second policy missing"))
        ));
    }

    fn engine(config: RetryConfig, model: &str, max_retries: usize) -> FallbackEngine {
        FallbackEngine::new(
            Some(Arc::new(RetryPolicy::new(config))),
            Some(model),
            max_retries,
        )
    }

    // --- classify_retryable ---------------------------------------------------

    #[test]
    fn context_and_output_exhaustion_limits_are_not_retried_as_rate_limits() {
        for message in [
            "Context limit exceeded after 3 compaction retries",
            "The provider stopped with max_tokens after automatic continuation attempts were exhausted. Output may be incomplete.",
            "The provider stopped with length after automatic continuation attempts were exhausted. Output may be incomplete.",
            "max_output_tokens exhausted",
        ] {
            assert!(!is_limit_message(message), "expected non-limit: {message}");
            assert_eq!(classify_retryable(message), None, "for {message}");
            let mut engine = engine(policy(&[]), "test-limit-exhaustion/model", 1);
            assert_eq!(
                engine.next_with_class(Failure::Limited(message), false).0,
                RetryAction::GiveUp,
                "for {message}"
            );
        }

        let mut engine = engine(policy(&[]), "test-genuine-rate-limit/model", 1);
        assert!(matches!(
            engine
                .next_with_class(Failure::Limited("HTTP 429 Too Many Requests"), false)
                .0,
            RetryAction::Backoff {
                class: RetryClass::RateLimit,
                ..
            }
        ));
    }

    // --- backoff / hints ------------------------------------------------------

    #[test]
    fn retry_after_hint_beats_the_computed_backoff() {
        let mut config = policy(&[]);
        config.base_delay_ms = 500;
        let mut engine = engine(config, "test-hint/model", 1);
        assert_eq!(
            engine
                .next_with_class(Failure::Limited("429; retry-after: 30"), false)
                .0,
            RetryAction::Backoff {
                delay: Duration::from_secs(30),
                class: RetryClass::RateLimit,
                attempt: 1,
                of: 1,
            }
        );
    }

    #[test]
    fn retry_after_hint_above_max_delay_ms_is_refused() {
        let mut config = policy(&[]);
        config.max_delay_ms = 5_000;
        let mut engine = engine(config, "test-hint2/model", 3);
        assert_eq!(
            engine
                .next_with_class(Failure::Limited("429; retry-after: 30"), false)
                .0,
            RetryAction::GiveUp
        );
    }

    // --- chain selection ------------------------------------------------------

    #[test]
    fn retry_chain_selection_prefers_the_most_specific_key() {
        let config = policy(&[
            ("default", &["fallback/default-model"]),
            ("anthropic/*", &["fallback/by-provider"]),
            ("anthropic/opus", &["fallback/by-model"]),
        ]);
        let chain = chain_for(
            ModelReferenceFormat::LegacyEffort,
            &config,
            Some("anthropic/opus"),
        );
        assert_eq!(chain, ["fallback/by-model"]);
        let chain = chain_for(
            ModelReferenceFormat::LegacyEffort,
            &config,
            Some("anthropic/haiku"),
        );
        assert_eq!(chain, ["fallback/by-provider"]);
        let chain = chain_for(
            ModelReferenceFormat::LegacyEffort,
            &config,
            Some("openai/gpt-5.5"),
        );
        assert_eq!(chain, ["fallback/default-model"]);
        let chain = chain_for(ModelReferenceFormat::LegacyEffort, &config, None);
        assert_eq!(chain, ["fallback/default-model"]);
    }

    #[test]
    fn retry_chain_wildcard_entry_keeps_the_model_and_effort() {
        let config = policy(&[("default", &["openrouter/*"])]);
        let chain = chain_for(
            ModelReferenceFormat::LegacyEffort,
            &config,
            Some("anthropic/claude-opus-4-6:high"),
        );
        assert_eq!(chain, ["openrouter/claude-opus-4-6:high"]);
    }

    #[test]
    fn retry_chain_drops_same_model_effort_variants() {
        let config = policy(&[(
            "test-effort/primary",
            &["test-effort/primary:low", "test-effort/spare"],
        )]);
        let chain = chain_for(
            ModelReferenceFormat::LegacyEffort,
            &config,
            Some("test-effort/primary:high"),
        );
        assert_eq!(chain, ["test-effort/spare"]);
    }

    // --- engine ---------------------------------------------------------------

    #[test]
    fn retry_rate_limit_switches_immediately_and_cools_the_model_down() {
        let config = policy(&[(
            "test-a/model-429",
            &["test-b/model-429", "test-c/model-429"],
        )]);
        let mut engine = engine(config, "test-a/model-429", 1);
        assert_eq!(engine.model(), Some("test-a/model-429"));

        // No same-model Backoff first: the first 429 moves to the spare.
        let (action, class) = engine.next_with_class(Failure::Limited("HTTP status 429"), false);
        assert_eq!(class, Some(RetryClass::RateLimit));
        assert!(
            matches!(
                &action,
                RetryAction::Switch { from, to, attempt: 1, .. }
                    if from.as_deref() == Some("test-a/model-429") && to == "test-b/model-429"
            ),
            "unexpected action: {action:?}"
        );
        assert_eq!(engine.model(), Some("test-b/model-429"));
        assert_eq!(engine.attempts, 0, "the new model gets a fresh budget");
        assert!(RetryPolicy::is_cooling(
            ModelReferenceFormat::LegacyEffort,
            "test-a/model-429"
        ));
    }

    #[test]
    fn prompt_limit_switches_but_never_backs_off_on_the_same_model() {
        let config = policy(&[("test-pl/primary", &["test-pl/spare"])]);
        let mut chained = engine(config, "test-pl/primary", 3);
        let limit = Failure::PromptLimited("Reached free model rate limit");
        let (action, class) = chained.next_with_class(limit, false);
        assert_eq!(class, Some(RetryClass::RateLimit));
        assert!(
            matches!(&action, RetryAction::Switch { to, .. } if to == "test-pl/spare"),
            "unexpected action: {action:?}"
        );
        // The chain is exhausted: a same-model resend is never offered.
        assert_eq!(chained.next_with_class(limit, false).0, RetryAction::GiveUp);

        let mut config = policy(&[("test-pl-off/primary", &["test-pl-off/spare"])]);
        config.model_fallback = false;
        let mut disabled = engine(config, "test-pl-off/primary", 3);
        assert_eq!(
            disabled.next_with_class(limit, false).0,
            RetryAction::GiveUp
        );
    }

    #[test]
    fn devin_minute_reset_backoff_uses_full_duration() {
        let mut engine = FallbackEngine::from_candidates(
            ModelAvailability::default(),
            Some(Arc::new(RetryPolicy::new(crate::config::RetryConfig {
                max_delay_ms: 120_000,
                ..Default::default()
            }))),
            Sdk::Devin.into(),
            &[ModelCandidate {
                backend: Sdk::Devin.into(),
                model: Some("test-devin-minute-reset".into()),
            }],
            1,
            false,
        );
        let (action, _) = engine.next_with_class(
            Failure::EffectFreeLimit(
                "Reached free model rate limit. Your limit will reset in 2 minutes.",
            ),
            false,
        );
        let RetryAction::Backoff { delay, .. } = action else {
            panic!("unexpected action: {action:?}");
        };
        assert_eq!(delay, Duration::from_secs(120));
    }

    #[test]
    fn retry_rate_limit_with_long_retry_after_switches_without_a_delay() {
        let config = policy(&[("test-ra/primary", &["test-ra/spare"])]);
        let mut engine = engine(config, "test-ra/primary", 3);
        let (action, _) = engine.next_with_class(Failure::Limited("429; retry-after: 60"), false);
        assert!(
            matches!(&action, RetryAction::Switch { to, .. } if to == "test-ra/spare"),
            "unexpected action: {action:?}"
        );
    }

    #[test]
    fn retry_rate_limit_chain_advances_past_each_limited_model() {
        let config = policy(&[("test-chain/a", &["test-chain/b", "test-chain/c"])]);
        let mut engine = engine(config, "test-chain/a", 1);
        for expected in ["test-chain/b", "test-chain/c"] {
            let (action, _) = engine.next_with_class(Failure::Limited("429"), false);
            assert!(
                matches!(&action, RetryAction::Switch { to, .. } if to == expected),
                "unexpected action: {action:?}"
            );
        }
        // Terminal model: the old same-model budget, then the failure.
        assert!(matches!(
            engine.next_with_class(Failure::Limited("429"), false).0,
            RetryAction::Backoff { .. }
        ));
        assert_eq!(
            engine.next_with_class(Failure::Limited("429"), false).0,
            RetryAction::GiveUp
        );
        assert_eq!(engine.model(), Some("test-chain/c"));
    }

    #[test]
    fn retry_rate_limit_skips_cooling_candidates() {
        RetryPolicy::start_cooldown(ModelReferenceFormat::LegacyEffort, "test-skip/cooling");
        let config = policy(&[(
            "test-skip/primary",
            &["test-skip/cooling", "test-skip/open"],
        )]);
        let mut engine = engine(config, "test-skip/primary", 2);
        let (action, _) = engine.next_with_class(Failure::Limited("429"), false);
        assert!(
            matches!(&action, RetryAction::Switch { to, .. } if to == "test-skip/open"),
            "unexpected action: {action:?}"
        );
    }

    #[test]
    fn retry_rate_limit_keeps_retry_after_backoff_when_no_candidate_is_usable() {
        RetryPolicy::start_cooldown(ModelReferenceFormat::LegacyEffort, "test-skip2/cooling");
        let config = policy(&[("test-skip2/primary", &["test-skip2/cooling"])]);
        let mut engine = engine(config, "test-skip2/primary", 2);
        let (action, _) = engine.next_with_class(Failure::Limited("429; retry-after: 60"), false);
        assert!(
            matches!(
                action,
                RetryAction::Backoff { delay, class: RetryClass::RateLimit, attempt: 1, .. }
                    if delay == Duration::from_secs(60)
            ),
            "unexpected action: {action:?}"
        );
        assert_eq!(engine.model(), Some("test-skip2/primary"));
    }

    #[test]
    fn retry_exhausting_the_chain_backs_off_then_fails() {
        let config = policy(&[("test-d/primary", &["test-d/spare"])]);
        let mut engine = engine(config, "test-d/primary", 1);

        assert!(matches!(
            engine.next_with_class(Failure::Limited("429"), false).0,
            RetryAction::Switch { .. }
        ));
        // Chain exhausted: the spare backs off within its own budget, then the
        // failure surfaces.
        assert!(matches!(
            engine.next_with_class(Failure::Limited("429"), false).0,
            RetryAction::Backoff { .. }
        ));
        assert_eq!(
            engine.next_with_class(Failure::Limited("429"), false).0,
            RetryAction::GiveUp
        );
    }

    #[test]
    fn retry_budget_of_zero_never_switches_models() {
        // `--rate-limit-retries 0` disables retrying: a fallback chain must not
        // become a second retry count (PROHIBITED §7).
        let config = policy(&[("test-z/primary", &["test-z/spare"])]);
        let mut engine = engine(config, "test-z/primary", 0);
        assert_eq!(
            engine.next_with_class(Failure::Limited("429"), false).0,
            RetryAction::GiveUp
        );
        assert_eq!(engine.model(), Some("test-z/primary"));
    }

    #[test]
    fn retry_without_a_policy_keeps_the_legacy_same_model_backoff() {
        let mut engine = FallbackEngine::new(None, Some("test-e/only"), 2);

        // Non-limit failures stayed permanent before the fallback engine.
        assert_eq!(
            engine
                .next_with_class(Failure::Failed("HTTP 503 service unavailable"), false)
                .0,
            RetryAction::GiveUp
        );
        // Limits retry on the command backend's 2s-doubling backoff, on the
        // same model, even after visible output.
        assert_eq!(
            engine.next_with_class(Failure::Limited("429"), true).0,
            RetryAction::Backoff {
                delay: crate::step::command::calculate_backoff(1),
                class: RetryClass::RateLimit,
                attempt: 1,
                of: 2,
            }
        );
        assert_eq!(
            engine.next_with_class(Failure::Limited("429"), true).0,
            RetryAction::Backoff {
                delay: crate::step::command::calculate_backoff(2),
                class: RetryClass::RateLimit,
                attempt: 2,
                of: 2,
            }
        );
        assert_eq!(
            engine.next_with_class(Failure::Limited("429"), true).0,
            RetryAction::GiveUp
        );
        assert_eq!(engine.model(), Some("test-e/only"), "no model switching");
    }

    #[test]
    fn retry_after_visible_text_backs_off_but_never_switches_model() {
        let config = policy(&[("test-f/primary", &["test-f/spare"])]);
        let mut engine = engine(config, "test-f/primary", 1);

        // Same-model backoff is what cruise always did, policy or not.
        assert!(matches!(
            engine.next_with_class(Failure::Limited("429"), true).0,
            RetryAction::Backoff { .. }
        ));
        // Replaying streamed text on another model is not.
        assert_eq!(
            engine.next_with_class(Failure::Limited("429"), true).0,
            RetryAction::GiveUp
        );
        assert_eq!(engine.model(), Some("test-f/primary"));
    }

    #[test]
    fn retry_server_error_switches_immediately_without_retrying_the_primary() {
        let config = policy(&[("test-server/primary", &["test-server/fallback"])]);
        let mut engine = engine(config, "test-server/primary", 3);

        assert_eq!(
            engine
                .next_with_class(Failure::Failed("HTTP status 503"), false)
                .0,
            RetryAction::Switch {
                from: Some("test-server/primary".to_string()),
                to: "test-server/fallback".to_string(),
                detail: "503".to_string(),
                attempt: 1,
                of: 7,
            }
        );
        assert_eq!(engine.model(), Some("test-server/fallback"));
    }

    #[test]
    fn retry_client_error_switches_immediately_and_never_resends_the_same_model() {
        let config = policy(&[("test-client/primary", &["test-client/fallback"])]);
        let mut engine = engine(config, "test-client/primary", 3);

        // Given a 4xx, the next chain entry takes over at once.
        assert_eq!(
            engine
                .next_with_class(
                    Failure::Failed("API Error: 400 invalid_request: context length exceeded"),
                    false
                )
                .0,
            RetryAction::Switch {
                from: Some("test-client/primary".to_string()),
                to: "test-client/fallback".to_string(),
                detail: "400".to_string(),
                attempt: 1,
                of: 7,
            }
        );
        assert_eq!(engine.model(), Some("test-client/fallback"));

        // Then, with the chain exhausted, the error surfaces instead of the
        // fallback re-sending a request the provider already refused.
        assert_eq!(
            engine
                .next_with_class(Failure::Failed("API Error: 400 invalid_request"), false)
                .0,
            RetryAction::GiveUp
        );
        assert_eq!(engine.model(), Some("test-client/fallback"));
    }

    #[test]
    fn retry_client_error_after_visible_text_fails_without_switching() {
        let config = policy(&[(
            "test-client-streamed/primary",
            &["test-client-streamed/spare"],
        )]);
        let mut streamed = engine(config.clone(), "test-client-streamed/primary", 3);

        assert_eq!(
            streamed
                .next_with_class(Failure::Failed("HTTP 413 payload too large"), true)
                .0,
            RetryAction::GiveUp
        );
        assert_eq!(streamed.model(), Some("test-client-streamed/primary"));

        // And the model the run gave up on stays usable: the request was
        // refused, so there is nothing to cool down. Observed directly,
        // because "a later engine still starts on the primary" also holds
        // when the primary *and* every candidate are cooling.
        assert!(!RetryPolicy::is_cooling(
            ModelReferenceFormat::LegacyEffort,
            "test-client-streamed/primary"
        ));
        let mut later = engine(config, "test-client-streamed/primary", 3);
        assert_eq!(later.model(), Some("test-client-streamed/primary"));
        assert!(!later.startup_blocked());
        assert_eq!(later.take_startup_switch(), None);
    }

    #[test]
    fn retry_model_missing_switches_and_cools_the_model_down() {
        let config = policy(&[("test-missing/primary", &["test-missing/spare"])]);
        let mut first = engine(config.clone(), "test-missing/primary", 1);
        assert_eq!(
            first
                .next_with_class(Failure::Failed("HTTP 400 model_not_supported"), false)
                .0,
            RetryAction::Switch {
                from: Some("test-missing/primary".to_string()),
                to: "test-missing/spare".to_string(),
                detail: "400".to_string(),
                attempt: 1,
                of: 3,
            }
        );

        // Unlike a refused request, a model the provider does not have must
        // never be selected again: a later turn — a step retried through
        // `if.fail.retry`, say — starts on the spare instead of spending
        // another request on the identical 400.
        assert!(RetryPolicy::is_cooling(
            ModelReferenceFormat::LegacyEffort,
            "test-missing/primary"
        ));
        let mut later = engine(config, "test-missing/primary", 1);
        assert_eq!(later.model(), Some("test-missing/spare"));
        assert_eq!(
            later.take_startup_switch(),
            Some((
                "test-missing/primary".to_string(),
                "test-missing/spare".to_string()
            ))
        );
    }

    #[test]
    fn retry_model_missing_cools_the_model_down_even_when_it_cannot_switch() {
        // No candidate to switch to, and re-sending is pointless, so the error
        // surfaces at once — without spending a single same-model backoff.
        let solo = policy(&[("test-missing-solo/primary", &[])]);
        let mut solo = engine(solo, "test-missing-solo/primary", 3);
        assert_eq!(
            solo.next_with_class(Failure::Failed("404 model_not_found"), false)
                .0,
            RetryAction::GiveUp
        );
        assert_eq!(solo.model(), Some("test-missing-solo/primary"));
        assert!(RetryPolicy::is_cooling(
            ModelReferenceFormat::LegacyEffort,
            "test-missing-solo/primary"
        ));

        // Replaying text the user already saw on another model is never safe,
        // so a streamed turn gives up as well — yet the replay hazard belongs
        // to this turn and the missing model does not, so it cools down too.
        let config = policy(&[(
            "test-missing-streamed/primary",
            &["test-missing-streamed/spare"],
        )]);
        let mut streamed = engine(config, "test-missing-streamed/primary", 3);
        assert_eq!(
            streamed
                .next_with_class(Failure::Failed("HTTP 404 model_not_found"), true)
                .0,
            RetryAction::GiveUp
        );
        assert_eq!(streamed.model(), Some("test-missing-streamed/primary"));
        assert!(RetryPolicy::is_cooling(
            ModelReferenceFormat::LegacyEffort,
            "test-missing-streamed/primary"
        ));
    }

    #[test]
    fn retry_client_error_switch_leaves_the_abandoned_model_usable() {
        // Given a 4xx switch away from the primary,
        let config = policy(&[("test-cool4xx/primary", &["test-cool4xx/spare"])]);
        let mut first = engine(config.clone(), "test-cool4xx/primary", 1);
        assert!(matches!(
            first
                .next_with_class(Failure::Failed("HTTP 400 bad request"), false)
                .0,
            RetryAction::Switch { .. }
        ));

        // When a later turn resolves the same primary, it is not cooling: a
        // refused request says nothing about the model's health.
        assert!(!RetryPolicy::is_cooling(
            ModelReferenceFormat::LegacyEffort,
            "test-cool4xx/primary"
        ));
        let mut later = engine(config, "test-cool4xx/primary", 1);
        assert_eq!(later.model(), Some("test-cool4xx/primary"));
        assert!(!later.startup_blocked());
        assert_eq!(later.take_startup_switch(), None);
    }

    #[test]
    fn retry_client_error_with_a_zero_budget_gives_up_without_switching() {
        // `--rate-limit-retries 0` disables retrying, and a fallback chain
        // must not become a second retry count for 4xx either.
        let config = policy(&[("test-client-zero/primary", &["test-client-zero/spare"])]);
        let mut engine = engine(config, "test-client-zero/primary", 0);
        assert_eq!(
            engine
                .next_with_class(Failure::Failed("HTTP 400 bad request"), false)
                .0,
            RetryAction::GiveUp
        );
        assert_eq!(engine.model(), Some("test-client-zero/primary"));
    }

    #[test]
    fn retry_client_error_without_model_fallback_gives_up_instead_of_backing_off() {
        // With switching disabled a server error degrades to a same-model
        // backoff, but a 4xx must not: the same request returns the same
        // status however long the run waits.
        let mut config = policy(&[("test-client-nofb/primary", &["test-client-nofb/spare"])]);
        config.model_fallback = false;
        let mut engine = engine(config, "test-client-nofb/primary", 3);
        assert_eq!(
            engine
                .next_with_class(Failure::Failed("HTTP 400 bad request"), false)
                .0,
            RetryAction::GiveUp
        );
        assert_eq!(engine.model(), Some("test-client-nofb/primary"));
    }

    #[test]
    fn retry_request_timeout_takes_the_network_path() {
        // A 408 switches first, like any transport failure, and the notice
        // names the status rather than the class.
        let config = policy(&[("test-408/primary", &["test-408/spare"])]);
        let mut switching = engine(config, "test-408/primary", 3);
        assert_eq!(
            switching
                .next_with_class(
                    Failure::Failed("API Error: HTTP 408 request timeout"),
                    false
                )
                .0,
            RetryAction::Switch {
                from: Some("test-408/primary".to_string()),
                to: "test-408/spare".to_string(),
                detail: "408".to_string(),
                attempt: 1,
                of: 7,
            }
        );

        // With no candidate it re-sends to the same model, unlike a 4xx.
        let mut config = policy(&[]);
        config.model_fallback = false;
        let mut alone = engine(config, "test-408-alone/primary", 1);
        assert!(matches!(
            alone
                .next_with_class(
                    Failure::Failed("API Error: HTTP 408 request timeout"),
                    false
                )
                .0,
            RetryAction::Backoff {
                class: RetryClass::Network,
                attempt: 1,
                ..
            }
        ));
        assert_eq!(alone.model(), Some("test-408-alone/primary"));
    }

    #[test]
    fn retry_server_error_switch_cools_the_abandoned_model() {
        // Given a 5xx switch away from the primary,
        let config = policy(&[("test-cool5xx/primary", &["test-cool5xx/spare"])]);
        let mut first = engine(config.clone(), "test-cool5xx/primary", 1);
        assert!(matches!(
            first
                .next_with_class(Failure::Failed("HTTP status 503"), false)
                .0,
            RetryAction::Switch { .. }
        ));

        // When a later turn resolves the same primary, the unhealthy model is
        // still skipped for its cooldown.
        let mut later = engine(config, "test-cool5xx/primary", 1);
        assert_eq!(later.model(), Some("test-cool5xx/spare"));
        assert_eq!(
            later.take_startup_switch(),
            Some((
                "test-cool5xx/primary".to_string(),
                "test-cool5xx/spare".to_string()
            ))
        );
    }

    #[test]
    fn retry_client_error_without_a_policy_fails_the_run() {
        let mut engine = FallbackEngine::new(None, Some("test-client-none/only"), 3);

        assert_eq!(
            engine
                .next_with_class(Failure::Failed("HTTP 400 bad request"), false)
                .0,
            RetryAction::GiveUp
        );
        assert_eq!(engine.model(), Some("test-client-none/only"));
    }

    #[test]
    fn retry_server_error_backs_off_when_model_switching_is_unavailable() {
        let mut config = policy(&[]);
        config.model_fallback = false;
        let mut engine = engine(config, "test-server-no-switch/primary", 1);

        assert!(matches!(
            engine
                .next_with_class(Failure::Failed("HTTP status 503"), false)
                .0,
            RetryAction::Backoff {
                class: RetryClass::ServerError,
                attempt: 1,
                of: 1,
                ..
            }
        ));
        assert_eq!(
            engine
                .next_with_class(Failure::Failed("HTTP status 503"), false)
                .0,
            RetryAction::GiveUp
        );
    }

    #[test]
    fn retry_network_failure_switches_immediately_without_retrying_the_primary() {
        let config = policy(&[("test-network/primary", &["test-network/fallback"])]);
        let mut engine = engine(config, "test-network/primary", 3);

        assert_eq!(
            engine
                .next_with_class(Failure::Failed("connection reset by peer"), false)
                .0,
            RetryAction::Switch {
                from: Some("test-network/primary".to_string()),
                to: "test-network/fallback".to_string(),
                detail: "network error".to_string(),
                attempt: 1,
                of: 7,
            }
        );
        assert_eq!(engine.model(), Some("test-network/fallback"));
    }

    #[test]
    fn retry_switches_when_the_computed_delay_exceeds_max_delay_ms() {
        let mut config = policy(&[("test-g/only", &["test-g/spare"])]);
        config.base_delay_ms = 5_000;
        config.max_delay_ms = 1_000;
        let mut engine = engine(config, "test-g/only", 3);
        assert!(matches!(
            engine.next_with_class(Failure::Limited("429"), false).0,
            RetryAction::Switch { .. }
        ));
        // The spare cannot serve a usable delay either, and the chain is empty.
        assert_eq!(
            engine.next_with_class(Failure::Limited("429"), false).0,
            RetryAction::GiveUp
        );
    }

    #[test]
    fn retry_skips_a_model_that_is_still_cooling_down_and_reports_it() {
        let shared = Arc::new(RetryPolicy::new(policy(&[(
            "test-h/primary",
            &["test-h/spare"],
        )])));
        let mut first = FallbackEngine::new(Some(Arc::clone(&shared)), Some("test-h/primary"), 1);
        assert!(matches!(
            first.next_with_class(Failure::Limited("429"), false).0,
            RetryAction::Switch { .. }
        ));

        // The next turn of the same run starts on the spare, and says so.
        let mut second = FallbackEngine::new(Some(shared), Some("test-h/primary"), 1);
        assert_eq!(second.model(), Some("test-h/spare"));
        assert_eq!(
            second.take_startup_switch(),
            Some(("test-h/primary".to_string(), "test-h/spare".to_string()))
        );
        assert_eq!(second.take_startup_switch(), None, "reported once");
    }

    #[test]
    fn retry_cooldowns_are_shared_across_policies_in_one_process() {
        let config = policy(&[("test-j/primary", &["test-j/spare"])]);
        let mine = Arc::new(RetryPolicy::new(config.clone()));
        let mut engine = FallbackEngine::new(Some(mine), Some("test-j/primary"), 1);
        assert!(matches!(
            engine.next_with_class(Failure::Limited("429"), false).0,
            RetryAction::Switch { .. }
        ));

        // A later policy in the same process still skips the failed model.
        let theirs = Arc::new(RetryPolicy::new(config));
        let mut other = FallbackEngine::new(Some(theirs), Some("test-j/primary"), 1);
        assert_eq!(other.model(), Some("test-j/spare"));
        assert_eq!(
            other.take_startup_switch(),
            Some(("test-j/primary".to_string(), "test-j/spare".to_string()))
        );
    }

    #[test]
    fn retry_does_not_start_when_all_configured_models_are_cooling_down() {
        RetryPolicy::start_cooldown(ModelReferenceFormat::LegacyEffort, "test-blocked/primary");
        RetryPolicy::start_cooldown(ModelReferenceFormat::LegacyEffort, "test-blocked/spare");

        let config = policy(&[("test-blocked/primary", &["test-blocked/spare"])]);
        let engine = FallbackEngine::new(
            Some(Arc::new(RetryPolicy::new(config))),
            Some("test-blocked/primary"),
            1,
        );

        assert!(engine.startup_blocked());
    }

    #[test]
    fn retry_cooldown_ignores_the_effort_suffix() {
        // `:high` and `:low` are one model behind one quota.
        RetryPolicy::start_cooldown(ModelReferenceFormat::LegacyEffort, "test-k/primary:high");
        assert!(RetryPolicy::is_cooling(
            ModelReferenceFormat::LegacyEffort,
            "test-k/primary:low"
        ));
    }

    #[test]
    fn retry_model_fallback_disabled_never_switches() {
        let mut config = policy(&[("test-i/primary", &["test-i/spare"])]);
        config.model_fallback = false;
        let mut engine = engine(config, "test-i/primary", 1);
        assert!(matches!(
            engine.next_with_class(Failure::Limited("429"), false).0,
            RetryAction::Backoff { .. }
        ));
        assert_eq!(
            engine.next_with_class(Failure::Limited("429"), false).0,
            RetryAction::GiveUp
        );
        assert_eq!(engine.model(), Some("test-i/primary"));
    }

    #[test]
    fn retry_undispatchable_model_moves_to_the_next_candidate_without_budget() {
        let config = policy(&[("test-l/primary", &["test-l/spare"])]);
        let mut engine = engine(config, "test-l/primary", 0);
        assert_eq!(
            engine
                .next_with_class(
                    Failure::Unusable("invalid model reference 'test-l/primary'"),
                    false
                )
                .0,
            RetryAction::Switch {
                from: Some("test-l/primary".to_string()),
                to: "test-l/spare".to_string(),
                detail: "unusable model".to_string(),
                attempt: 1,
                of: 1,
            }
        );
        // No candidate left: the caller surfaces the backend's own error.
        assert_eq!(
            engine
                .next_with_class(Failure::Unusable("invalid model reference"), false)
                .0,
            RetryAction::GiveUp
        );
    }

    #[test]
    fn retry_undispatchable_model_without_a_policy_fails_the_run() {
        let mut engine = FallbackEngine::new(None, Some("test-m/primary"), 3);
        assert_eq!(
            engine
                .next_with_class(Failure::Unusable("invalid model reference"), false)
                .0,
            RetryAction::GiveUp
        );
    }

    fn sdk_candidate(model: &str) -> ModelCandidate {
        ModelCandidate {
            backend: Sdk::Jcode.into(),
            model: Some(model.to_owned()),
        }
    }

    fn command_candidate(model: &str) -> ModelCandidate {
        ModelCandidate {
            backend: PromptBackend::Command(Arc::from(vec!["cli".to_owned()])),
            model: Some(model.to_owned()),
        }
    }

    #[test]
    fn command_launch_unavailable_switches_to_same_named_sdk_only_with_budget() {
        let model = "test-launch/same-name";
        let candidates = [command_candidate(model), sdk_candidate(model)];
        for (max_retries, enabled) in [(0, true), (1, false), (1, true)] {
            let mut config = policy(&[]);
            config.model_fallback = enabled;
            let mut engine = FallbackEngine::from_candidates(
                ModelAvailability::default(),
                Some(Arc::new(RetryPolicy::new(config))),
                candidates[0].backend.clone(),
                &candidates,
                max_retries,
                true,
            );
            let (action, _) =
                engine.next_with_class(Failure::Unstarted("could not create child"), false);
            if max_retries > 0 && enabled {
                assert!(matches!(action, RetryAction::Switch { .. }));
                assert_eq!(engine.backend(), &candidates[1].backend);
                assert_eq!(engine.model(), Some(model));
            } else {
                assert_eq!(action, RetryAction::GiveUp);
                assert_eq!(engine.backend(), &candidates[0].backend);
            }
        }
    }

    #[test]
    fn validate_candidate_chain_rejects_explicit_chain_over_command_candidates() {
        let config = policy(&[("default", &["test-chain/spare"])]);
        let candidates = [
            sdk_candidate("test-chain/main"),
            command_candidate("test-chain/cli"),
        ];
        let Err(error) = validate_candidate_chain(Some(&config), &candidates) else {
            panic!("explicit chain must not override a command candidate");
        };
        assert!(
            matches!(error, crate::error::CruiseError::InvalidStepConfig(_)),
            "{error}"
        );
        assert!(
            error.to_string().contains("retry.fallback_chains"),
            "{error}"
        );
    }

    #[test]
    fn validate_candidate_chain_allows_explicit_chain_for_sdk_only_candidates() {
        let config = policy(&[("default", &["test-chain/spare"])]);
        validate_candidate_chain(
            Some(&config),
            &[
                sdk_candidate("test-chain/main"),
                sdk_candidate("test-chain/spare"),
            ],
        )
        .unwrap_or_else(|error| panic!("SDK-only chain must be accepted: {error}"));
    }

    #[test]
    fn validate_candidate_chain_allows_command_candidates_without_an_applicable_chain() {
        let config = policy(&[("test-chain-other/main", &["test-chain-other/spare"])]);
        validate_candidate_chain(Some(&config), &[command_candidate("test-chain/cli")])
            .unwrap_or_else(|error| panic!("command chain without explicit entry: {error}"));
    }
    #[test]
    fn strict_validation_rejects_chain_key_naming_only_command_candidates() {
        let policy = RetryPolicy::new(policy(&[("test-chain/*", &["test-chain/spare"])]));
        let original = [
            sdk_candidate("other-sdk/main"),
            command_candidate("test-chain/cli"),
        ];
        let Err(error) = policy.validate_strict_isolation_candidates(&original) else {
            panic!("a command-only fallback key must be explicit");
        };
        assert!(
            matches!(error, crate::error::CruiseError::InvalidStepConfig(_)),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains("names only command or devin candidates"),
            "{error}"
        );
    }

    #[test]
    fn strict_validation_allows_chain_key_that_also_names_an_sdk_candidate() {
        let policy = RetryPolicy::new(policy(&[("test-chain/same", &["test-chain/spare"])]));
        let original = [
            sdk_candidate("other-sdk/main"),
            command_candidate("test-chain/same"),
            sdk_candidate("test-chain/same"),
        ];
        policy
            .validate_strict_isolation_candidates(&original)
            .unwrap_or_else(|error| panic!("shared SDK/command key must be accepted: {error}"));
    }
}

#[cfg(kani)]
mod verification {
    use jcode_fallback::backoff_delay;

    /// The ceiling `jcode-fallback` puts on a computed delay, before jitter.
    const BACKOFF_CEILING_MS: u64 = 8_000;

    #[kani::proof]
    fn retry_delay_never_overflows_or_exceeds_the_ceiling() {
        let (base, attempt, jitter): (u64, usize, u32) = (kani::any(), kani::any(), kani::any());
        kani::assume((750..=1000).contains(&jitter));
        let delay = backoff_delay(base, attempt, jitter).as_millis();
        assert!(delay <= u128::from(BACKOFF_CEILING_MS));
        if base >= BACKOFF_CEILING_MS {
            assert!(delay >= u128::from(BACKOFF_CEILING_MS) * 3 / 4);
        }
    }

    #[kani::proof]
    fn retry_delay_grows_with_the_attempt() {
        let (base, attempt): (u64, usize) = (kani::any(), kani::any());
        kani::assume(attempt < usize::MAX);
        assert!(backoff_delay(base, attempt, 1000) <= backoff_delay(base, attempt + 1, 1000));
    }
}
