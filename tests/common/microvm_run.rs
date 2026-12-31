//! A `runner: microvm` session run with fake ports, shared by the tests that go
//! through the real application path.
#![allow(dead_code, reason = "each test binary uses a subset")]

use super::microvm_fakes::{DuplexTransport, FixedEndpoint, Frames, Must};
use cruise::application::{ApplicationEvent, ApplicationEventSink};
use cruise::microvm::config::{NetworkConfig, ResolvedMicrovm};
use cruise::microvm::controller::{FakeController, FakeWorld};
use cruise::microvm::ledger::LedgerStore;
use cruise::microvm::session::{LaunchParts, override_slot};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const RUNTIME: &str = env!("CARGO_BIN_EXE_cruise-runtime");
pub const IMAGE: &str = "arn:aws:lambda:us-east-1:000000000000:microvm-image:test";

/// The bin directory of the built `cruise-runtime`, so the fake guest's shell
/// finds the pack commands by name.
fn bin_dir() -> PathBuf {
    Path::new(RUNTIME)
        .parent()
        .must("runtime has a directory")
        .to_path_buf()
}

/// A sink that drops every event. The run's outcome is in the session record.
pub struct Quiet;

impl ApplicationEventSink for Quiet {
    fn send(&self, _: ApplicationEvent) -> cruise::error::Result<()> {
        Ok(())
    }
}

/// The app config that makes a run use the `MicroVM` runner. The region and
/// image are fixed strings: the fake controller never reads them.
pub fn write_microvm_config(home: &Path) {
    let dir = home.join(".config").join("cruise");
    std::fs::create_dir_all(&dir).must("config dir");
    std::fs::write(
        dir.join("config.yaml"),
        format!(
            "runner: microvm\nmicrovm:\n  region: us-east-1\n  imageArn: {IMAGE}\n  egressConnectorArn: arn:aws:lambda:us-east-1:000000000000:network-connector:none\n"
        ),
    )
    .must("write config");
}

fn resolved() -> ResolvedMicrovm {
    ResolvedMicrovm {
        profile: None,
        region: "us-east-1".into(),
        image_arn: IMAGE.into(),
        image_version: None,
        image: IMAGE.into(),
        egress_connector_arn: "arn:aws:lambda:us-east-1:000000000000:network-connector:none".into(),
        network: NetworkConfig::default(),
        max_duration_secs: 3600,
        max_concurrent: 2,
        monthly_budget_usd: None,
    }
}

/// Install fake ports for the next launch. The world is returned so the test
/// can check what the controller ended up holding.
pub fn install_fakes(store_root: &Path, world: Arc<FakeWorld>) -> override_slot::Guard {
    install_fakes_at(
        store_root,
        world,
        &store_root.join("guest-fs"),
        Frames::default(),
    )
}

pub fn install_fakes_at(
    store_root: &Path,
    world: Arc<FakeWorld>,
    guest_root: &Path,
    frames: Frames,
) -> override_slot::Guard {
    let store = LedgerStore::open(&store_root.join("state")).must("ledger opens");
    // The guest's filesystem: its `/workspace` lands here, not on the host repo.
    std::fs::create_dir_all(guest_root).must("guest root");
    let guest_root = guest_root.to_path_buf();
    override_slot::install(move |_resolved| LaunchParts {
        store,
        controller: Arc::new(FakeController::new(world)),
        endpoints: Arc::new(FixedEndpoint),
        transport: Arc::new(DuplexTransport {
            bin_dir: bin_dir(),
            root: Some(guest_root),
            frames,
        }),
        resolved: resolved(),
        cruise: RUNTIME.into(),
    })
}

/// The commit a ref names in the repository, or `None` when it does not exist.
pub fn ref_commit(repo: &Path, reference: &str) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--verify", "--quiet", reference])
        .output()
        .must("git runs");
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}
