//! Experimental header-only contrast effect. Only explicit requests parse
//! the trusted local master as media. Replay has no codec dependency.

use std::io::{Read, Seek, SeekFrom};

use anyhow::{ensure, Context, Result};
use clap::{Args, ValueEnum};
use dits_core::{
    quantize::{jpeg, Scale, Scan, MAX_JPEG_HEADER},
    recipe::Edit,
};

use super::workspace::Workspace;
use crate::store::{
    movie::{video_track, Track},
    EntryReader,
};

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Format {
    /// Baseline 8-bit JPEG with a separate Y quantization table
    Jpeg,
    /// One self-contained progressive ProRes 422 video track, explicit luma
    /// tables
    ProresMov,
}

#[derive(Debug, Args)]
pub struct MatrixScaleArgs {
    /// Trusted recorded master
    file:    String,
    /// Source revision or branch
    #[arg(long, default_value = "HEAD")]
    from:    String,
    /// Record on a fresh branch without changing the master
    #[arg(short, long)]
    branch:  String,
    /// Explicitly select a supported format
    #[arg(long, value_enum)]
    format:  Format,
    /// Luma quantization scale in thousandths (500..2000, 1000 is neutral)
    #[arg(long)]
    scale:   u16,
    #[arg(short, long)]
    message: Option<String>,
}

fn jpeg_table(mut reader: EntryReader<'_>, scale: &mut Scale) -> Result<()> {
    let mut buf = vec![0; reader.size().min(MAX_JPEG_HEADER as u64) as usize];
    reader.read_exact(&mut buf)?;
    let header = jpeg(&buf).map_err(anyhow::Error::msg)?;
    scale
        .push(
            header.offset as u64,
            buf[header.offset..]
                .first_chunk()
                .context("truncated luma table")?,
        )
        .map_err(anyhow::Error::msg)?;
    let mut scan = Scan::default();
    scan.feed(&buf[header.data_start..])
        .map_err(anyhow::Error::msg)?;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        scan.feed(&buf[..n]).map_err(anyhow::Error::msg)?;
    }
    scan.finish().map_err(anyhow::Error::msg)?;
    reader.verify_to_end()?;
    Ok(())
}

pub(super) fn prores_track(reader: &mut EntryReader<'_>) -> Result<Track> {
    let size = reader.size();
    video_track(reader, size, false)
}

fn prores_tables(mut reader: EntryReader<'_>, scale: &mut Scale) -> Result<()> {
    let movie = prores_track(&mut reader)?;
    let mut offset = movie.at;
    let track = movie.metadata;
    let mut buf = [0; 156];
    for (i, &size) in track.sizes.iter().enumerate() {
        let n = buf.len().min(size as usize);
        reader.seek(SeekFrom::Start(offset))?;
        reader.read_exact(&mut buf[..n])?;
        let table = track.luma(&buf[..n], i).map_err(anyhow::Error::msg)?;
        scale.push(offset + 28, table).map_err(anyhow::Error::msg)?;
        offset += u64::from(size);
    }
    Ok(())
}

pub fn record(args: MatrixScaleArgs) -> Result<()> {
    let w = Workspace::open_read_only()?;
    let path = w.path(&args.file)?;
    let repo = &w.repo;
    let parent = repo.find_revision(&args.from)?;
    let id = repo.load_commit(&parent)?.manifest;
    let entry = repo
        .load_manifest(&id)?
        .remove(&path)
        .context("master absent from source revision")?;
    let mut edit = Edit::source(id, path.clone(), entry.size);
    let mut scale = Scale::new(args.scale).map_err(anyhow::Error::msg)?;
    let reader = repo.open_entry(&entry)?;
    match args.format {
        Format::Jpeg => jpeg_table(reader, &mut scale)?,
        Format::ProresMov => prores_tables(reader, &mut scale)?,
    }
    let tables = scale.count();
    let changed = scale.finish(&mut edit).map_err(anyhow::Error::msg)?;
    let message = args
        .message
        .unwrap_or_else(|| format!("Scale {path} luma matrices by {}/1000", args.scale));
    let (commit, result) = repo.commit_edit(parent, &args.branch, edit, &message)?;
    println!("Created {} at {}", args.branch, commit.hash);
    println!(
        "{tables} luma table(s), {changed} changed bytes, {} recipe bytes",
        result.chunks[0].size
    );
    println!("{} logical bytes, verified BLAKE3 {}", result.size, result.content_hash);
    println!("Experimental contrast effect. Review the decoded image for clipping and artifacts.");
    println!("HEAD, index and working files are unchanged.");
    Ok(())
}
