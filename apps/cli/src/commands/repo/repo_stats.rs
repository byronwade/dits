//! Repository deduplication statistics (Phase 4).
//!
//! Shows comprehensive repo-level deduplication metrics.

use anyhow::Result;
use console::style;

use crate::commands::workspace::Workspace;

/// Display comprehensive repository deduplication statistics.
pub fn repo_stats(verbose: bool, source: &str, compare: Option<&str>) -> Result<()> {
    let w = Workspace::open_read_only()?;
    let repo = &w.repo;
    if source == "HEAD" && repo.head()?.is_none() {
        println!("No commits yet.");
        return Ok(());
    }
    let head = repo.find_revision(source)?;
    let commit = repo.load_commit(&head)?;
    // Get dedup stats
    let dedup_stats = repo.compute_repo_dedup_stats(&head)?;

    // Print header
    println!(
        "{} {}",
        style("Repository Statistics").bold().underlined(),
        style(format!("(commit {})", &head.to_hex()[..8])).dim()
    );
    println!();

    // Current branch
    println!("  Revision      {source}");
    println!("  Commit: {}", style(&head.to_hex()[..12]).cyan());
    println!("  Message: {}", style(&commit.message).dim());
    println!();

    // File summary
    println!("{}", style("Files:").bold());
    println!("  Tracked files: {}", dedup_stats.file_count);
    println!();

    // Storage summary
    println!("{}", style("Storage:").bold());
    println!(
        "  Logical size:  {} {}",
        style(format_bytes_with_raw(dedup_stats.logical_size))
            .white()
            .bold(),
        style("(sum of all file sizes)").dim()
    );
    println!(
        "  Payload size: {} {}",
        style(format_bytes_with_raw(dedup_stats.physical_size))
            .white()
            .bold(),
        style("(distinct uncompressed object bodies)").dim()
    );
    println!();

    println!("  Distinct payload objects  {}", dedup_stats.payload_objects);
    println!("  Distinct chunks           {}", dedup_stats.unique_chunk_count);
    println!("  Payload / logical         {:.6}", dedup_stats.dedup_ratio);
    if let Some(base) = compare {
        let n = repo.payload_difference(&repo.find_revision(base)?, &head, None)?;
        println!("  Payload absent from {base}   {n} bytes");
    }
    println!(
        "Includes dependencies, text and MP4 blobs. Excludes manifests, commits, other history \
         and wire overhead."
    );
    if verbose {
        let basic_stats = repo.stats()?;
        println!();
        println!("{}", style("Local object store across all revisions").bold());
        println!("  Total chunks:    {}", basic_stats.chunk_count);
        println!("  Total manifests: {}", basic_stats.manifest_count);
        println!("  Total commits:   {}", basic_stats.commit_count);
        println!("  Storage bytes:   {}", format_bytes_with_raw(basic_stats.storage_bytes));

        // Per-file breakdown
        println!();
        println!("{}", style("Per-File Breakdown:").bold());
        println!("  {:<40} {:>12} {:>8} {:>8}", "Path", "Size", "Chunks", "Type");
        println!("  {}", "-".repeat(72));

        let file_stats = repo.file_stats_for_commit(&head)?;
        for fs in file_stats {
            let file_type = if fs.is_mp4 { "MP4" } else { "file" };
            let display_path = if fs.path.chars().count() > 38 {
                format!(
                    "...{}",
                    fs.path
                        .chars()
                        .skip(fs.path.chars().count() - 35)
                        .collect::<String>()
                )
            } else {
                fs.path.clone()
            };
            println!(
                "  {:<40} {:>12} {:>8} {:>8}",
                display_path,
                format_bytes_short_with_raw(fs.file_size),
                fs.chunk_count,
                file_type
            );
        }
    }

    Ok(())
}

/// Format bytes as human-readable string.
fn format_bytes_with_raw(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;

    if bytes >= GB {
        format!("{:.2} GiB ({} bytes)", bytes as f64 / GB as f64, bytes)
    } else if bytes >= MB {
        format!("{:.2} MiB ({} bytes)", bytes as f64 / MB as f64, bytes)
    } else if bytes >= KB {
        format!("{:.2} KiB ({} bytes)", bytes as f64 / KB as f64, bytes)
    } else {
        format!("{} bytes", bytes)
    }
}

/// Short format for tables.
fn format_bytes_short_with_raw(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;

    if bytes >= GB {
        format!("{:.1} GiB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MiB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KiB", bytes as f64 / KB as f64)
    } else {
        format!("{} B", bytes)
    }
}
