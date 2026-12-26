//! Branch management commands.

use anyhow::{bail, Context, Result};
use clap::Args;
use console::style;

use super::{
    checkout::{lone_commit, overwrite_policy, warn_about_lone_commit},
    outcome::summarize,
};
use crate::{
    commands::workspace::Workspace,
    store::{RepoError, Repository},
};

/// Arguments of `dits branch`.
#[derive(Args, Debug)]
pub struct BranchArgs {
    /// Branch name to create or delete
    name:         Option<String>,
    /// Commit where the new branch starts (default: HEAD)
    #[arg(conflicts_with_all = ["delete", "delete_force"])]
    start:        Option<String>,
    /// Delete the branch if another branch contains its commits
    #[arg(short, long, requires = "name", conflicts_with = "delete_force")]
    delete:       bool,
    /// Delete the branch even if that leaves its commits without a name
    #[arg(short = 'D', long = "delete-force", requires = "name")]
    delete_force: bool,
    /// Move the branch if it already exists
    #[arg(short, long, requires = "name", conflicts_with_all = ["delete", "delete_force"])]
    force:        bool,
}

/// List, create, or delete branches.
pub fn branch(args: &BranchArgs) -> Result<()> {
    let repo = Workspace::open()?.repo;
    match args.name.as_deref() {
        None => list_branches(&repo),
        Some(name) if args.delete || args.delete_force => {
            delete_branch(&repo, name, args.delete_force)
        },
        Some(name) => create_branch(&repo, name, args.start.as_deref(), args.force),
    }
}

/// List all branches.
fn list_branches(repo: &Repository) -> Result<()> {
    let current = repo.current_branch()?;
    if current.is_none() {
        if let Some(head) = repo.head()? {
            println!(
                "{} (detached at {})",
                style("*").green().bold(),
                style(head.short()).yellow()
            );
        }
    }
    let branches = repo.list_branches()?;
    if branches.is_empty() {
        println!("No branches yet. The first commit creates one.");
    }
    for branch in branches {
        if Some(&branch) == current.as_ref() {
            println!("{} {}", style("*").green().bold(), style(&branch).green().bold());
        } else {
            println!("  {}", branch);
        }
    }
    Ok(())
}

/// Create a new branch, or move an existing one if that was asked for.
fn create_branch(repo: &Repository, name: &str, start: Option<&str>, force: bool) -> Result<()> {
    let start = match start {
        Some(start) => repo.find_revision(start)?,
        None => repo
            .head()?
            .context("there are no commits yet, so a branch has nothing to point to")?,
    };
    match repo.create_branch_at(name, &start) {
        Ok(()) => {
            println!(
                "{} Created branch '{}' at {}",
                style("✓").green().bold(),
                style(name).cyan(),
                style(start.short()).yellow()
            );
            Ok(())
        },
        Err(RepoError::BranchExists(_)) if force => {
            let previous = repo.redirect_branch(name, &start)?;
            println!(
                "{} Moved branch '{}' from {} to {}",
                style("✓").green().bold(),
                style(name).cyan(),
                style(previous.short()).yellow(),
                style(start.short()).yellow()
            );
            Ok(())
        },
        Err(error) => Err(error.into()),
    }
}

/// Delete a branch.
fn delete_branch(repo: &Repository, name: &str, force: bool) -> Result<()> {
    let tip = repo.refs().get_branch(name)?;
    let existed = if force {
        repo.delete_branch(name)?
    } else {
        repo.delete_merged_branch(name)
            .map_err(|error| match error {
                RepoError::NotMerged(_) => {
                    anyhow::anyhow!("{error} Use \"dits branch -D {name}\" to delete it anyway.")
                },
                other => other.into(),
            })?
    };
    match tip.filter(|_| existed) {
        Some(tip) => println!(
            "{} Deleted branch '{}' (was {})",
            style("✓").green().bold(),
            style(name).cyan(),
            style(tip.short()).yellow()
        ),
        None => bail!("Branch '{name}' not found"),
    }
    Ok(())
}

/// Switch to a branch, creating it first if asked to.
pub fn switch(name: &str, create: bool, force: bool) -> Result<()> {
    let repo = Workspace::open()?.repo;
    let left = lone_commit(&repo)?;
    if create {
        repo.create_branch(name)?;
    } else if !repo.branch_exists(name)? && repo.current_branch()?.as_deref() != Some(name) {
        bail!("Branch '{name}' not found. Create it with: dits switch --create {name}");
    }
    let result = match repo.checkout_branch_with(name, overwrite_policy(force)) {
        Ok(result) => result,
        Err(error) => {
            if create {
                let _ = repo.delete_branch(name);
            }
            return Err(error.into());
        },
    };
    println!("{} Switched to branch '{}'", style("✓").green().bold(), style(name).cyan());
    summarize(&result);
    warn_about_lone_commit(&repo, left)
}
