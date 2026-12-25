//! Create a commit.

use anyhow::{bail, Context, Result};
use console::style;

use crate::{
    commands::{branching::warn_if_detached, workspace::Workspace},
    core::FileStatus,
    store::RepoError,
};

/// Create a commit from staged changes.
pub fn commit(message: Option<&str>) -> Result<()> {
    let workspace = Workspace::open()?;
    let repo = &workspace.repo;
    let operation = repo.operation()?;
    let message = match (message, &operation) {
        (Some(message), _) => message.to_string(),
        (None, Some(operation)) => operation.message.clone(),
        (None, None) => bail!("a message is required: dits commit -m \"<message>\""),
    };
    if message.trim().is_empty() {
        bail!("the commit message is empty");
    }

    let files_committed = repo
        .load_index()?
        .entries
        .values()
        .filter(|entry| entry.status != FileStatus::Unchanged)
        .count();
    let commit = match repo.commit(&message) {
        Err(RepoError::NothingToCommit) => {
            bail!("Nothing to commit (use \"dits add\" to stage changes)")
        },
        result => result?,
    };
    println!(
        "{} [{}] {}",
        style("✓").green().bold(),
        style(commit.short_hash()).yellow(),
        message.lines().next().unwrap_or("")
    );
    println!("  {files_committed} file(s) committed");
    if let Some(operation) = repo.operation().context("reading the remaining steps")? {
        println!(
            "  {} more commit(s) to apply: dits {} --continue",
            operation.remaining.len(),
            operation.kind.command()
        );
    }
    warn_if_detached(&workspace)
}
