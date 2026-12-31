//! `cruise microvm`: operator commands of the experimental `MicroVM` runner.
//!
//! `doctor` and `status` only read. `reap` terminates what the ledger owns,
//! through the same reconciler the driver uses. `allow` edits the app
//! configuration. `close` is the release valve and needs the launch id typed
//! twice. No account id, endpoint or token is printed.

use crate::app_config::AppConfig;
use crate::cli::{MicrovmArgs, MicrovmCommand};
use crate::error::{CruiseError, Result};
use crate::microvm::aws::{AwsController, AwsSettings};
use crate::microvm::config::{AllowEntry, DEFAULT_MAX_REQUEST_MB, ResolvedMicrovm};
use crate::microvm::controller::Controller;
use crate::microvm::driver::homes_root;
use crate::microvm::egress::{DEFAULT_HOSTS, Mode};
use crate::microvm::host_release::HostRelease;
use crate::microvm::ledger::{LaunchState, LedgerStore};
use crate::microvm::lifecycle::{Clock, Env, HookError, SystemClock, Workload, WorkloadPoll};
use crate::microvm::{reconcile, run};
use aws_sdk_lambdamicrovms::error::{ProvideErrorMetadata, SdkError};
use futures::future::BoxFuture;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Dispatch one `cruise microvm` subcommand.
///
/// # Errors
/// Returns an actionable error for configuration, AWS or ledger failures.
pub async fn run_command(args: &MicrovmArgs) -> Result<()> {
    match &args.command {
        MicrovmCommand::Doctor => doctor().await,
        MicrovmCommand::BuildImage { append, tag } => build_image(append.as_deref(), tag).await,
        MicrovmCommand::Status => status().await,
        MicrovmCommand::Reap => reap().await,
        MicrovmCommand::Allow { host, write } => allow(host, *write),
        MicrovmCommand::Network => network(),
        MicrovmCommand::Close { launch_id, confirm } => close(launch_id, confirm),
    }
}

fn other(message: impl Into<String>) -> CruiseError {
    CruiseError::Other(message.into())
}

fn open_store() -> Result<LedgerStore> {
    LedgerStore::open_default().map_err(|error| other(format!("microVM ledger: {error}")))
}

/// The resolved configuration, or the field to set.
fn resolved_config() -> Result<ResolvedMicrovm> {
    AppConfig::load()?.microvm.resolve().map_err(|error| {
        other(format!(
            "{error}\nhint: `cruise microvm doctor` checks every prerequisite once these are set"
        ))
    })
}

async fn controller_for(resolved: &ResolvedMicrovm) -> AwsController {
    AwsController::from_environment_with_probe(
        &resolved.region,
        resolved.profile.as_deref(),
        AwsSettings {
            image_version: resolved.image_version.clone(),
            ..AwsSettings::new(
                resolved.egress_connector_arn.clone(),
                vec![run::http_ingress_connector_arn(&resolved.region)],
            )
        },
    )
    .await
}

/// The modeled error code only. Service messages can echo account identifiers.
fn error_kind<E: ProvideErrorMetadata, R>(error: &SdkError<E, R>) -> String {
    match error {
        SdkError::ServiceError(service) => {
            service.err().code().unwrap_or("ServiceError").to_owned()
        }
        SdkError::TimeoutError(_) => "Timeout".to_owned(),
        SdkError::DispatchFailure(_) => "ConnectionFailed".to_owned(),
        SdkError::ResponseError(_) => "UnreadableResponse".to_owned(),
        SdkError::ConstructionFailure(_) => "RequestConstructionFailed".to_owned(),
        _ => "UnknownError".to_owned(),
    }
}

