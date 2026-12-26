//! Reflog command - show reference history.

use anyhow::Result;
use console::style;

use crate::commands::workspace::Workspace;

/// Show where a branch or `HEAD` pointed before.
pub fn reflog(ref_name: Option<&str>, limit: usize) -> Result<()> {
    let repo = Workspace::open()?.repo;
    let name = ref_name.unwrap_or("HEAD");
    let log = repo.reflog(name)?;
    if log.entries.is_empty() {
        println!("No entries in reflog for {name}");
    }
    for (position, entry) in log.entries.iter().take(limit).enumerate() {
        println!("{} {name}@{{{position}}}: {}", style(entry.hash.short()).yellow(), entry.action);
    }
    Ok(())
}
