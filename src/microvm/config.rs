//! The operator's `microvm:` configuration section and the `runner` selection.
//!
//! These settings are trusted: they come only from the user's own app
//! configuration or the CLI, never from a repository's workflow YAML. Every
//! validation error names the field and the fix, because a bad value must stop
//! a launch before anything reaches AWS.

use serde::{Deserialize, Serialize};

use crate::error::{CruiseError, Result};
use crate::microvm::egress::Mode;

/// Where a run's steps execute.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Runner {
    /// Child processes of this host, in a local worktree.
    #[default]
    Local,
    /// One AWS Lambda `MicroVM` per task, behind the `microvm-experimental` feature.
    Microvm,
}

/// The `microvm:` section of the app configuration (DESIGN §5, §6.1).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct MicrovmConfig {
    /// AWS CLI profile. When absent, the default credential chain applies.
    #[serde(alias = "profile", skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// AWS region, for example `us-east-1`.
    #[serde(alias = "region", skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// ARN of the guest image built by `cruise microvm build-image`.
    #[serde(alias = "image_arn", skip_serializing_if = "Option::is_none")]
    pub image_arn: Option<String>,
    /// Image version. When absent, the image's default version is used.
    #[serde(alias = "image_version", skip_serializing_if = "Option::is_none")]
    pub image_version: Option<String>,
    /// The isolated egress connector: no route out, no DNS.
    #[serde(
        rename = "egress_connector_arn",
        alias = "egressConnectorArn",
        skip_serializing_if = "Option::is_none"
    )]
    pub egress_connector_arn: Option<String>,
    /// Absolute path of the pinned jcode release that runs the model on this
    /// host. When absent, the release installed by `cruise install jcode`.
    #[serde(
        rename = "host_jcode",
        alias = "hostJcode",
        skip_serializing_if = "Option::is_none"
    )]
    pub host_jcode: Option<std::path::PathBuf>,
    /// Egress network rules for the task's VMs.
    #[serde(alias = "network", skip_serializing_if = "NetworkConfig::is_default")]
    pub network: NetworkConfig,
    /// Hard lifetime limit of one VM, in seconds. Default 3600, maximum 3600 (one 60-minute session token covers it).
    #[serde(
        rename = "max_duration_secs",
        alias = "maxDurationSecs",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_duration_secs: Option<u64>,
    /// Open launches (including `unknown` ones) allowed at once. Default 2.
    #[serde(
        rename = "max_concurrent",
        alias = "maxConcurrent",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_concurrent: Option<usize>,
    /// Host-side monthly cost estimate cap in USD. Not a hard cap on AWS spend.
    #[serde(
        rename = "monthly_budget_usd",
        alias = "monthlyBudgetUsd",
        skip_serializing_if = "Option::is_none"
    )]
    pub monthly_budget_usd: Option<f64>,
}

impl MicrovmConfig {
    /// Whether no field is set. The section is skipped in serialized output then.
    #[must_use]
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// The `network:` subsection (DESIGN §3.1).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct NetworkConfig {
    /// `limited` (default): the built-in list plus `allow`. `none`: nothing.
    /// `full`: every public address, every method.
    #[serde(alias = "mode", skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    /// Whether the built-in allow list applies. Default true.
    #[serde(
        rename = "default_domains",
        alias = "defaultDomains",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_domains: Option<bool>,
    /// Extra allowed destinations. A string names a read-only host; an object
    /// with `write: true` allows every method. A leading `*.` covers subdomains.
    #[serde(alias = "allow", skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<AllowEntry>,
    /// Total megabytes one task may send out of its VMs. Default 10.
    #[serde(
        rename = "max_request_mb",
        alias = "maxRequestMb",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_request_mb: Option<u64>,
}

impl NetworkConfig {
    #[must_use]
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// One entry of `network.allow`: a host name, or an object with `write`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AllowEntry {
    /// A read-only host or `*.`-prefixed subdomain rule.
    ReadOnly(String),
    /// A host with an explicit write permission.
    Rule {
        host: String,
        #[serde(default)]
        write: bool,
    },
}

impl AllowEntry {
    #[must_use]
    pub fn host(&self) -> &str {
        match self {
            Self::ReadOnly(host) | Self::Rule { host, .. } => host,
        }
    }

