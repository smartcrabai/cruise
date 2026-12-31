//! AWS implementation of [`Controller`] over the Lambda `MicroVMs` API, through
//! `aws-sdk-lambdamicrovms` (API version 2025-09-09, signing name `lambda`).
//!
//! Classification rules that callers rely on:
//! - A launch is [`LaunchOutcome::Rejected`] only for a modeled refusal that
//!   certainly created no VM, or for a request that never left the process.
//!   Throttling, conflicts, 5xx, timeouts, disconnects and unreadable replies
//!   are [`LaunchOutcome::Unknown`].
//! - A launch runs with SDK retries disabled, so one intent sends at most one
//!   `RunMicrovm` request.
//! - `GetMicrovm` answering `ResourceNotFoundException` is
//!   [`GetOutcome::NotFound`], never `Terminated`. Only a `TERMINATED` state is
//!   `Terminated`.
//! - A `TerminateMicrovm` response is never evidence of termination. Only a
//!   successful response is `Accepted`, and the caller confirms the end with `get`.
//!
//! Error values carry the modeled error name only. Service messages can echo
//! account identifiers, so they are never copied into outcomes.

use super::GUEST_PORT;
use super::controller::{
    Controller, GetOutcome, LaunchOutcome, LaunchRequest, ProbeOutcome, TerminateOutcome,
    Unavailable, VmId,
};
use aws_config::{BehaviorVersion, Region, SdkConfig};
use aws_sdk_lambdamicrovms::{
    Client,
    config::{Builder as ClientConfigBuilder, retry::RetryConfig, timeout::TimeoutConfig},
    error::SdkError,
    operation::{get_microvm::GetMicrovmError, run_microvm::RunMicrovmError},
    types::{IdlePolicy, MicrovmState, PortSpecification},
};
use futures::future::BoxFuture;
use std::sync::Arc;
use std::time::Duration;

use super::driver::{EndpointSource, VmEndpoint};

/// The longest lifetime the service accepts, in seconds (8 hours).
const MAX_LIFETIME_SECS: i32 = 28_800;
/// Pages read by one `list`. A listing that needs more is reported unavailable.
const MAX_LIST_PAGES: usize = 100;

/// Deployment values that every launch needs. They come from the operator's
/// configuration, never from a VM or a workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AwsSettings {
    /// The isolated egress connector: no route out, no security-group egress, no DNS.
    pub egress_connector_arn: String,
    /// Ingress connectors. The host reaches the VM through its endpoint, so the
    /// tunnel needs the AWS-managed `HTTP_INGRESS` connector (DESIGN §3.2).
    pub ingress_connector_arns: Vec<String>,
    /// Image version to launch; the service picks its default when unset.
    pub image_version: Option<String>,
    /// Seconds without inbound traffic before the VM suspends.
    pub max_idle_secs: i32,
    /// Seconds a VM may stay suspended before the service terminates it.
    pub suspended_secs: i32,
    /// Upper bound on one launch call. A call that runs past it is `Unknown`.
    pub launch_timeout: Duration,
}

impl AwsSettings {
    /// The DESIGN §4.2 idle policy: 900 s idle, 1800 s suspended, a 60 s launch bound.
    #[must_use]
    pub fn new(
        egress_connector_arn: impl Into<String>,
        ingress_connector_arns: Vec<String>,
    ) -> Self {
        Self {
            egress_connector_arn: egress_connector_arn.into(),
            ingress_connector_arns,
            image_version: None,
            max_idle_secs: 900,
            suspended_secs: 1_800,
            launch_timeout: Duration::from_secs(60),
        }
    }
}

/// Proves a VM's identity by answering with the nonce sent at launch. The
/// transport is supplied by a later change; this trait is only the seam.
pub trait IdentityProbe: Send + Sync {
    fn probe<'a>(&'a self, vm_id: &'a str, nonce: &'a str) -> BoxFuture<'a, ProbeOutcome>;
}

/// Resolves a VM's endpoint and auth token from its id, then proves its nonce
/// through the endpoint's identity route. The token is minted per probe, is
/// never stored, and never leaves this function except as the request header.
pub struct AwsIdentityProbe {
    client: Client,
}

