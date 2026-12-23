//! `cruise trust`. Runs in the calling process: typing the command is the consent.

use std::path::{Path, PathBuf};

use crate::cli::TrustArgs;
use crate::error::Result;
use crate::trust::{self, text};

fn line(key: &str, path: &Path) -> String {
    text(key).replace("{path}", &path.display().to_string())
}

pub(crate) fn run(args: &TrustArgs) -> Result<()> {
    if args.list {
        return list();
    }
    if args.show {
        return show();
    }
    let paths: Vec<PathBuf> = if args.paths.is_empty() {
        vec![trust::default_target()?]
    } else {
        args.paths.clone()
    };
    for path in paths {
        if args.untrust {
            let (path, removed) = trust::remove(&path)?;
            println!(
                "{}",
                line(if removed { "removed" } else { "not_recorded" }, &path)
            );
            if removed {
                println!("{}", text("not_stopped"));
            }
        } else {
            let path = trust::add(&path)?;
            println!("{}", line("added", &path));
            let files = trust::ai_settings(&path, trust::git_root(&path).as_deref());
            if !files.is_empty() {
                println!("{}", text("files").replace("{files}", &files.join(", ")));
            }
            println!("{}", text("warning"));
        }
    }
    Ok(())
}

fn show() -> Result<()> {
    let cwd = std::env::current_dir()?.canonicalize()?;
    let records = trust::records()?;
    let status = if trust::inspect(Some(&cwd))?.is_some() {
        "status_untrusted"
    } else if trust::ai_settings(&cwd, trust::git_root(&cwd).as_deref()).is_empty() {
        "status_not_needed"
    } else {
        "status_trusted"
    };
    println!("{}: {}", cwd.display(), text(status));
    for dir in cwd.ancestors() {
        for record in records.iter().filter(|record| record.path == dir) {
            println!("  {}", entry(record));
        }
    }
    Ok(())
}

fn entry(record: &trust::Record) -> String {
    let status = if record.still_matches() {
        "status_trusted"
    } else {
        "stale"
    };
    format!("{}: {}", record.path.display(), text(status))
}

fn list() -> Result<()> {
    let records = trust::records()?;
    if records.is_empty() {
        println!("{}", text("empty"));
    }
    for record in &records {
        println!("{}", entry(record));
    }
    Ok(())
}