    #[must_use]
    pub fn write(&self) -> bool {
        match self {
            Self::ReadOnly(_) => false,
            Self::Rule { write, .. } => *write,
        }
    }
}

/// The defaults the DESIGN fixes for a launch.
pub const DEFAULT_MAX_DURATION_SECS: u64 = 3600;
/// The most a launch may run. A session token lives at most 60 minutes, and
/// the tunnel must outlive no launch, so every launch fits inside one token.
pub const MAX_DURATION_CAP_SECS: u64 = 3600;
pub const DEFAULT_MAX_CONCURRENT: usize = 2;
pub const DEFAULT_MAX_REQUEST_MB: u64 = 10;

/// Settings with every default resolved, ready to drive a launch.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedMicrovm {
    pub profile: Option<String>,
    pub region: String,
    /// The image ARN, without its version.
    pub image_arn: String,
    /// The image version, when one is configured.
    pub image_version: Option<String>,
    /// What a launch names: the ARN, with `:version` appended when configured.
    pub image: String,
    pub egress_connector_arn: String,
    pub network: NetworkConfig,
    pub max_duration_secs: u64,
    pub max_concurrent: usize,
    pub monthly_budget_usd: Option<f64>,
}

impl MicrovmConfig {
    /// Validate the section as far as possible without requiring the launch
    /// fields. Runs on every configuration load, so a broken section fails
    /// loudly even while the runner stays `local`.
    ///
    /// # Errors
    /// Returns an actionable error naming the field.
    pub fn validate(&self) -> Result<()> {
        if let Some(secs) = self.max_duration_secs
            && !(1..=MAX_DURATION_CAP_SECS).contains(&secs)
        {
            return Err(invalid(&format!(
                "microvm.max_duration_secs must be within 1..={MAX_DURATION_CAP_SECS} (got {secs})"
            )));
        }
        if let Some(path) = &self.host_jcode
            && !path.is_absolute()
        {
            return Err(invalid(&format!(
                "microvm.host_jcode must be an absolute path (got {})",
                path.display()
            )));
        }
        if let Some(max) = self.max_concurrent
            && max == 0
        {
            return Err(invalid("microvm.max_concurrent must be >= 1 (got 0)"));
        }
        if let Some(budget) = self.monthly_budget_usd
            && !(budget.is_finite() && budget > 0.0)
        {
            return Err(invalid(
                "microvm.monthly_budget_usd must be a positive number",
            ));
        }
        if let Some(mb) = self.network.max_request_mb
            && mb == 0
        {
            return Err(invalid(
                "microvm.network.max_request_mb must be >= 1 (got 0)",
            ));
        }
        for entry in &self.network.allow {
            validate_allow_entry(entry)?;
        }
        Ok(())
    }

    /// Resolve the launch fields. `runner: microvm` requires them all, so the
    /// errors say what to set.
    ///
    /// # Errors
    /// Returns an actionable error for every missing or invalid launch field.
    pub fn resolve(&self) -> Result<ResolvedMicrovm> {
        self.validate()?;
        let missing = |field: &str| {
            invalid(&format!(
                "runner: microvm requires microvm.{field}; set it in the app configuration"
            ))
        };
        let image_arn = self
            .image_arn
            .clone()
            .filter(|arn| !arn.trim().is_empty())
            .ok_or_else(|| missing("image_arn"))?;
        // The version is a separate API parameter, never part of the identifier.
        let image = image_arn.clone();
        let region = self
            .region
            .clone()
            .filter(|region| !region.trim().is_empty())
            .ok_or_else(|| missing("region"))?;
        let egress_connector_arn = self
            .egress_connector_arn
            .clone()
            .filter(|arn| !arn.trim().is_empty())
            .ok_or_else(|| missing("egress_connector_arn"))?;
        Ok(ResolvedMicrovm {
            profile: self.profile.clone(),
            region,
            image_arn,
            image_version: self.image_version.clone(),
            image,
            egress_connector_arn,
            network: self.network.clone(),
            max_duration_secs: self.max_duration_secs.unwrap_or(DEFAULT_MAX_DURATION_SECS),
            max_concurrent: self.max_concurrent.unwrap_or(DEFAULT_MAX_CONCURRENT),
            monthly_budget_usd: self.monthly_budget_usd,
        })
    }
}