/// Lifetime of the token minted for one identity probe, in minutes. A probe
/// finishes in seconds; the shortest lifetime the service accepts is enough.
const PROBE_TOKEN_MINUTES: i32 = 5;

impl AwsIdentityProbe {
    #[must_use]
    pub fn new(client: Client) -> Self {
        Self { client }
    }

    async fn run(&self, vm_id: &str, nonce: &str) -> ProbeOutcome {
        let Some((endpoint, token)) =
            endpoint_and_token(&self.client, vm_id, PROBE_TOKEN_MINUTES).await
        else {
            return ProbeOutcome::Unreachable;
        };
        super::connect::probe_identity(&endpoint, &token, nonce).await
    }
}

/// Resolve the VM's endpoint and mint a fresh auth token for it. `None` covers
/// every failure; callers classify, and no error here carries service text.
async fn endpoint_and_token(
    client: &Client,
    vm_id: &str,
    minutes: i32,
) -> Option<(String, String)> {
    let vm = client
        .get_microvm()
        .microvm_identifier(vm_id)
        .send()
        .await
        .ok()?;
    let endpoint = vm.endpoint();
    if endpoint.is_empty() {
        return None;
    }
    // AWS answers a bare host, for example
    // `<id>.lambda-microvm.us-east-1.on.aws` with no scheme. The probe needs
    // `https` and the tunnel rewrites it to `wss`, so supply the scheme here.
    let endpoint = if endpoint.contains("://") {
        endpoint.to_owned()
    } else {
        format!("https://{endpoint}")
    };
    let minted = client
        .create_microvm_auth_token()
        .microvm_identifier(vm_id)
        // `allowedPorts` is required by the API. Scope the token to the
        // endpoint's port alone: the guest serves only 8080.
        .allowed_ports(PortSpecification::Port(i32::from(GUEST_PORT)))
        .expiration_in_minutes(minutes)
        .send()
        .await
        .ok()?;
    let token = auth_token_value(minted.auth_token())?;
    Some((endpoint, token.to_owned()))
}

/// The token the SDK returns under its documented key, `X-aws-proxy-auth`. The
/// key is matched without regard to case, so a spelling change in the SDK's
/// map cannot silently lose the token.
pub(crate) fn auth_token_value(tokens: &std::collections::HashMap<String, String>) -> Option<&str> {
    tokens
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(super::connect::AUTH_HEADER))
        .map(|(_, token)| token.as_str())
}

/// The production [`EndpointSource`]: resolves the endpoint through
/// `GetMicrovm` and mints a token that outlives the launch's maximum lifetime.
pub struct AwsEndpointSource {
    client: Client,
    token_minutes: i32,
}

impl AwsEndpointSource {
    /// `token_minutes` must cover the longest session the tunnel carries; the
    /// launcher passes the launch's maximum lifetime rounded up.
    #[must_use]
    pub fn new(client: Client, token_minutes: i32) -> Self {
        Self {
            client,
            token_minutes,
        }
    }
}

impl EndpointSource for AwsEndpointSource {
    fn resolve<'a>(
        &'a self,
        vm_id: &'a str,
    ) -> BoxFuture<'a, std::result::Result<VmEndpoint, String>> {
        Box::pin(async move {
            let (url, token) = endpoint_and_token(&self.client, vm_id, self.token_minutes)
                .await
                .ok_or_else(|| "the VM endpoint or token could not be obtained".to_owned())?;
            Ok(VmEndpoint { url, token })
        })
    }
}

impl IdentityProbe for AwsIdentityProbe {
    fn probe<'a>(&'a self, vm_id: &'a str, nonce: &'a str) -> BoxFuture<'a, ProbeOutcome> {
        Box::pin(self.run(vm_id, nonce))
    }
}

/// A [`Controller`] backed by the Lambda `MicroVMs` API.
pub struct AwsController {
    client: Client,
    settings: AwsSettings,
    probe: Arc<dyn IdentityProbe>,
}

