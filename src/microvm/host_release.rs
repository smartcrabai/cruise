//! The jcode release that runs the model of a `MicroVM` run on this host.
//!
//! The tool boundary depends on how one exact jcode release routes its tools,
//! so only the pinned release may run. Its path comes from the user's own
//! configuration or from Cruise's managed installation, never from a workflow,
//! `PATH` or the environment.

use crate::error::{CruiseError, Result};
use sha2::{Digest as _, Sha256};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::{fs, io};

const PINS: &str = include_str!("../../tests/fixtures/microvm_isolation/jcode.sha256");
/// The release the pins name.
const VERSION: &str = "v1.11.7";

/// A host jcode executable that must match its pinned SHA-256 before it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRelease {
    path: PathBuf,
    /// A test's own digest. Production always uses the pins.
    fixture: Option<String>,
}

impl HostRelease {
    /// The release at `path`, which must be the pinned one for this platform.
    #[must_use]
    pub fn pinned(path: PathBuf) -> Self {
        Self {
            path,
            fixture: None,
        }
    }

    /// A stand-in for the release, checked against `sha256`. Only tests of this
    /// repository call it; no configuration reaches it.
    #[doc(hidden)]
    #[must_use]
    pub fn fixture(path: PathBuf, sha256: String) -> Self {
        Self {
            path,
            fixture: Some(sha256),
        }
    }

    /// The release named by `microvm.host_jcode`, or else the one that
    /// `cruise install jcode` installed.
    pub(crate) fn locate() -> Result<Self> {
        if let Some(release) = super::session::override_slot::host_release() {
            return Ok(release);
        }
        let config = crate::app_config::AppConfig::load_runtime()?.microvm;
        config.validate()?;
        if let Some(path) = config.host_jcode {
            return Ok(Self::pinned(path));
        }
        managed().map(Self::pinned).ok_or_else(|| {
            CruiseError::Other(format!(
                "runner: microvm runs the model on this host with jcode {VERSION}, and that release was not found; download it and set microvm.host_jcode to its absolute path in the app configuration"
            ))
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Check the executable and return it with its canonical path.
    pub(crate) fn verify(&self) -> std::result::Result<Self, String> {
        let path = fs::canonicalize(&self.path)
            .map_err(|error| format!("cannot resolve MicroVM host jcode executable: {error}"))?;
        if let Some(digest) = &self.fixture {
            check(&path, "fixture", digest)?;
        } else {
            let asset = match (std::env::consts::OS, std::env::consts::ARCH) {
                ("macos", "aarch64") => "jcode-macos-aarch64",
                ("macos", "x86_64") => "jcode-macos-x86_64",
                ("linux", "aarch64") => "jcode-linux-aarch64",
                ("linux", "x86_64") => "jcode-linux-x86_64",
                _ => {
                    return Err(
                        "MicroVM mode has no pinned host jcode release for this platform".into(),
                    );
                }
            };
            check(&path, asset, pin(asset)?)?;
            if asset == "jcode-linux-x86_64" {
                check(
                    &companion(&path),
                    "jcode-linux-x86_64.bin",
                    pin("jcode-linux-x86_64.bin")?,
                )?;
            }
        }
        Ok(Self {
            path,
            fixture: self.fixture.clone(),
        })
    }

    /// Copy the executable into the private directory `stage` and check the
    /// copy, so nothing can replace it between the check and its start.
    pub(crate) fn copy_into(&self, stage: &Path) -> std::result::Result<Self, String> {
        let stage_error = |error| format!("cannot stage MicroVM host jcode release: {error}");
        let name = self
            .path
            .file_name()
            .ok_or("missing MicroVM host jcode filename")?;
        let staged = stage.join(name);
        copy_executable(&self.path, &staged).map_err(stage_error)?;
        if self.fixture.is_none() && cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            copy_executable(&companion(&self.path), &companion(&staged)).map_err(stage_error)?;
        }
        Self {
            path: staged,
            fixture: self.fixture.clone(),
        }
        .verify()
    }
}

/// The Linux x86-64 release is a launcher beside the executable it starts.
fn companion(path: &Path) -> PathBuf {
    let mut companion = path.as_os_str().to_os_string();
    companion.push(".bin");
    companion.into()
}

fn copy_executable(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::copy(source, destination)?;
    fs::set_permissions(destination, fs::Permissions::from_mode(0o700))
}

fn pin(name: &str) -> std::result::Result<&'static str, String> {
    PINS.lines()
        .filter_map(|line| line.split_once("  "))
        .find_map(|(digest, filename)| (filename == name).then_some(digest))
        .ok_or_else(|| format!("missing MicroVM host jcode SHA-256 pin for {name}"))
}

fn check(file: &Path, name: &str, expected: &str) -> std::result::Result<(), String> {
    let digest = digest(file)
        .map_err(|error| format!("cannot verify MicroVM host jcode artifact {name}: {error}"))?;
    if digest != expected {
        return Err(format!("MicroVM host jcode SHA-256 mismatch for {name}"));
    }
    Ok(())
}

fn digest(file: &Path) -> io::Result<String> {
    if !fs::metadata(file)?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut file = fs::File::open(file)?;
    let mut hasher = Sha256::new();
    let mut chunk = [0; 16 * 1024];
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
    }
    Ok(crate::http_download::hex_digest(&hasher.finalize()))
}

/// Cruise's own installation. The override variable and `PATH` are left out:
/// both can be set by whoever starts Cruise in a repository.
fn managed() -> Option<PathBuf> {
    use crate::provider_install::{Provider, resolve, target};
    let root = crate::paths::data_dir().ok()?;
    let key = target::detect_target_key(Provider::Jcode).ok()?;
    resolve::resolve_in_impl(Provider::Jcode, None, &root, &[], key, false)
        .ok()
        .map(|resolved| resolved.program)
}
