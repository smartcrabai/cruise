//! Guest-side pack commands. They run inside the VM through a tunnel bash
//! call, so their only input is files and argv and their only output is one
//! line on stdout. Errors go to stderr with a nonzero exit, and no error
//! repeats pack contents.

use crate::microvm::pack::{self, BaseSnapshot};
use std::io::Write as _;
use std::path::PathBuf;

#[derive(clap::Args, Debug)]
pub struct PackArgs {
    #[command(subcommand)]
    pub command: PackCommand,
}

#[derive(clap::Subcommand, Debug)]
pub enum PackCommand {
    /// Load a base pack into an empty destination and print its tree.
    Unpack(PackUnpackArgs),
    /// Record the workspace as a tree and write the export pack to a file.
    Export(PackExportArgs),
    /// Print the tree object id of the workspace's current contents.
    Tree(PackTreeArgs),
    /// Assemble the base64 parts of a transfer, verify the digest, write the pack.
    Assemble(PackAssembleArgs),
}

#[derive(clap::Args, Debug)]
pub struct PackUnpackArgs {
    /// Guest directory that becomes the repository. It must not exist yet as a
    /// non-directory.
    #[arg(long)]
    dest: PathBuf,
    /// The pinned base commit the pack must hold.
    #[arg(long)]
    base_commit: String,
    /// File the pack is read from.
    #[arg(long)]
    pack: PathBuf,
}

#[derive(clap::Args, Debug)]
pub struct PackExportArgs {
    /// Guest repository whose workspace is exported.
    #[arg(long)]
    workspace: PathBuf,
    /// The pinned base commit the export is diffed against.
    #[arg(long)]
    base_commit: String,
    /// File the pack of new objects is written to.
    #[arg(long)]
    out: PathBuf,
    /// Write the base64 of the pack here when given.
    #[arg(long)]
    base64_out: Option<PathBuf>,
}

#[derive(clap::Args, Debug)]
pub struct PackTreeArgs {
    /// Guest repository whose workspace tree is computed.
    #[arg(long)]
    workspace: PathBuf,
}

/// Run one pack command in the guest. Returns the process exit code.
#[derive(clap::Args, Debug)]
pub struct PackAssembleArgs {
    /// Directory holding the pack.b64.partNNNN files.
    #[arg(long)]
    scratch: PathBuf,
    /// File the assembled pack is written to.
    #[arg(long)]
    out: PathBuf,
    /// Expected digest of the assembled pack.
    #[arg(long)]
    sha256: String,
}

#[must_use]
pub fn run(args: &PackArgs) -> i32 {
    match execute(args) {
        Ok(line) => {
            // stdout carries the tunnel's structured result; nothing else may write it.
            let mut stdout = std::io::stdout().lock();
            if writeln!(stdout, "{line}").is_err() {
                return 1;
            }
            0
        }
        Err(error) => {
            eprintln!("cruise: microVM pack command failed: {error}");
            1
        }
    }
}

fn execute(args: &PackArgs) -> crate::error::Result<String> {
    match &args.command {
        PackCommand::Unpack(unpack) => {
            let pack_bytes = std::fs::read(&unpack.pack).map_err(|error| {
                crate::error::CruiseError::Other(format!("cannot read the pack file: {error}"))
            })?;
            let base = BaseSnapshot {
                commit: unpack.base_commit.clone(),
                // `unpack_base` needs the commit only; the tree is verified by
                // the host against its own pin.
                tree: String::new(),
            };
            let tree = pack::unpack_base(&unpack.dest, &base, &pack_bytes)?;
            Ok(tree)
        }
        PackCommand::Export(export) => {
            let base = BaseSnapshot {
                commit: export.base_commit.clone(),
                tree: crate::trusted_git::rev_parse_tree(&export.workspace, &export.base_commit)?,
            };
            let result = pack::export_workspace(&export.workspace, &base)?;
            std::fs::write(&export.out, &result.pack).map_err(|error| {
                crate::error::CruiseError::Other(format!("cannot write the export pack: {error}"))
            })?;
            if let Some(base64_out) = &export.base64_out {
                use base64::{Engine as _, engine::general_purpose::STANDARD};
                std::fs::write(base64_out, STANDARD.encode(&result.pack)).map_err(|error| {
                    crate::error::CruiseError::Other(format!(
                        "cannot write the base64 export: {error}"
                    ))
                })?;
            }
            Ok(serde_json::json!({
                "tree": result.tree,
                "sha256": result.sha256,
                "bytes": result.pack.len(),
            })
            .to_string())
        }
        PackCommand::Tree(tree) => crate::trusted_git::worktree_tree(&tree.workspace),
        PackCommand::Assemble(assemble) => assemble_parts(assemble),
    }
}

/// Concatenate the base64 part files of a transfer in name order, decode them
/// into the pack file, and verify the digest. The shell never sees a pipe, a
/// redirect or a glob this way: the transfer survives the worker's command
/// safety analysis, which refuses exactly those shapes.
fn assemble_parts(args: &PackAssembleArgs) -> crate::error::Result<String> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let other = crate::error::CruiseError::Other;
    let mut parts = Vec::new();
    let entries = std::fs::read_dir(&args.scratch)
        .map_err(|error| other(format!("cannot read the transfer scratch: {error}")))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| other(format!("cannot read a scratch entry: {error}")))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("pack.b64.part") {
            parts.push(entry.path());
        }
    }
    parts.sort();
    if parts.is_empty() {
        return Err(other("the transfer scratch has no parts".into()));
    }
    let mut encoded = String::new();
    for part in &parts {
        encoded.push_str(
            &std::fs::read_to_string(part)
                .map_err(|error| other(format!("cannot read a pack part: {error}")))?,
        );
    }
    let bytes = STANDARD
        .decode(encoded.trim())
        .map_err(|error| other(format!("the assembled base64 is invalid: {error}")))?;
    std::fs::write(&args.out, &bytes)
        .map_err(|error| other(format!("cannot write the assembled pack: {error}")))?;
    let sha256 = pack::sha256_hex(&bytes);
    if sha256 != args.sha256 {
        return Err(other(format!(
            "the assembled pack digest {sha256} is not the expected {}",
            args.sha256
        )));
    }
    Ok(sha256)
}