impl AwsController {
    #[must_use]
    pub fn new(client: Client, settings: AwsSettings, probe: Arc<dyn IdentityProbe>) -> Self {
        Self {
            client,
            settings,
            probe,
        }
    }

    /// Builds the client from the environment's default credential chain. The
    /// credentials are read only when a request is signed.
    pub async fn from_environment(
        region: &str,
        settings: AwsSettings,
        probe: Arc<dyn IdentityProbe>,
    ) -> Self {
        let sdk: SdkConfig = aws_config::defaults(BehaviorVersion::latest())
            .region(Region::new(region.to_owned()))
            .load()
            .await;
        Self::new(Client::new(&sdk), settings, probe)
    }

    /// The default-chain client for `region`, with the identity probe that
    /// belongs to it. `profile` names an AWS CLI profile; `None` follows the
    /// default chain. No AWS call is made here; credentials resolve on first use.
    pub async fn from_environment_with_probe(
        region: &str,
        profile: Option<&str>,
        settings: AwsSettings,
    ) -> Self {
        let mut loader =
            aws_config::defaults(BehaviorVersion::latest()).region(Region::new(region.to_owned()));
        if let Some(profile) = profile {
            loader = loader.profile_name(profile);
        }
        let sdk: SdkConfig = loader.load().await;
        let client = Client::new(&sdk);
        let probe = Arc::new(AwsIdentityProbe::new(client.clone()));
        Self::new(client, settings, probe)
    }

    /// The SDK client behind this controller, for read-only operator checks.
    #[must_use]
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Whether the default credential chain (or `profile`) yields credentials.
    /// Only the chain is consulted; no AWS request is made.
    pub async fn credentials_resolve(region: &str, profile: Option<&str>) -> bool {
        use aws_sdk_lambdamicrovms::config::ProvideCredentials as _;
        let mut loader =
            aws_config::defaults(BehaviorVersion::latest()).region(Region::new(region.to_owned()));
        if let Some(profile) = profile {
            loader = loader.profile_name(profile);
        }
        let sdk: SdkConfig = loader.load().await;
        match sdk.credentials_provider() {
            Some(provider) => provider.provide_credentials().await.is_ok(),
            None => false,
        }
    }

    async fn run_launch(&self, request: LaunchRequest) -> LaunchOutcome {
        let lifetime = match i32::try_from(request.max_lifetime_secs) {
            Ok(secs) if (1..=MAX_LIFETIME_SECS).contains(&secs) => secs,
            _ => {
                return LaunchOutcome::Rejected {
                    reason: "max lifetime outside 1..=28800 seconds".into(),
                };
            }
        };
        let Ok(idle) = IdlePolicy::builder()
            .max_idle_duration_seconds(self.settings.max_idle_secs)
            .suspended_duration_seconds(self.settings.suspended_secs)
            .auto_resume_enabled(false)
            .build()
        else {
            return LaunchOutcome::Rejected {
                reason: "idle policy could not be built".into(),
            };
        };

        // No execution role: the VM gets no AWS credentials. The nonce goes in
        // the run hook payload, so the VM can answer the identity probe.
        let result = self
            .client
            .run_microvm()
            .image_identifier(request.image)
            .set_image_version(self.settings.image_version.clone())
            .set_egress_network_connectors(Some(vec![self.settings.egress_connector_arn.clone()]))
            .set_ingress_network_connectors(Some(self.settings.ingress_connector_arns.clone()))
            .idle_policy(idle)
            .client_token(request.client_token)
            .maximum_duration_in_seconds(lifetime)
            .run_hook_payload(request.nonce)
            .customize()
            .config_override(launch_overrides(self.settings.launch_timeout))
            .send()
            .await;

        match result {
            // A reply without an id does not name the VM, so it cannot be used.
            Ok(output) if output.microvm_id().is_empty() => LaunchOutcome::Unknown,
            Ok(output) => LaunchOutcome::Accepted {
                vm_id: output.microvm_id().to_owned(),
            },
            Err(err) => launch_failure(err),
        }
    }

