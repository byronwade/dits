//! Rebase command - repeat a branch's commits on top of another commit.

use anyhow::{Context, Result};

use super::{cherry_pick::abort, outcome::report, ResumeSequence};
use crate::{commands::workspace::Workspace, store::OperationKind};

/// Rebase the current branch, or finish a rebase that stopped.
pub fn rebase(upstream: Option<&str>, onto: Option<&str>, resume: &ResumeSequence) -> Result<()> {
    let workspace = Workspace::open()?;
    let repo = &workspace.repo;
    let kind = OperationKind::Rebase;
    let outcome = if resume.abort {
        return abort(&workspace, kind);
    } else if resume.skip {
        repo.skip_commit(kind)?
    } else if resume.proceed {
        repo.continue_operation(kind)?
    } else {
        let upstream = repo.find_revision(upstream.context("name the branch to rebase onto")?)?;
        let onto = match onto {
            Some(onto) => repo.find_revision(onto)?,
            None => upstream,
        };
        repo.rebase(&upstream, &onto)?
    };
    report(&workspace, kind, outcome)
}
