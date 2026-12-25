//! Check out commits or branches.

use anyhow::{Context, Result};
use console::style;
use dits::proxy::ProxyStore;

use super::outcome::{summarize, warn_if_detached};
use crate::{
    commands::workspace::Workspace,
    core::Hash,
    store::{OverwritePolicy, Repository},
};

/// Checkout mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CheckoutMode {
    /// Restore the original files
    #[value(alias = "original")]
    Full,
    /// Export cached proxies to a separate view without moving HEAD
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
    if mode == CheckoutMode::Proxy {
        let workspace = Workspace::open_read_only()?;
        let repo = &workspace.repo;
        let _guard = repo.lock()?;
        let commit = repo.load_commit(&repo.find_revision(target)?)?;
        let tree = repo.load_manifest(&commit.manifest)?;
        let (view, count) = ProxyStore::new(repo.dits_dir()).export_view(&tree)?;
        println!("Exported {count} proxy file(s) to {}", view.display());
        println!("HEAD, staged files and working files are unchanged.");
        return Ok(());
    }
    let workspace = Workspace::open()?;
    let repo = &workspace.repo;
    let policy = overwrite_policy(force);
    let left = lone_commit(repo)?;
    let result = if matches!(target, "HEAD" | "@") {
        // Brings back missing files. The current branch stays checked out.
        let head = repo
            .head()?
            .context("HEAD does not point to a commit yet (no commits in this repository)")?;
        let result = repo.checkout_head(policy)?;
        println!("{} HEAD is now at {}", style("✓").green().bold(), style(head.short()).yellow());
        result
    } else if is_branch(repo, target)? {
        let result = repo.checkout_branch_with(target, policy)?;
        println!("{} Switched to branch '{}'", style("✓").green().bold(), style(target).cyan());
        result
    } else {
        let hash = repo.find_revision(target)?;
        let commit = repo.load_commit(&hash)?;
        let result = repo.checkout_with(&hash, policy)?;
        println!(
            "{} HEAD is now at {} {}",
            style("✓").green().bold(),
            style(hash.short()).yellow(),
            commit.message.lines().next().unwrap_or("")
        );
        result
    };
    summarize(&result);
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
