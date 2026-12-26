//! Stash command - set uncommitted changes aside and bring them back.

use anyhow::{bail, Result};
use console::style;

use super::outcome::summarize;
use crate::{
    commands::{core::show::print_changes, workspace::Workspace},
    core::TreeChanges,
    store::{RepoError, StashEntry},
};

/// Save, apply, list, show, or drop stashed changes.
pub fn stash(action: Option<&str>, message: Option<&str>, position: Option<usize>) -> Result<()> {
    let workspace = Workspace::open()?;
    let repo = &workspace.repo;
    let action = action.unwrap_or("push");
    if message.is_some() && !matches!(action, "push" | "save") {
        bail!("a message can only be given when changes are stashed");
    }
    let position = position.unwrap_or(0);
    match action {
        "push" | "save" => match repo.stash_push(message)? {
            Some(entry) => {
                println!("{} Stashed changes: {}", style("✓").green().bold(), describe(&entry))
            },
            None => println!("{} No local changes to save", style("!").yellow().bold()),
        },
        "pop" | "apply" => {
            let result = if action == "pop" {
                repo.stash_pop(position)?
            } else {
                repo.stash_apply(position)?
            };
            println!("{} Applied stash@{{{position}}}", style("✓").green().bold());
            summarize(&result);
        },
        "list" => {
            let stashes = repo.stashes()?.entries;
            if stashes.is_empty() {
                println!("{}", style("No stashes").dim());
            }
            for (position, entry) in stashes.iter().enumerate() {
                println!(
                    "stash@{{{position}}}: {} ({})",
                    describe(entry),
                    style(entry.timestamp.format("%Y-%m-%d %H:%M")).dim()
                );
            }
        },
        "show" => {
            let stashes = repo.stashes()?.entries;
            let entry = stashes
                .get(position)
                .ok_or(RepoError::NoSuchStash(position))?;
            println!("stash@{{{position}}}: {}", describe(entry));
            let trees = repo.stashed_trees(entry)?;
            for (title, old, new) in [
                ("Staged changes:", &trees.base, &trees.index),
                ("Other changes:", &trees.index, &trees.worktree),
            ] {
                let changes = TreeChanges::between(old, new);
                if !changes.is_empty() {
                    println!("\n{title}");
                    print_changes(&changes);
                }
            }
        },
        "drop" => {
            let entry = repo.stash_drop(position)?;
            println!(
                "{} Dropped stash@{{{position}}}: {}",
                style("✓").green().bold(),
                describe(&entry)
            );
        },
        "clear" => {
            let count = repo.stash_clear()?;
            println!("{} Dropped {count} stash(es)", style("✓").green().bold());
        },
        other => {
            bail!(
                "unknown stash action '{other}'. Use push, pop, apply, list, show, drop, or clear."
            )
        },
    }
    Ok(())
}

fn describe(entry: &StashEntry) -> String {
    let place = match (&entry.branch, &entry.base_commit) {
        (Some(branch), Some(base)) => format!("on {branch} at {}", base.short()),
        (Some(branch), None) => format!("on {branch}"),
        (None, Some(base)) => format!("at {}", base.short()),
        (None, None) => "before the first commit".to_string(),
    };
    match &entry.message {
        Some(message) => format!("{message} ({place})"),
        None => format!("changes {place}"),
    }
}
