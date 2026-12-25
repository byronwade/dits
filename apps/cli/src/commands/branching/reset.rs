//! Reset command implementation.

use anyhow::{bail, Context, Result};
use clap::Args;
use console::style;

use super::{
    checkout::{lone_commit, warn_about_lone_commit},
    outcome::summarize,
    restore::unstage,
};
use crate::{commands::workspace::Workspace, core::Hash, store::ResetMode};

/// Arguments of `dits reset`.
#[derive(Args, Debug)]
pub struct ResetArgs {
    /// Commit to reset to (default: HEAD), or files to unstage
    #[arg(value_name = "COMMIT|PATH")]
    targets: Vec<String>,
    /// Only move the branch
    #[arg(long, conflicts_with_all = ["mixed", "hard", "paths"])]
    soft:    bool,
    /// Move the branch and reset the index (default)
    #[arg(long, conflicts_with_all = ["hard", "paths"])]
    mixed:   bool,
    /// Move the branch, reset the index, and overwrite changed files
    #[arg(long, conflicts_with = "paths")]
    hard:    bool,
    /// Files to unstage
    #[arg(last = true)]
    paths:   Vec<String>,
}

/// Move the current branch to another commit, or unstage individual files.
pub fn reset(args: &ResetArgs) -> Result<()> {
    let workspace = Workspace::open()?;
    let repo = &workspace.repo;
    let head = repo.head()?;
    let (named, paths) = split_targets(&workspace, args)?;
    if !paths.is_empty() {
        if args.soft || args.mixed || args.hard {
            bail!("--soft, --mixed, and --hard reset a whole commit, not single files");
        }
        return unstage(&workspace, &paths, named.or(head));
    }

    let mode = if args.soft {
        ResetMode::Soft
    } else if args.hard {
        ResetMode::Hard
    } else {
        ResetMode::Mixed
    };
    let commit = named.or(head).context("there are no commits yet")?;
    let left = lone_commit(repo)?;
    let target = args.targets.first().map_or("HEAD", String::as_str);
    let result = repo.reset(&commit, mode, &format!("reset: moving to {target}"))?;
    let kept = match mode {
        ResetMode::Soft => " (index and files unchanged)",
        ResetMode::Mixed => " (index reset, files unchanged)",
        ResetMode::Hard => " (hard reset)",
    };
    println!(
        "{} HEAD is now at {}{kept}",
        style("✓").green().bold(),
        style(commit.short()).yellow()
    );
    println!(
        "  {}",
        style(
            repo.load_commit(&commit)?
                .message
                .lines()
                .next()
                .unwrap_or("")
        )
        .dim()
    );
    summarize(&result);
    warn_about_lone_commit(repo, left)
}

/// Separate the commit from the files. Without `--`, the first argument may be
/// either.
fn split_targets(workspace: &Workspace, args: &ResetArgs) -> Result<(Option<Hash>, Vec<String>)> {
    let Some((first, rest)) = args.targets.split_first() else {
        return Ok((None, args.paths.clone()));
    };
    let commit = workspace.repo.resolve_revision(first)?;
    if !args.paths.is_empty() {
        if let Some(extra) = rest.first() {
            bail!("'{extra}' does not belong between the commit and the files");
        }
        let commit = commit.with_context(|| format!("'{first}' is not a commit"))?;
        return Ok((Some(commit), args.paths.clone()));
    }
    let is_file = workspace
        .path(first)
        .is_ok_and(|path| workspace.repo.is_tracked(&path).unwrap_or(false));
    match commit {
        Some(_) if is_file => bail!(
            "'{first}' is both a commit and a file. Write \"dits reset refs/heads/{first}\" or \
             \"dits reset -- {first}\"."
        ),
        Some(commit) => Ok((Some(commit), rest.to_vec())),
        None if is_file => Ok((None, args.targets.clone())),
        None => bail!("'{first}' is neither a commit nor a tracked file"),
    }
}
