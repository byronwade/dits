//! Tag management commands.

use anyhow::{bail, Context, Result};
use console::style;

use crate::{commands::workspace::Workspace, store::Repository};

/// How to sort tags when listing.
#[derive(Debug, Clone, Copy, PartialEq, clap::ValueEnum)]
pub enum TagSort {
    /// Alphabetically by name
    Name,
    /// By the date of the tagged commit, newest first
    Created,
    /// By semantic version (v1.0.0, v1.1.0, v1.10.0, v2.0.0, etc.)
    Version,
}

/// List, create, or delete tags.
pub fn tag(name: Option<&str>, commit: Option<&str>, delete: bool, sort: TagSort) -> Result<()> {
    let repo = Workspace::open()?.repo;

    if let Some(tag_name) = name {
        if delete {
            // Delete tag
            delete_tag(&repo, tag_name)?;
        } else {
            // Create tag
            create_tag(&repo, tag_name, commit)?;
        }
    } else {
        // List tags
        list_tags(&repo, sort)?;
    }

    Ok(())
}

/// List all tags.
fn list_tags(repo: &Repository, sort: TagSort) -> Result<()> {
    let mut tags = repo.refs().list_tags()?;

    if tags.is_empty() {
        println!("No tags yet. Create one with: dits tag <name>");
        return Ok(());
    }

    // Sort tags according to the specified sort order
    match sort {
        TagSort::Name => {
            // Already sorted alphabetically by list_tags()
        },
        TagSort::Created => {
            // A tag is only a name for a commit, so the commit supplies the
            // date.
            let mut dated = Vec::with_capacity(tags.len());
            for tag in tags {
                let hash = repo
                    .refs()
                    .get_tag(&tag)?
                    .context("the tag just disappeared")?;
                dated.push((repo.load_commit(&hash)?.timestamp, tag));
            }
            dated.sort_by_key(|(date, _)| std::cmp::Reverse(*date));
            tags = dated.into_iter().map(|(_, tag)| tag).collect();
        },
        TagSort::Version => {
            tags.sort_by(|a, b| compare_semantic_versions(a, b));
        },
    }

    for tag in tags {
        println!("  {}", style(&tag).cyan());
    }

    Ok(())
}

/// Create a new tag at a specific commit (or HEAD).
fn create_tag(repo: &Repository, name: &str, commit_ref: Option<&str>) -> Result<()> {
    // Resolve target commit
    let target_hash = match commit_ref {
        Some(commit) => repo.find_revision(commit)?,
        None => repo.head()?.context("No commits yet - cannot create tag")?,
    };
    repo.create_tag(name, &target_hash)?;

    println!(
        "{} Created tag '{}' at {}",
        style("✓").green().bold(),
        style(name).cyan(),
        &target_hash.to_hex()[..8]
    );

    Ok(())
}

/// Delete a tag.
fn delete_tag(repo: &Repository, name: &str) -> Result<()> {
    let target = repo.refs().get_tag(name)?;
    match target.filter(|_| repo.refs().delete_tag(name).unwrap_or(false)) {
        Some(target) => println!(
            "{} Deleted tag '{}' (was {})",
            style("✓").green().bold(),
            style(name).cyan(),
            style(target.short()).yellow()
        ),
        None => bail!("Tag '{name}' not found"),
    }

    Ok(())
}

/// Compare two tag names using semantic versioning rules.
/// Handles versions like: v1.0.0, v1.10.0, v2.0.0-alpha, etc.
fn compare_semantic_versions(a: &str, b: &str) -> std::cmp::Ordering {
    // Extract version parts from tag names (handle common prefixes like 'v',
    // 'release-')
    let a_version = extract_version_part(a);
    let b_version = extract_version_part(b);

    // Parse semantic version components
    let a_parts = parse_semantic_version(a_version);
    let b_parts = parse_semantic_version(b_version);

    // Compare version components
    for (a_part, b_part) in a_parts.iter().zip(b_parts.iter()) {
        match a_part.cmp(b_part) {
            std::cmp::Ordering::Equal => continue,
            ordering => return ordering,
        }
    }

    // If all compared parts are equal, longer version wins (e.g., 1.0.0 > 1.0)
    a_parts.len().cmp(&b_parts.len())
}

/// Extract the version part from a tag name, handling common prefixes.
fn extract_version_part(tag: &str) -> &str {
    // Handle common version prefixes
    if let Some(v) = tag.strip_prefix('v') {
        v
    } else if let Some(v) = tag.strip_prefix("release-") {
        v
    } else if let Some(v) = tag.strip_prefix("version-") {
        v
    } else {
        tag
    }
}

/// Parse a semantic version string into numeric components.
/// Handles formats like: 1.0.0, 1.10.0-alpha, 2.0.0-beta.1
fn parse_semantic_version(version: &str) -> Vec<u64> {
    version
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|part| part.parse::<u64>().ok())
        .collect()
}