    async fn run_get(&self, vm_id: &str) -> GetOutcome {
        match self
            .client
            .get_microvm()
            .microvm_identifier(vm_id)
            .send()
            .await
        {
            Ok(output) => match output.state() {
                MicrovmState::Terminated => GetOutcome::Terminated,
                MicrovmState::Pending
                | MicrovmState::Running
                | MicrovmState::Suspending
                | MicrovmState::Suspended
                | MicrovmState::Terminating => GetOutcome::Running,
                _ => GetOutcome::Unknown,
            },
            Err(SdkError::ServiceError(service))
                if matches!(service.err(), GetMicrovmError::ResourceNotFoundException(_)) =>
            {
                GetOutcome::NotFound
            }
            Err(_) => GetOutcome::Unknown,
        }
    }

    async fn run_terminate(&self, vm_id: &str) -> TerminateOutcome {
        match self
            .client
            .terminate_microvm()
            .microvm_identifier(vm_id)
            .send()
            .await
        {
            Ok(_) => TerminateOutcome::Accepted,
            Err(_) => TerminateOutcome::Unknown,
        }
    }

    async fn run_list(&self, image: &str) -> Result<Vec<VmId>, Unavailable> {
        let mut ids = Vec::new();
        let mut token = None;
        for _ in 0..MAX_LIST_PAGES {
            let page = self
                .client
                .list_microvms()
                .image_identifier(image)
                .set_next_token(token.take())
                .send()
                .await
                .map_err(|_| Unavailable)?;
            for item in page.items() {
                // A terminated VM is not a candidate. Any other state may still run.
                if matches!(item.state(), MicrovmState::Terminated) {
                    continue;
                }
                ids.push(item.microvm_id().to_owned());
            }
            match page.next_token() {
                Some(next) => token = Some(next.to_owned()),
                None => return Ok(ids),
            }
        }
        Err(Unavailable)
    }
}

/// Launch-only settings: no SDK retries, and one bounded attempt.
fn launch_overrides(timeout: Duration) -> ClientConfigBuilder {
    ClientConfigBuilder::new()
        .retry_config(RetryConfig::disabled())
        .timeout_config(TimeoutConfig::builder().operation_timeout(timeout).build())
}

fn launch_failure<R>(err: SdkError<RunMicrovmError, R>) -> LaunchOutcome {
    match err {
        SdkError::ServiceError(service) => match service.into_err() {
            RunMicrovmError::AccessDeniedException(_) => refused("AccessDeniedException"),
            RunMicrovmError::ValidationException(_) => refused("ValidationException"),
            RunMicrovmError::ResourceNotFoundException(_) => refused("ResourceNotFoundException"),
            RunMicrovmError::ServiceQuotaExceededException(_) => {
                refused("ServiceQuotaExceededException")
            }
            // Conflict and throttling may follow a request that created a VM.
            // Other modeled errors are 5xx, and unmodeled ones are unknown.
            _ => LaunchOutcome::Unknown,
        },
        SdkError::ConstructionFailure(_) => refused("request could not be built"),
        // Timeout, disconnect, and unreadable reply: the VM may exist.
        _ => LaunchOutcome::Unknown,
    }
}

fn refused(reason: &str) -> LaunchOutcome {
    LaunchOutcome::Rejected {
        reason: reason.to_owned(),
    }
}

impl Controller for AwsController {
    fn launch(&self, request: LaunchRequest) -> BoxFuture<'_, LaunchOutcome> {
        Box::pin(self.run_launch(request))
    }

    fn get<'a>(&'a self, vm_id: &'a str) -> BoxFuture<'a, GetOutcome> {
        Box::pin(self.run_get(vm_id))
    }

    fn terminate<'a>(&'a self, vm_id: &'a str) -> BoxFuture<'a, TerminateOutcome> {
        Box::pin(self.run_terminate(vm_id))
    }

    fn list<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<Vec<VmId>, Unavailable>> {
        Box::pin(self.run_list(image))
    }

    fn probe_identity<'a>(&'a self, vm_id: &'a str, nonce: &'a str) -> BoxFuture<'a, ProbeOutcome> {
        self.probe.probe(vm_id, nonce)
    }
}

#[cfg(test)]
#[path = "aws_tests.rs"]
mod tests;
