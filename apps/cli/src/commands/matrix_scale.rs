//! Experimental header-only contrast effect. Only explicit requests parse
//! the trusted local master as media. Replay has no codec dependency.

use std::io::{Read, Seek, SeekFrom};

use anyhow::{bail, ensure, Context, Result};
use clap::{Args, ValueEnum};
use dits_core::{
    quantize::{atom, jpeg, Scale, Scan, VideoTrack, MAX_JPEG_HEADER, MAX_MOOV},
    recipe::Edit,
};

use super::workspace::Workspace;
use crate::store::EntryReader;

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

pub(super) struct Track {
    pub metadata:  VideoTrack,
    pub movie:     u64,
    pub wide_moov: bool,
    pub at:        u64,
    pub length:    u64,
    pub wide:      bool,
    pub table:     u64,
}

pub(super) fn prores_track(reader: &mut EntryReader<'_>) -> Result<Track> {
    let size = reader.size();
    video_track(reader, size, false)
}

pub(super) fn video_track(reader: &mut (impl Read + Seek), size: u64, hevc: bool) -> Result<Track> {
    let mut at = 0;
    let mut mdat = None;
    let mut moov = None;
    let mut ftyp = false;
    let mut buf = [0; 156];
    for _ in 0..4096 {
        if at == size {
            break;
        }
        reader.seek(SeekFrom::Start(at))?;
        let left = size - at;
        let n = left.min(16) as usize;
        reader.read_exact(&mut buf[..n])?;
        let item = atom(&buf[..n], left).map_err(anyhow::Error::msg)?;
        let start = at + item.header as u64;
        let length = item.length - item.header as u64;
        match &item.kind {
            b"moov" if moov.is_none() && length <= MAX_MOOV as u64 => {
                let mut data = vec![0; length as usize];
                reader.seek(SeekFrom::Start(start))?;
                reader.read_exact(&mut data)?;
                moov = Some((start, data, item.header == 16));
            },
            b"ftyp" if !ftyp && length >= 8 => ftyp = true,
            b"mdat" if mdat.is_none() && length != 0 => {
                mdat = Some((start, length, item.header == 16))
            },
            b"free" | b"wide" | b"skip" => {},
            _ => bail!("unsupported or repeated MOV atom"),
        }
        at += item.length;
    }
    ensure!(at == size && ftyp, "expected a complete QuickTime container");
    let (at, length, wide) = mdat.context("missing mdat")?;
    let (begin, bytes, wide_moov) = moov.context("missing moov")?;
    let metadata = if hevc {
        VideoTrack::prepared_hevc(&bytes, at, length)
    } else {
        VideoTrack::parse(&bytes, at, length)
    }
    .map_err(anyhow::Error::msg)?;
    let table = metadata.size_table.map_or(0, |pos| begin + pos as u64);
    Ok(Track { metadata, at, length, wide, table, movie: begin, wide_moov })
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
