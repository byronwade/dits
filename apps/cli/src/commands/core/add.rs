//! Add files to the staging area.

use anyhow::{bail, Result};
use console::style;
use indicatif::ProgressBar;

use crate::{
    commands::workspace::Workspace,
    store::{AddResult, RepoError},
    util::{format_bytes, safe_percentage},
};

/// Add files to the staging area.
pub fn add(files: &[String]) -> Result<()> {
    let workspace = Workspace::open()?;
    let paths = workspace.paths(files)?;

    let progress = ProgressBar::new_spinner().with_message("Reading files");
    progress.enable_steady_tick(std::time::Duration::from_millis(100));
    let outcomes = workspace.repo.add_paths(&paths);
    progress.finish_and_clear();

    let mut total = AddResult::default();
    let mut failures = 0usize;
    for (path, outcome) in paths.iter().zip(outcomes?) {
        let shown = workspace.display(path);
        match outcome {
            Ok(result) => {
                for failure in &result.failures {
                    eprintln!(
                        "{} Skipped {}: {}",
                        style("✗").red().bold(),
                        workspace.display(&failure.path),
                        failure.reason
                    );
                }
                failures += result.failures.len();
                total.include(&result);
            },
            Err(RepoError::FileNotFound(_)) => {
                eprintln!("{} File not found: {shown}", style("✗").red().bold());
                failures += 1;
            },
            Err(RepoError::FileIgnored(_)) => {
                println!(
                    "{} Ignored: {shown} (matches .ditsignore or belongs to a repository)",
                    style("!").yellow().bold()
                );
                total.files_ignored += 1;
            },
            Err(error) => {
                eprintln!("{} Error adding {shown}: {error}", style("✗").red().bold());
                failures += 1;
            },
        }
    }

    // Symlinks are not versioned yet — warn so they are never silently dropped.
    if total.symlinks_skipped > 0 {
        println!(
            "{} Skipped {} symbolic link(s): symlink versioning is not supported yet.",
            style("⚠").yellow().bold(),
            total.symlinks_skipped
        );
    }
    if total.files_deleted > 0 {
        println!("{} Staged {} deletion(s)", style("✓").green().bold(), total.files_deleted);
    }
    if total.files_unstaged > 0 {
        println!(
            "{} Removed {} vanished new file(s) from the index",
            style("✓").green().bold(),
            total.files_unstaged
        );
    }

    // Deletions are included in files_staged for commit and status accounting
    // but have their own message above.
    let content_files = total.files_staged.saturating_sub(total.files_deleted);
    if content_files > 0 {
        println!("{} Staged {} file(s)", style("✓").green().bold(), content_files);
        if total.recipe_files > 0 {
            println!("  {} exact recipe(s), {} bytes", total.recipe_files, total.recipe_bytes);
        }
        let chunks = total.new_chunks + total.dedup_chunks;
        if chunks > 0 {
            println!(
                "  {} chunks ({} new, {} deduplicated)",
                chunks, total.new_chunks, total.dedup_chunks
            );
        }
        if total.dedup_bytes > 0 {
            println!(
                "  {} saved through deduplication ({:.1}%)",
                format_bytes(total.dedup_bytes),
                safe_percentage(total.dedup_bytes, total.new_bytes + total.dedup_bytes)
            );
        }
        if total.files_ignored > 0 {
            println!("  {} file(s) ignored", total.files_ignored);
        }
    } else if total.files_deleted == 0 && total.files_unstaged == 0 && failures == 0 {
        if total.files_ignored > 0 {
            println!(
                "{} All {} file(s) were ignored",
                style("!").yellow().bold(),
                total.files_ignored
            );
        } else {
            println!("{} Nothing new to stage", style("!").yellow().bold());
        }
    }

    if failures > 0 {
        bail!("{failures} path(s) could not be added; everything else is staged");
    }
    Ok(())
}