/// `cruise microvm doctor`: every prerequisite, checked with reads only. No
/// resource is created. Each check prints one line; any failure fails the command.
async fn doctor() -> Result<()> {
    let resolved = resolved_config()?;
    println!(
        "ok   configuration: region {}, max duration {}s, {} concurrent",
        resolved.region, resolved.max_duration_secs, resolved.max_concurrent
    );
    let controller = controller_for(&resolved).await;
    let client = controller.client();
    let mut failures = 0_u32;

    match HostRelease::locate()
        .map_err(|error| error.to_string())
        .and_then(|release| release.verify())
    {
        Ok(release) => println!("ok   host jcode: {}", release.path().display()),
        Err(reason) => {
            failures += 1;
            println!("FAIL host jcode: {reason}; prompt steps need it");
        }
    }

    if AwsController::credentials_resolve(&resolved.region, resolved.profile.as_deref()).await {
        println!("ok   credentials: the default chain resolves");
    } else {
        failures += 1;
        println!(
            "FAIL credentials: no AWS credentials resolve; sign in with `aws login` or set microvm.profile"
        );
    }

    let image = match client
        .get_microvm_image()
        .image_identifier(resolved.image_arn.clone())
        .send()
        .await
    {
        Err(error) => Err(format!(
            "the image cannot be read ({}); check microvm.image_arn",
            error_kind(&error)
        )),
        Ok(_) => match &resolved.image_version {
            None => Ok("the image exists; no version is pinned".to_owned()),
            Some(version) => match client
                .get_microvm_image_version()
                .image_identifier(resolved.image_arn.clone())
                .image_version(version.clone())
                .send()
                .await
            {
                Ok(_) => Ok(format!("the image and version {version} exist")),
                Err(error) => Err(format!(
                    "the image version cannot be read ({}); check microvm.image_version",
                    error_kind(&error)
                )),
            },
        },
    };
    match image {
        Ok(detail) => println!("ok   image: {detail}"),
        Err(reason) => {
            failures += 1;
            println!("FAIL image: {reason}");
        }
    }

    if controller.list(&resolved.image).await.is_ok() {
        println!("ok   listing: ListMicrovms is granted");
    } else {
        failures += 1;
        println!("FAIL listing: ListMicrovms failed; `status` and `reap` need it");
    }

    if failures > 0 {
        return Err(other(format!(
            "microVM doctor found {failures} failing check(s)"
        )));
    }
    println!("doctor: all checks passed");
    Ok(())
}

