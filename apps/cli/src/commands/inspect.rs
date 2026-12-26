//! Inspect MP4 file structure.

use std::path::Path;

use anyhow::{Context, Result};
use console::style;

use crate::{mp4::Mp4Parser, store::roundtrip_mp4};

/// Inspect an MP4 file and display its atom structure.
pub fn inspect(path: &str, verify: bool) -> Result<()> {
    let path = Path::new(path);

    if !path.symlink_metadata()?.is_file() {
        anyhow::bail!("Expected a regular MP4 file, got {}", path.display());
    }

    println!("{} Inspecting {}", style("→").cyan().bold(), style(path.display()).yellow());
    println!();

    let structure = Mp4Parser::parse(path).context("Failed to parse MP4 file")?;

    // Print summary
    println!("{}", style("MP4 Structure:").bold().underlined());
    println!();

    // File info
    println!(
        "  File size:    {} ({} bytes)",
        format_bytes(structure.file_size),
        structure.file_size
    );
    println!(
        "  Layout:       {}",
        if structure.is_fast_start {
            style("fast-start (moov before mdat)").green()
        } else {
            style("standard (mdat before moov)").yellow()
        }
    );
    println!();

    // Atom table
    println!("{}", style("Atoms:").bold());
    println!("  {:<8} {:<12} {:<12} Notes", "Type", "Offset", "Size");
    println!("  {}", "-".repeat(50));

    for atom in &structure.atoms {
        let notes = match atom.atom_type {
            crate::mp4::atoms::AtomType::Ftyp => "file type".to_string(),
            crate::mp4::atoms::AtomType::Moov => {
                format!("{} tracks", count_tracks(atom))
            },
            crate::mp4::atoms::AtomType::Mdat => "media data".to_string(),
            crate::mp4::atoms::AtomType::Free => "free space".to_string(),
            _ => String::new(),
        };

        println!(
            "  {:<8} {:<12} {:<12} {}",
            atom.atom_type.tag_str(),
            atom.start,
            format_bytes(atom.length),
            style(notes).dim()
        );
    }
    println!();

    // Offset tables
    if !structure.stco_locations.is_empty() || !structure.co64_locations.is_empty() {
        println!("{}", style("Offset Tables:").bold());
        for (i, stco) in structure.stco_locations.iter().enumerate() {
            println!("  stco[{}]: {} entries at offset {}", i, stco.entry_count, stco.data_offset);
        }
        for (i, co64) in structure.co64_locations.iter().enumerate() {
            println!("  co64[{}]: {} entries at offset {}", i, co64.entry_count, co64.data_offset);
        }
        println!();
    }

    println!("  moov size    {}", format_bytes(structure.moov.length));
    println!("  mdat size    {}", format_bytes(structure.mdat.data_length));
    if verify {
        drop(structure);
        let (hash, size) = roundtrip_mp4(path, &mut std::io::sink())?;
        println!("Verified byte-exact reconstruction of {size} bytes, BLAKE3 {hash}");
    } else {
        println!("Inspected structure only. Use --verify for a complete byte comparison.");
    }
    Ok(())
}

/// Count track atoms in moov.
fn count_tracks(moov: &crate::mp4::atoms::Atom) -> usize {
    moov.children
        .iter()
        .filter(|a| a.atom_type == crate::mp4::atoms::AtomType::Trak)
        .count()
}

/// Format bytes as human-readable string.
fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;

    if bytes >= GB {
        format!("{:.2} GiB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MiB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KiB", bytes as f64 / KB as f64)
    } else {
        format!("{} B", bytes)
    }
}
