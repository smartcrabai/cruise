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
}

#[derive(clap::Args, Debug)]
pub struct PackTreeArgs {
    /// Guest repository whose workspace tree is computed.
    #[arg(long)]
    workspace: PathBuf,
}

/// Run one pack command in the guest. Returns the process exit code.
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
            Ok(serde_json::json!({
                "tree": result.tree,
                "sha256": result.sha256,
                "bytes": result.pack.len(),
            })
            .to_string())
        }
        PackCommand::Tree(tree) => crate::trusted_git::worktree_tree(&tree.workspace),
    }
}