/// `cruise microvm build-image`: build the guest image with the local Docker
/// daemon, from the repository's `deploy/aws/image/Dockerfile`. `--append`
/// adds the instructions of a fragment file to the end of that Dockerfile.
async fn build_image(append: Option<&Path>, tag: &str) -> Result<()> {
    let source = Path::new("deploy/aws/image/Dockerfile");
    if !source.is_file() {
        return Err(other(
            "deploy/aws/image/Dockerfile is missing; run `cruise microvm build-image` from a cruise repository checkout",
        ));
    }
    let mut dockerfile = std::fs::read_to_string(source)?;
    if let Some(fragment) = append {
        let extra = std::fs::read_to_string(fragment).map_err(|error| {
            other(format!(
                "cannot read the append fragment {}: {error}",
                fragment.display()
            ))
        })?;
        dockerfile.push('\n');
        dockerfile.push_str(&extra);
        dockerfile.push('\n');
    }
    // A scratch directory holds the Dockerfile variant, so the repository tree
    // is never written. Docker reads the ignore file that sits beside it.
    let scratch =
        std::env::temp_dir().join(format!("cruise-microvm-build-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&scratch)?;
    let built = build_in(&scratch, &dockerfile, tag).await;
    let _ = std::fs::remove_dir_all(&scratch);
    built?;
    println!("built {tag}");
    println!(
        "note: registering the image with AWS is not done here; set microvm.image_arn to your registered image"
    );
    Ok(())
}

/// Build `dockerfile` as `tag` with the context of the repository root.
async fn build_in(scratch: &Path, dockerfile: &str, tag: &str) -> Result<()> {
    let dockerfile_path = scratch.join("Dockerfile");
    std::fs::write(&dockerfile_path, dockerfile)?;
    let ignore = Path::new("deploy/aws/image/Dockerfile.dockerignore");
    if ignore.is_file() {
        std::fs::copy(ignore, scratch.join("Dockerfile.dockerignore"))?;
    }
    println!(
        "building {tag} for linux/arm64; the image compiles cruise-runtime, so this takes a while"
    );
    let status = tokio::process::Command::new("docker")
        .arg("build")
        .args(["--platform", "linux/arm64", "-f"])
        .arg(&dockerfile_path)
        .args(["-t", tag, "."])
        .stdin(std::process::Stdio::null())
        .status()
        .await
        .map_err(|error| other(format!("docker did not start: {error}")))?;
    if !status.success() {
        return Err(other(format!(
            "docker build failed ({status}); the output above says why"
        )));
    }
    Ok(())
}

/// `cruise microvm status`: every ledger record, warnings first, with the
/// host-side cost estimate, the month's reservation, and live VMs no record claims.
async fn status() -> Result<()> {
    let store = open_store()?;
    let scan = store
        .scan()
        .map_err(|error| other(format!("microVM ledger: {error}")))?;
    let now = SystemClock.now();
    for fault in &scan.faults {
        println!(
            "warning: {} cannot be read: {}",
            fault.path.display(),
            fault.error
        );
    }
    if scan.ledgers.is_empty() {
        println!("no microVM launches on record");
    }
    for ledger in &scan.ledgers {
        let warning = matches!(
            ledger.state,
            LaunchState::Unknown | LaunchState::ClosedUnconfirmed | LaunchState::OperatorClosed
        ) || ledger.unconfirmed;
        let start = ledger.launch_started_at.unwrap_or(ledger.created_at);
        let elapsed = now.saturating_sub(start);
        println!(
            "{} {} session={} state={:?} vm={} elapsed={elapsed}s cost<=${:.3}",
            if warning { "warning" } else { "       " },
            ledger.launch_id,
            ledger.session,
            ledger.state,
            ledger.vm_id.as_deref().unwrap_or("-"),
            run::cost_for_secs(elapsed.min(ledger.max_lifetime_secs)),
        );
    }
    let open = scan
        .ledgers
        .iter()
        .filter(|ledger| ledger.state.is_open())
        .count();
    if open > 0 {
        println!("{open} launch(es) still open");
    }
    if let Ok(resolved) = resolved_config() {
        if let Some(budget) = resolved.monthly_budget_usd {
            let start = run::month_start(now);
            let reserved: f64 = scan
                .ledgers
                .iter()
                .filter(|ledger| ledger.created_at >= start)
                .map(|ledger| run::cost_for_secs(ledger.max_lifetime_secs))
                .sum();
            println!("monthly reservation <=${reserved:.2} of the ${budget:.2} budget");
        }
        let controller = controller_for(&resolved).await;
        match controller.list(&resolved.image).await {
            Ok(ids) => {
                let known: BTreeSet<&str> = scan
                    .ledgers
                    .iter()
                    .filter_map(|ledger| ledger.vm_id.as_deref())
                    .collect();
                let unclaimed: Vec<_> = ids
                    .iter()
                    .filter(|id| !known.contains(id.as_str()))
                    .collect();
                if unclaimed.is_empty() {
                    println!("no live VM is missing from the ledger");
                }
                for id in unclaimed {
                    println!(
                        "warning: live VM {id} has no ledger record; `cruise microvm reap` will judge it"
                    );
                }
            }
            Err(_) => {
                println!("note: the live VM list is unavailable; run `cruise microvm doctor`");
            }
        }
    }
    Ok(())
}

/// The wind-down workload of `reap`. A VM serves one tunnel per lifetime, so
/// nothing can be rebuilt here: work that needs a session reports the loss,
/// and the hooks that only end local state do their work.
struct LostWorkload {
    home_root: PathBuf,
}

fn lost(what: &str) -> HookError {
    HookError(format!("the tunnel session is gone; {what}"))
}

impl Workload for LostWorkload {
    fn deliver_input<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), HookError>> {
        Box::pin(async { Err(lost("input cannot be delivered")) })
    }
    fn start<'a>(&'a self, _: &'a str) -> BoxFuture<'a, std::result::Result<(), HookError>> {
        Box::pin(async { Err(lost("the workflow cannot start")) })
    }
    fn poll<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFuture<'a, std::result::Result<WorkloadPoll, HookError>> {
        Box::pin(async { Err(lost("the workflow cannot be polled")) })
    }
    fn stop<'a>(&'a self, _: &'a str) -> BoxFuture<'a, std::result::Result<(), HookError>> {
        // Without a session nothing can be stopped from here. The VM's idle and
        // lifetime limits end its processes.
        Box::pin(async { Ok(()) })
    }
    fn collect<'a>(&'a self, _: &'a str) -> BoxFuture<'a, std::result::Result<(), HookError>> {
        Box::pin(async { Err(lost("the results are lost")) })
    }
    fn close_tunnel<'a>(&'a self, _: &'a str) -> BoxFuture<'a, std::result::Result<(), HookError>> {
        Box::pin(async { Ok(()) })
    }
    fn wait_for_agent<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), HookError>> {
        Box::pin(async { Ok(()) })
    }
    fn reap_transport<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), HookError>> {
        Box::pin(async { Ok(()) })
    }
    fn delete_home<'a>(
        &'a self,
        launch_id: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), HookError>> {
        let home = self.home_root.join(launch_id);
        Box::pin(async move {
            match std::fs::remove_dir_all(&home) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(HookError(format!("the launch home survived: {error}"))),
            }
        })
    }
}

/// Reconcile when the daemon starts, if the microVM runner is configured. A VM
/// an earlier daemon left running is found and terminated before new work
/// starts, rather than when someone runs `cruise microvm reap`.
pub(crate) async fn reconcile_at_start() -> Result<()> {
    if AppConfig::load_runtime()?.runner != crate::microvm::config::Runner::Microvm {
        return Ok(());
    }
    reap().await
}

