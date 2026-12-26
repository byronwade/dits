//! Merge command.

use anyhow::{Context, Result};

use super::{
    outcome::{report, warn_if_detached},
    Resume,
};
use crate::{commands::workspace::Workspace, store::OperationKind};

/// Merge a branch into the current one, or finish a merge that stopped.
pub fn merge(branch: Option<&str>, message: Option<&str>, resume: &Resume) -> Result<()> {
    let workspace = Workspace::open()?;
    let repo = &workspace.repo;
    let kind = OperationKind::Merge;
    if resume.abort {
        return super::cherry_pick::abort(&workspace, kind);
    }
    let outcome = if resume.proceed {
        repo.continue_operation(kind)?
    } else {
        let branch = branch.context("name the branch to merge")?;
        let theirs = repo.find_revision(branch)?;
        let message = match message {
            Some(message) => message.to_string(),
            None => match repo.current_branch()? {
                Some(current) => format!("Merge branch '{branch}' into {current}"),
                None => format!("Merge '{branch}'"),
            },
        };
        repo.merge(&theirs, branch, &message)?
    };
    report(&workspace, kind, outcome)?;
    warn_if_detached(&workspace)
}
