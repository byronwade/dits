//! Cherry-pick command - repeat individual commits on the current branch.

use anyhow::{bail, Result};
use console::style;

use super::{
    outcome::{report, summarize, warn_if_detached},
    ResumeSequence,
};
use crate::{commands::workspace::Workspace, store::OperationKind};

/// Repeat `commits` on the current branch, or finish a cherry-pick that
/// stopped.
pub fn cherry_pick(commits: &[String], no_commit: bool, resume: &ResumeSequence) -> Result<()> {
    let workspace = Workspace::open()?;
    let repo = &workspace.repo;
    let kind = OperationKind::CherryPick;
    let outcome = if resume.abort {
        return abort(&workspace, kind);
    } else if resume.skip {
        repo.skip_commit(kind)?
    } else if resume.proceed {
        repo.continue_operation(kind)?
    } else {
        if commits.is_empty() {
            bail!("name at least one commit to repeat");
        }
        let hashes = commits
            .iter()
            .map(|commit| repo.find_revision(commit))
            .collect::<Result<Vec<_>, _>>()?;
        if no_commit {
            for hash in &hashes {
                let result = repo.apply_commit(hash)?;
                println!(
                    "{} Staged the changes of {}",
                    style("✓").green().bold(),
                    style(hash.short()).yellow()
                );
                summarize(&result);
            }
            return Ok(());
        }
        repo.cherry_pick(&hashes)?
    };
    report(&workspace, kind, outcome)?;
    warn_if_detached(&workspace)
}

/// Undo an unfinished operation.
pub fn abort(workspace: &Workspace, kind: OperationKind) -> Result<()> {
    let result = workspace.repo.abort_operation(kind)?;
    println!(
        "{} The {} was aborted. Everything is as it was before.",
        style("✓").green().bold(),
        kind.command()
    );
    summarize(&result);
    Ok(())
}
