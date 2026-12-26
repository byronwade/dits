//! Restore command implementation.

use anyhow::Result;
use clap::Args;
use console::style;

use crate::{
    commands::workspace::Workspace,
    core::Hash,
    store::{RestoreRequest, Side},
};

/// Arguments of `dits restore`.
#[derive(Args, Debug)]
pub struct RestoreArgs {
    /// Files or folders to restore
    #[arg(required = true)]
    paths:    Vec<String>,
    /// Update one file without replacing it. Refuse large or length-changing
    /// writes
    #[arg(long,conflicts_with_all=["ours","theirs","staged"])]
    in_place: bool,
    /// Use verified committed data as rollback protection for dense Unix files
    #[arg(long, requires = "basis")]
    stream:   bool,
    /// Require this preimage for --stream or an indexed sparse update (Linux)
    #[arg(long,requires_all=["source","in_place"])]
    basis:    Option<String>,
    /// Restore the index (unstage)
    #[arg(long)]
    staged:   bool,
    /// Restore the files themselves (default unless --staged is given)
    #[arg(long)]
    worktree: bool,
    /// Commit to restore from (default: the staged version, or HEAD with
    /// --staged)
    #[arg(short, long)]
    source:   Option<String>,
    /// Resolve a conflict with the version that was checked out
    #[arg(long, conflicts_with_all = ["theirs", "staged", "worktree", "source"])]
    ours:     bool,
    /// Resolve a conflict with the version being merged in
    #[arg(long, conflicts_with_all = ["staged", "worktree", "source"])]
    theirs:   bool,
}

/// Return files to an earlier version, unstage them, or resolve conflicts.
pub fn restore(args: &RestoreArgs) -> Result<()> {
    let workspace = Workspace::open()?;
    let repo = &workspace.repo;
    if args.ours || args.theirs {
        let side = if args.ours { Side::Ours } else { Side::Theirs };
        for path in repo.resolve_conflicts(&workspace.paths(&args.paths)?, side)? {
            println!(
                "{} Resolved '{}' with {} version",
                style("✓").green().bold(),
                style(workspace.display(&path)).cyan(),
                if args.ours { "our" } else { "their" }
            );
        }
        return Ok(());
    }

    let source = args
        .source
        .as_deref()
        .map(|source| repo.find_revision(source))
        .transpose()?;
    if args.in_place {
        anyhow::ensure!(args.paths.len() == 1, "--in-place accepts exactly one file");
        let path = workspace.path(&args.paths[0])?;
        let bytes = if let Some(basis) = &args.basis {
            let prior = repo.find_revision(basis)?;
            let target = source.ok_or_else(|| anyhow::anyhow!("--basis requires --source"))?;
            if args.stream {
                let (count, journal) = repo.restore_streaming(&path, prior, target)?;
                println!(
                    "Used a {journal}-byte recovery journal referencing both verified versions."
                );
                count
            } else {
                repo.restore_with_basis(&path, prior, target)?
            }
        } else {
            repo.restore_in_place(&path, source)?
        };
        println!(
            "Restored '{}' in place, {bytes} bytes written to media",
            workspace.display(&path)
        );
        return Ok(());
    }
    if args.staged && !args.worktree {
        return unstage(&workspace, &args.paths, source);
    }
    let result = repo.restore_paths(&RestoreRequest {
        paths: &workspace.paths(&args.paths)?,
        source,
        staged: args.staged,
        worktree: true,
    })?;
    for path in &result.restored {
        println!(
            "{} Restored '{}'",
            style("✓").green().bold(),
            style(workspace.display(path)).cyan()
        );
    }
    if result.restored.is_empty() {
        println!("Nothing to restore: the files already have this content.");
    }
    Ok(())
}

/// Return the index entries of `paths` to the version in `source`.
pub fn unstage(workspace: &Workspace, paths: &[String], source: Option<Hash>) -> Result<()> {
    let result = workspace.repo.restore_paths(&RestoreRequest {
        paths: &workspace.paths(paths)?,
        source,
        staged: true,
        worktree: false,
    })?;
    for path in &result.unstaged {
        println!(
            "{} Unstaged '{}'",
            style("✓").green().bold(),
            style(workspace.display(path)).cyan()
        );
    }
    if result.unstaged.is_empty() {
        println!("Nothing to unstage.");
    }
    Ok(())
}

/// Roll back incomplete in-place updates left by a stopped command.
pub fn recover() -> Result<()> {
    let workspace = Workspace::open_read_only()?;
    let paths = workspace.repo.recover_updates()?;
    for path in &paths {
        println!("Recovered '{}'", workspace.display(path));
    }
    if paths.is_empty() {
        println!("No interrupted in-place updates.");
    }
    Ok(())
}