/// `cruise microvm reap`: reconcile every record left on disk, sweep VMs that
/// no record claims, then remove the homes of closed records.
async fn reap() -> Result<()> {
    let resolved = resolved_config()?;
    let controller = controller_for(&resolved).await;
    let store = open_store()?;
    let home_root = homes_root(&store);
    let workload = LostWorkload {
        home_root: home_root.clone(),
    };
    let env = Env {
        store: &store,
        controller: &controller,
        workload: &workload,
        clock: &SystemClock,
        // A reconcile is not a run: nothing cancels it.
        cancel: None,
    };
    let report = reconcile::reconcile(&env)
        .await
        .map_err(|error| other(format!("microVM ledger: {error}")))?;
    for action in &report.actions {
        println!("{action:?}");
    }
    for error in &report.errors {
        println!("warning: {}: {}", error.target, error.message);
    }
    if report.actions.is_empty() && report.errors.is_empty() {
        println!("nothing to reap");
    }
    if home_root.is_dir() {
        let closed: BTreeSet<String> = store
            .list()
            .map_err(|error| other(format!("microVM ledger: {error}")))?
            .into_iter()
            .filter(|ledger| !ledger.state.is_open())
            .map(|ledger| ledger.launch_id)
            .collect();
        for entry in std::fs::read_dir(&home_root)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if closed.contains(&name) {
                match std::fs::remove_dir_all(entry.path()) {
                    Ok(()) => println!("removed the leftover home of {name}"),
                    Err(error) => println!("warning: the home of {name} survived: {error}"),
                }
            }
        }
    }
    Ok(())
}

/// `cruise microvm allow <host>`: add an egress entry to the app configuration.
fn allow(host: &str, write: bool) -> Result<()> {
    let mut config = AppConfig::load()?;
    let allow = &config.microvm.network.allow;
    if allow
        .iter()
        .any(|existing| existing.host() == host && existing.write() == write)
    {
        println!("{host} is already allowed");
        return Ok(());
    }
    config.microvm.network.allow.push(if write {
        AllowEntry::Rule {
            host: host.to_owned(),
            write: true,
        }
    } else {
        AllowEntry::ReadOnly(host.to_owned())
    });
    config
        .microvm
        .validate()
        .map_err(|error| other(format!("{error}; the configuration was not saved")))?;
    config.save()?;
    println!(
        "allowed {host} {} in the app configuration",
        if write {
            "for all methods"
        } else {
            "read-only"
        }
    );
    println!(
        "warning: a repository's content can originate connections; allow only destinations you expect"
    );
    Ok(())
}

/// `cruise microvm network`: the effective egress rules.
fn network() -> Result<()> {
    let config = AppConfig::load()?;
    let network = &config.microvm.network;
    let mode = match network.mode {
        None | Some(Mode::Limited) => "limited",
        Some(Mode::None) => "none",
        Some(Mode::Full) => "full",
    };
    println!("mode: {mode}");
    let defaults = network.default_domains.unwrap_or(true);
    println!("built-in domains: {}", if defaults { "on" } else { "off" });
    if defaults && mode == "limited" {
        for host in DEFAULT_HOSTS {
            println!("  {host} (read-only)");
        }
    }
    if network.allow.is_empty() {
        println!("operator allow entries: none");
    } else {
        println!("operator allow entries:");
        for entry in &network.allow {
            println!(
                "  {} ({})",
                entry.host(),
                if entry.write() {
                    "all methods"
                } else {
                    "read-only"
                }
            );
        }
    }
    println!(
        "request budget: {} MB per task",
        network.max_request_mb.unwrap_or(DEFAULT_MAX_REQUEST_MB)
    );
    Ok(())
}

/// `cruise microvm close <id> --confirm <id>`: the release valve. It frees the
/// record. It never claims the VM is terminated.
fn close(launch_id: &str, confirm: &str) -> Result<()> {
    if launch_id != confirm {
        return Err(other(
            "closing a launch gives no termination proof; repeat the launch id in --confirm to proceed",
        ));
    }
    let store = open_store()?;
    let closed = store
        .operator_close(
            launch_id,
            "released by `cruise microvm close`",
            SystemClock.now(),
        )
        .map_err(|error| other(format!("microVM ledger: {error}")))?;
    let Some(ledger) = closed else {
        return Err(other(format!(
            "launch {launch_id} is held by a live driver; stop that process instead of closing its record"
        )));
    };
    println!("closed {launch_id} as operator-closed");
    match ledger.vm_id {
        Some(vm_id) => println!(
            "warning: VM {vm_id} may still be running; its maximum lifetime ends it, and `cruise microvm reap` no longer tracks this record"
        ),
        None => println!(
            "warning: no VM was identified for this launch; if one was created, its maximum lifetime ends it"
        ),
    }
    Ok(())
}
