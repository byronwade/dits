//! Manage the current working tree's sparse selection.
use anyhow::{ensure, Result};

use crate::commands::workspace::Workspace;

pub fn init(_cone: bool) -> Result<()> {
    let mut workspace = Workspace::open_read_only()?;
    let _lock = workspace.repo.lock()?;
    ensure!(workspace.repo.sparse_patterns()?.is_none(), "sparse checkout is already enabled");
    workspace.repo.set_sparse_patterns(Some("/*\n"))?;
    println!(
        "Sparse checkout initialized. Use 'dits sparse-checkout set <paths>' to select files."
    );
    Ok(())
}

fn update(patterns: &[String], cone: bool, append: bool) -> Result<()> {
    ensure!(!patterns.is_empty(), "at least one sparse pattern is required");
    let mut workspace = Workspace::open_read_only()?;
    let _lock = workspace.repo.lock()?;
    let mut lines: Vec<String> = if append {
        workspace
            .repo
            .sparse_patterns()?
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    } else {
        Vec::new()
    };
    for pattern in patterns {
        ensure!(
            !pattern.contains(['\n', '\r', '\0']) && !pattern.trim().is_empty(),
            "invalid sparse pattern"
        );
        let line = if cone {
            let path = workspace.path(pattern)?;
            if path == "." {
                "/*".to_string()
            } else {
                format!("/{}/", globset::escape(&path))
            }
        } else {
            pattern.clone()
        };
        lines.push(line);
    }
    workspace
        .repo
        .set_sparse_patterns(Some(&format!("{}\n", lines.join("\n"))))?;
    println!("Sparse checkout updated.");
    Ok(())
}

pub fn set(patterns: &[String], cone: bool) -> Result<()> {
    update(patterns, cone, false)
}

pub fn add(patterns: &[String], cone: bool) -> Result<()> {
    update(patterns, cone, true)
}

pub fn list() -> Result<Vec<String>> {
    Ok(Workspace::open_read_only()?
        .repo
        .sparse_patterns()?
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(String::from)
        .collect())
}

pub fn disable() -> Result<()> {
    Workspace::open_read_only()?
        .repo
        .set_sparse_patterns(None)?;
    println!("Sparse checkout disabled.");
    Ok(())
}

pub fn is_enabled() -> Result<bool> {
    Ok(Workspace::open_read_only()?
        .repo
        .sparse_patterns()?
        .is_some())
}

pub fn print_status() -> Result<()> {
    if is_enabled()? {
        println!("Sparse checkout is enabled");
        for pattern in list()? {
            println!("  {pattern}");
        }
    } else {
        println!("Sparse checkout is not enabled");
    }
    Ok(())
}
