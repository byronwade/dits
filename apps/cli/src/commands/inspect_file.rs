//! Snapshot content accounting includes every dependency of a recipe.

use anyhow::{Context, Result};

use super::workspace::Workspace;

pub fn inspect_file(
    path: &str,
    show_chunks: bool,
    source: &str,
    compare: Option<&str>,
) -> Result<()> {
    let w = Workspace::open_read_only()?;
    let path = w.path(path)?;
    let repo = &w.repo;
    let id = repo.find_revision(source)?;
    let stats = repo.compute_file_dedup_stats(&id, &path)?;
    let entry = repo
        .manifest_of(&id)?
        .remove(&path)
        .context("recorded file missing")?;
    println!("{} at {}", stats.path, id.short());
    println!("BLAKE3                  {}", stats.content_hash);
    println!("Logical size            {} bytes", stats.logical_size);
    println!(
        "Required payload        {} bytes in {} objects",
        stats.payload_bytes, stats.payload_objects
    );
    println!("Exclusive to this file  {} bytes", stats.estimated_unique_bytes);
    println!(
        "Distinct chunks         {} ({} shared with other files)",
        stats.chunk_count, stats.shared_chunk_count
    );
    if let Some(recipe) = repo.recipe(&entry)? {
        use dits_core::recipe::Recipe;
        let kind = match recipe {
            Recipe::Blocks(_) => "block map",
            Recipe::Edit(_) => "edit",
            Recipe::Assembly(a) if a.column_layout().is_some() => "Record field",
            Recipe::Assembly(a)
                if a.pieces
                    .iter()
                    .any(|p| matches!(p, dits_core::assemble::Piece::ProRes(_))) =>
            {
                "ProRes DC"
            },
            Recipe::Assembly(a)
                if a.pieces
                    .iter()
                    .any(|p| matches!(p, dits_core::assemble::Piece::Prefix(_))) =>
            {
                "escaped bit prefix"
            },
            Recipe::Assembly(a) if a.reversal().is_some() => "fixed-width reversal",
            Recipe::Assembly(_) => "assembly",
            Recipe::Residual(_) => "entropy-coded residuals",
            Recipe::Reapply(_) => "reapplied edit",
        };
        println!("Recipe                  {} bytes ({kind})", entry.chunks[0].size);
    } else if stats.is_mp4 {
        println!("Structure-aware MP4");
    }
    if let Some(base) = compare {
        let different = repo.payload_difference(&repo.find_revision(base)?, &id, Some(&path))?;
        println!("Payload absent from {base}   {different} bytes");
    }
    println!(
        "Counts raw object bodies including dependencies. Excludes manifests, commits and wire \
         overhead."
    );
    if show_chunks {
        for hash in stats.chunk_hashes {
            println!("{hash}");
        }
    }
    Ok(())
}
