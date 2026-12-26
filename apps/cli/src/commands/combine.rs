//! Explicit single-path media merge. Ordinary merge stays conservative.
use anyhow::{bail, Result};
use clap::Args;

use crate::{commands::workspace::Workspace, store::Combine};

#[derive(Debug, Args)]
pub struct CombineArgs {
    /// Same recorded path on both branches
    file:    String,
    /// First direct child of their shared source
    #[arg(long)]
    left:    String,
    /// Second direct child of their shared source
    #[arg(long)]
    right:   String,
    /// Create this new, inactive branch after verification
    #[arg(short, long, required_unless_present = "dry_run", conflicts_with = "dry_run")]
    branch:  Option<String>,
    /// Report compatibility without writing any objects or refs
    #[arg(long)]
    dry_run: bool,
    /// Accept overlapping changes if both application orders are byte-identical
    #[arg(long)]
    commute: bool,
    /// Compare whole units of 1, 2, 4, 8 or 16 bytes
    #[arg(long)]
    unit:    Option<usize>,
    /// Authenticate only the affected leaves of two local edits
    #[arg(long)]
    indexed: bool,
    /// Message for the two-parent commit
    #[arg(short, long, default_value = "Combine compatible media edits")]
    message: String,
    /// Emit one JSON report, including the first conflicting byte offset
    #[arg(long)]
    json:    bool,
}

pub fn combine(args: CombineArgs) -> Result<()> {
    let work = Workspace::open_read_only()?;
    let path = work.path(&args.file)?;
    let repo = work.repo;
    let report = repo.combine(Combine {
        path:    &path,
        left:    repo.find_revision(&args.left)?,
        right:   repo.find_revision(&args.right)?,
        branch:  args.branch.as_deref(),
        unit:    args.unit,
        message: &args.message,
        indexed: args.indexed,
        commute: args.commute,
    })?;
    let stats = report.comparison;
    let first = if args.commute {
        stats.first_order_conflict
    } else {
        stats.first_three_way_conflict
    };
    if args.json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        println!(
            "Compared {} bytes in {}-byte units. {} units changed on both sides.",
            stats.examined_bytes, report.unit, stats.shared_units
        );
        if let Some(commit) = report.commit {
            println!(
                "Created {commit} with {} new recipe bytes. Verified BLAKE3 {}.",
                report.recipe_bytes,
                report.blake3.as_deref().unwrap_or_default()
            );
        } else if report.accepted {
            println!("The edits are compatible. Dry run made no changes.");
        } else {
            println!(
                "Found {} three-way conflicts and {} order-dependent units.",
                stats.three_way_conflicts, stats.order_conflicts
            );
        }
    }
    if !report.accepted && !args.dry_run {
        bail!("conflicting edits at byte {}. No merge created", first.unwrap_or_default());
    }
    Ok(())
}
