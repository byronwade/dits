//! Check out commits or branches.

use anyhow::{Context, Result};
use console::style;
use dits::proxy::{ProxyStore, VariantType};

use super::outcome::{summarize, warn_if_detached};
use crate::{
    commands::workspace::Workspace,
    core::Hash,
    store::{OverwritePolicy, Repository},
    util::format_bytes,
};

/// Checkout mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CheckoutMode {
    /// Restore the original files
    #[value(alias = "original")]
    Full,
    /// Restore proxy files where available
    #[value(alias = "proxies")]
    Proxy,
}

/// The policy selected by a command's `--force` flag.
pub fn overwrite_policy(force: bool) -> OverwritePolicy {
    if force {
        OverwritePolicy::Discard
    } else {
        OverwritePolicy::Preserve
    }
}

/// Check out a branch or commit.
pub fn checkout(target: &str, mode: CheckoutMode, force: bool) -> Result<()> {
    let workspace = Workspace::open()?;
    let repo = &workspace.repo;
    let policy = overwrite_policy(force);
    let suffix = match mode {
        CheckoutMode::Full => "",
        CheckoutMode::Proxy => " (proxy mode)",
    };

    let left = lone_commit(repo)?;
    let result = if matches!(target, "HEAD" | "@") {
        // Brings back missing files. The current branch stays checked out.
        let head = repo
            .head()?
            .context("HEAD does not point to a commit yet (no commits in this repository)")?;
        let result = repo.checkout_head(policy)?;
        println!(
            "{} HEAD is now at {}{suffix}",
            style("✓").green().bold(),
            style(head.short()).yellow()
        );
        result
    } else if is_branch(repo, target)? {
        let result = repo.checkout_branch_with(target, policy)?;
        println!(
            "{} Switched to branch '{}'{suffix}",
            style("✓").green().bold(),
            style(target).cyan()
        );
        result
    } else {
        let hash = repo.find_revision(target)?;
        let commit = repo.load_commit(&hash)?;
        let result = repo.checkout_with(&hash, policy)?;
        println!(
            "{} HEAD is now at {} {}{suffix}",
            style("✓").green().bold(),
            style(hash.short()).yellow(),
            commit.message.lines().next().unwrap_or("")
        );
        result
    };
    summarize(&result);
    if mode == CheckoutMode::Proxy {
        let (replaced, saved) = apply_proxy_checkout(repo)?;
        if replaced > 0 {
            println!(
                "  {} video(s) replaced with proxies (saved {})",
                style(replaced).cyan(),
                format_bytes(saved)
            );
        }
    }
    warn_about_lone_commit(repo, left)?;
    warn_if_detached(&workspace)
}

fn is_branch(repo: &Repository, name: &str) -> Result<bool> {
    Ok(crate::store::validate_ref_name(name).is_ok()
        && (repo.branch_exists(name)? || repo.current_branch()?.as_deref() == Some(name)))
}

/// The detached commit that is checked out, if no branch or tag contains it.
pub fn lone_commit(repo: &Repository) -> Result<Option<Hash>> {
    if repo.current_branch()?.is_some() {
        return Ok(None);
    }
    let Some(head) = repo.head()? else {
        return Ok(None);
    };
    Ok((!repo.is_named(&head)?).then_some(head))
}

/// Tell the user how to get back to a commit that nothing else refers to.
pub fn warn_about_lone_commit(repo: &Repository, left: Option<Hash>) -> Result<()> {
    if let Some(hash) = left.filter(|hash| repo.head().ok().flatten() != Some(*hash)) {
        println!(
            "{} No branch or tag contains the commit you left. Keep it with \"dits branch <name> \
             {}\".",
            style("!").yellow().bold(),
            hash.short()
        );
    }
    Ok(())
}

/// Apply proxy checkout - replace video files with their proxies where
/// available. Returns (files_replaced, bytes_saved).
fn apply_proxy_checkout(repo: &Repository) -> Result<(usize, u64)> {
    let proxy_store = ProxyStore::new(repo.dits_dir());

    // Get HEAD manifest to find video files
    let head = match repo.head()? {
        Some(h) => h,
        None => return Ok((0, 0)),
    };
    let commit = repo.load_commit(&head)?;
    let manifest = repo.load_manifest(&commit.manifest)?;

    let video_extensions = ["mp4", "mov", "mkv", "avi", "mxf", "m4v", "webm"];

    let mut files_replaced = 0;
    let mut bytes_saved: u64 = 0;

    for (path, entry) in manifest.entries.iter() {
        let path_lower = path.to_lowercase();
        if !video_extensions.iter().any(|ext| path_lower.ends_with(ext)) {
            continue;
        }

        // Look for a proxy variant for this file
        // Try different resolutions in order of preference
        let variant_types = [
            VariantType::Proxy1080p,
            VariantType::Proxy720p,
            VariantType::Proxy540p,
            VariantType::ProxyHalf,
            VariantType::ProxyQuarter,
        ];

        for variant_type in &variant_types {
            if let Ok(Some(variant)) = proxy_store.load(&entry.content_hash, *variant_type) {
                // Found a proxy - load and write it
                if let Ok(Some(proxy_data)) = proxy_store.load_data(&variant.content_hash) {
                    let file_path = repo.resolve_worktree_path(path)?;
                    let original_size = entry.size;

                    // Write proxy in place of original
                    if let Err(e) = std::fs::write(&file_path, &proxy_data) {
                        eprintln!("  Warning: Failed to write proxy for {}: {}", path, e);
                        continue;
                    }

                    files_replaced += 1;
                    if original_size > proxy_data.len() as u64 {
                        bytes_saved += original_size - proxy_data.len() as u64;
                    }
                }
                break; // Found a proxy, don't try other resolutions
            }
        }
    }

    Ok((files_replaced, bytes_saved))
}
