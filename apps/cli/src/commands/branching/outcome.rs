//! Reporting how a merge, cherry-pick, or rebase went.

use anyhow::{bail, Result};
use console::style;

use crate::{
    commands::workspace::Workspace,
    store::{Applied, CheckoutResult, Operation, OperationKind, Outcome},
    util::format_bytes,
};

/// Print the result. An operation that stopped at a conflict is an error, so
/// that scripts do not carry on as if it had finished.
pub fn report(workspace: &Workspace, kind: OperationKind, outcome: Outcome) -> Result<()> {
    match outcome {
        Outcome::UpToDate => println!("{} Already up to date.", style("✓").green().bold()),
        Outcome::FastForward { commit, checkout } => {
            println!(
                "{} Fast-forward to {}",
                style("✓").green().bold(),
                style(commit.short()).yellow()
            );
            summarize(&checkout);
        },
        Outcome::Finished(applied) => {
            report_commits(&applied);
            summarize(&applied.checkout);
            println!("{} The {} is complete.", style("✓").green().bold(), kind.command());
        },
        Outcome::Stopped { operation, applied } => {
            report_commits(&applied);
            return report_conflicts(workspace, &operation);
        },
    }
    Ok(())
}

fn report_commits(applied: &Applied) {
    for commit in &applied.commits {
        println!(
            "  [{}] {}",
            style(commit.short_hash()).yellow(),
            commit.message.lines().next().unwrap_or("")
        );
    }
    for hash in &applied.skipped {
        println!("  {} left out: its changes are already there", style(hash.short()).yellow());
    }
}

/// How much of the working tree was updated.
pub fn summarize(result: &CheckoutResult) {
    if result.files_restored > 0 {
        println!(
            "  Restored {} file(s), {}",
            result.files_restored,
            format_bytes(result.bytes_restored)
        );
    }
    if result.files_patched > 0 {
        println!(
            "  Updated {} file(s) in place, {} bytes written to media",
            result.files_patched, result.bytes_patched
        );
    }
    if result.files_removed > 0 {
        println!("  Removed {} file(s)", result.files_removed);
    }
}

fn report_conflicts(workspace: &Workspace, operation: &Operation) -> Result<()> {
    let command = operation.kind.command();
    println!();
    for (path, conflict) in &operation.conflicts {
        println!(
            "{} {} ({})",
            style("CONFLICT").red().bold(),
            workspace.display(path),
            conflict.kind.describe()
        );
    }
    println!();
    print_instructions(operation.kind);
    bail!("the {command} stopped at {} conflicting file(s)", operation.conflicts.len())
}

/// How to get out of an unfinished operation.
pub fn print_instructions(kind: OperationKind) {
    let command = kind.command();
    println!(
        "  (text files contain both versions between conflict markers: edit them, then \"dits add \
         <file>...\")"
    );
    println!(
        "  (use \"dits restore --ours <file>...\" or \"--theirs\" to keep one version of a file)"
    );
    println!("  (use \"dits {command} --continue\" when everything is resolved)");
    if kind != OperationKind::Merge {
        println!("  (use \"dits {command} --skip\" to leave this commit out)");
    }
    println!("  (use \"dits {command} --abort\" to return to the state before the {command})");
}

/// Warn that commits made now belong to no branch.
pub fn warn_if_detached(workspace: &Workspace) -> Result<()> {
    if workspace.repo.current_branch()?.is_none() && workspace.repo.operation()?.is_none() {
        println!(
            "{} HEAD is detached: new commits belong to no branch. Keep them with \"dits branch \
             <name>\".",
            style("!").yellow().bold()
        );
    }
    Ok(())
}
