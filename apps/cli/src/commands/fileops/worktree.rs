//! Worktree command - Manage multiple working trees.
//!
//! This command allows managing multiple working trees attached to the same
//! repository.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::store::{Repository, WorkingTree};

fn repository() -> Result<Repository> {
    Repository::open_read_only(Path::new(".")).context("Not in a Dits repository")
}

pub fn list() -> Result<Vec<WorkingTree>> {
    repository()?.registered_trees()
}

pub fn add(path: &str, branch: Option<&str>, force: bool) -> Result<PathBuf> {
    repository()?.add_working_tree(Path::new(path), branch, force)
}

pub fn remove(path: &str, force: bool) -> Result<()> {
    repository()?.remove_working_tree(Path::new(path), force)?;
    if !force {
        println!("Detached {}. Working files have been preserved.", path);
    }
    Ok(())
}

pub fn lock(path: &str, reason: Option<&str>) -> Result<()> {
    repository()?.set_working_tree_lock(Path::new(path), Some(reason.unwrap_or("")))?;
    println!("Locked working tree '{path}'");
    Ok(())
}
pub fn unlock(path: &str) -> Result<()> {
    repository()?.set_working_tree_lock(Path::new(path), None)?;
    println!("Unlocked working tree '{path}'");
    Ok(())
}
pub fn prune(dry_run: bool) -> Result<Vec<PathBuf>> {
    repository()?.prune_working_trees(dry_run)
}

/// Print worktree list
pub fn print_list(worktrees: &[WorkingTree], verbose: bool) {
    for wt in worktrees {
        let status = if wt.lock_reason.is_some() {
            " (locked)"
        } else if wt.absent {
            " (prunable)"
        } else {
            ""
        };

        if verbose {
            println!("worktree {}", wt.path.display());
            println!("HEAD       {}", wt.head);
            if wt.main {
                println!("           (main worktree)");
            }
            if wt.lock_reason.is_some() {
                if let Some(reason) = &wt.lock_reason {
                    println!("locked     {}", reason);
                } else {
                    println!("locked");
                }
            }
            println!();
        } else {
            println!("{} {}{}", wt.path.display(), wt.head, status);
        }
    }
}