fn validate_allow_entry(entry: &AllowEntry) -> Result<()> {
    let host = entry.host();
    let bare = host.strip_prefix("*.").unwrap_or(host);
    let valid = !bare.is_empty()
        && bare.len() <= 253
        && bare
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
        && bare
            .split('.')
            .all(|label| !label.is_empty() && !label.starts_with('-') && !label.ends_with('-'));
    if !valid || host == "*" || (host.starts_with("*.") && !bare.contains('.')) {
        return Err(invalid(&format!(
            "microvm.network.allow entry '{host}' is not a valid host name; use a plain host or a leading '*.' with a full domain"
        )));
    }
    Ok(())
}

fn invalid(message: &str) -> CruiseError {
    CruiseError::Other(format!("invalid microVM configuration: {message}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(yaml: &str) -> std::result::Result<MicrovmConfig, String> {
        #[derive(Deserialize)]
        struct Wrapper {
            microvm: MicrovmConfig,
        }
        serde_yaml::from_str::<Wrapper>(yaml)
            .map(|wrapper| wrapper.microvm)
            .map_err(|error| error.to_string())
    }

    #[test]
    fn the_design_example_parses() {
        let config = parse(
            "microvm:\n  profile: cruise\n  region: us-east-1\n  image_arn: arn:aws:lambda:us-east-1:123456789012:microvm-image:cruise-guest\n  egress_connector_arn: arn:aws:lambda:us-east-1:123456789012:network-connector:abc\n  network:\n    mode: limited\n  max_duration_secs: 3600\n  max_concurrent: 2\n  monthly_budget_usd: 20\n",
        )
        .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(config.profile.as_deref(), Some("cruise"));
        assert_eq!(config.max_duration_secs, Some(3600));
        let resolved = config.resolve().unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(resolved.region, "us-east-1");
        assert!(resolved.image.starts_with("arn:aws:"));
    }

    #[test]
    fn missing_launch_fields_name_the_field() {
        let Err(error) = MicrovmConfig::default().resolve() else {
            panic!("an empty config cannot resolve");
        };
        let error = error.to_string();
        assert!(error.contains("microvm.image_arn"), "{error}");
        let config =
            parse("microvm:\n  image_arn: arn:x\n").unwrap_or_else(|error| panic!("{error}"));
        let Err(error) = config.resolve() else {
            panic!("a config without a region cannot resolve");
        };
        let error = error.to_string();
        assert!(error.contains("microvm.region"), "{error}");
    }

    #[test]
    fn invalid_values_are_actionable() {
        for (yaml, needle) in [
            (
                "microvm:\n  max_duration_secs: 99999\n",
                "max_duration_secs",
            ),
            ("microvm:\n  max_concurrent: 0\n", "max_concurrent"),
            ("microvm:\n  host_jcode: bin/jcode\n", "host_jcode"),
            ("microvm:\n  monthly_budget_usd: 0\n", "monthly_budget_usd"),
            (
                "microvm:\n  network:\n    max_request_mb: 0\n",
                "max_request_mb",
            ),
            (
                "microvm:\n  network:\n    allow:\n      - '*'\n",
                "not a valid host name",
            ),
            (
                "microvm:\n  network:\n    allow:\n      - '*.com'\n",
                "not a valid host name",
            ),
            (
                "microvm:\n  network:\n    allow:\n      - 'bad host'\n",
                "not a valid host name",
            ),
        ] {
            let config = parse(yaml).unwrap_or_else(|error| panic!("{error}"));
            let Err(error) = config.validate() else {
                panic!("an invalid config must fail validation: {yaml}");
            };
            let error = error.to_string();
            assert!(error.contains(needle), "{error} does not contain {needle}");
        }
    }

    #[test]
    fn valid_allow_forms_pass() {
        let config = parse(
            "microvm:\n  network:\n    allow:\n      - api.example.com\n      - host: uploads.example.com\n        write: true\n      - '*.mirror.example.com'\n",
        )
        .unwrap_or_else(|error| panic!("{error}"));
        config.validate().unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(config.network.allow.len(), 3);
        assert!(!config.network.allow[0].write());
        assert!(config.network.allow[1].write());
    }

    #[test]
    fn unknown_fields_are_refused() {
        assert!(parse("microvm:\n  region: us-east-1\n  typo: x\n").is_err());
    }
}
