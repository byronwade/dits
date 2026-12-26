//! Show command - display commit details.

use std::collections::HashSet;

use anyhow::Result;
use console::style;

use crate::{
    commands::workspace::Workspace,
    core::{FileMode, Hash, Manifest, TreeChange, TreeChanges},
    util::{format_bytes, format_size_change},
};

/// Show a commit and what it changed.
pub fn show(
    object: &str,
    stat: bool,
    name_only: bool,
    name_status: bool,
    no_patch: bool,
) -> Result<()> {
    let repo = Workspace::open()?.repo;
    let commit = repo.load_commit(&repo.find_revision(object)?)?;

    println!("{} {}", style("commit").yellow(), style(commit.hash.to_hex()).yellow());
    let parents: Vec<Hash> = commit.all_parents();
    if !parents.is_empty() {
        let label = if parents.len() > 1 {
            "Merge: "
        } else {
            "Parent:"
        };
        let short: Vec<String> = parents.iter().map(Hash::short).collect();
        println!("{label} {}", short.join(" "));
    }
    println!("Author: {} <{}>", commit.author.name, commit.author.email);
    println!("Date:   {}", commit.timestamp.format("%a %b %d %H:%M:%S %Y %z"));
    println!();
    for line in commit.message.lines() {
        println!("    {line}");
    }
    println!();
    if no_patch {
        return Ok(());
    }

    let new = repo.load_manifest(&commit.manifest)?;
    let old = match parents.first() {
        Some(parent) => repo.manifest_of(parent)?,
        None => Manifest::new(),
    };
    let changes = TreeChanges::between(&old, &new);
    if parents.len() > 1 {
        println!("{}", style("Changes compared with the first parent:").bold());
    } else if !name_only {
        println!("{}", style("Changed files:").bold());
    }
    if name_only {
        for change in &changes.0 {
            println!("{}", change.path);
        }
    } else if name_status {
        for change in &changes.0 {
            println!("{}\t{}", letter(change), names(change, "\t"));
        }
    } else {
        print_changes(&changes);
        if stat {
            print_totals(&changes);
        }
    }
    Ok(())
}

fn letter(change: &TreeChange) -> console::StyledObject<char> {
    let letter = style(change.letter());
    match change.letter() {
        'A' => letter.green(),
        'D' => letter.red(),
        'R' => letter.cyan(),
        _ => letter.yellow(),
    }
}

fn names(change: &TreeChange, separator: &str) -> String {
    match change.from {
        Some(from) => format!("{from}{separator}{}", change.path),
        None => change.path.to_string(),
    }
}

/// One line per changed file: what happened, and how much of it is new.
pub fn print_changes(changes: &TreeChanges) {
    for change in &changes.0 {
        let detail = match (change.old, change.new) {
            (None, Some(new)) => format!("{} (new file)", format_bytes(new.size)),
            (Some(_), None) => "(deleted)".to_string(),
            (Some(_), Some(new)) if change.from.is_some() => {
                format!("{} (moved)", format_bytes(new.size))
            },
            (Some(_), Some(new)) if change.is_mode_only() => match new.mode {
                FileMode::Executable => "now executable".to_string(),
                _ => "no longer executable".to_string(),
            },
            (Some(old), Some(new)) => {
                let known: HashSet<Hash> = old.chunks.iter().map(|chunk| chunk.hash).collect();
                let fresh: Vec<u64> = new
                    .chunks
                    .iter()
                    .filter(|chunk| !known.contains(&chunk.hash))
                    .map(|chunk| chunk.size)
                    .collect();
                let mut detail = format_size_change(new.size, old.size);
                if !new.chunks.is_empty() {
                    detail.push_str(&format!(
                        ", {} of {} chunks new ({})",
                        fresh.len(),
                        new.chunks.len(),
                        format_bytes(fresh.iter().sum())
                    ));
                }
                detail
            },
            (None, None) => continue,
        };
        println!(" {} {} | {detail}", letter(change), style(names(change, " -> ")).cyan());
    }
}

fn print_totals(changes: &TreeChanges) {
    let count = |letters: &str| {
        changes
            .0
            .iter()
            .filter(|change| letters.contains(change.letter()))
            .count()
    };
    println!();
    println!(
        " {} file(s) changed: {} added, {} modified, {} deleted, {} moved",
        changes.0.len(),
        style(count("A")).green(),
        style(count("M")).yellow(),
        style(count("D")).red(),
        style(count("R")).cyan()
    );
}
