//! Assign a brightness offset in a prepared, video-only HEVC MP4.
//! Parsing is only for authoring. Replay merely substitutes three bytes.

use std::{
    collections::BTreeSet,
    io::{Read, Seek, SeekFrom},
};

use anyhow::{ensure, Context, Result};
use clap::Args;
use dits_core::{
    assemble::Assembly,
    column::{Column, Key, Layout},
    recipe::Recipe,
    weighted::{self, WITHIN},
};
use serde::Serialize;

use super::{matrix_scale::video_track, workspace::Workspace};

#[derive(Debug, Args)]
pub struct RelightArgs {
    /// Trusted video-only MP4 produced by prepare-hevc or the research adapter.
    file:    String,
    #[arg(long, default_value = "HEAD")]
    from:    String,
    /// Create a branch without changing the working movie.
    #[arg(short, long, required_unless_present = "dry_run", conflicts_with = "dry_run")]
    branch:  Option<String>,
    /// Absolute signed offset (-128..127). Multiplied by four for 10-bit video.
    #[arg(
        long,
        allow_negative_numbers = true,
        required_unless_present = "key",
        conflicts_with = "key"
    )]
    offset:  Option<i8>,
    /// Linear interpolation between zero-based FRAME:OFFSET keys. Repeat in
    /// order.
    #[arg(long, value_name = "FRAME:OFFSET")]
    key:     Vec<String>,
    /// Check sample boundaries and count byte changes only.
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    json:    bool,
    #[arg(short, long)]
    message: Option<String>,
}

#[derive(Serialize)]
struct Report {
    frames:            u32,
    depth:             u8,
    transquant_bypass: bool,
    input_bytes:       u64,
    changed_frames:    u32,
    changed_positions: u64,
    recipe_bytes:      usize,
    commit:            Option<String>,
}

fn assignment(args: &RelightArgs, layout: Layout, words: &[[u8; 3]; 256]) -> Result<Column> {
    let mut keys = Vec::new();
    for text in &args.key {
        let (item, value) = text.split_once(':').context("expected FRAME:OFFSET")?;
        keys.push(Key {
            item:  item.parse()?,
            value: (128 + i16::from(value.parse::<i8>()?)) as u8,
        });
    }
    let patterns = if let Some(offset) = args.offset {
        words[(128 + i16::from(offset)) as usize].to_vec()
    } else {
        ensure!(keys.len() >= 2, "give at least two keys or use --offset");
        words.as_flattened().to_vec()
    };
    Column::new(layout, patterns, keys).map_err(anyhow::Error::msg)
}

pub(super) fn validate_new(file: &mut std::fs::File, frames: u32, depth: u8) -> Result<()> {
    let size = file.metadata()?.len();
    let (_, report) = plan(file, size, None)?;
    ensure!(
        report.frames == frames
            && report.depth == depth
            && report.transquant_bypass
            && report.changed_frames == 0,
        "unexpected prepared video profile"
    );
    Ok(())
}

fn plan(
    reader: &mut (impl Read + Seek),
    size: u64,
    args: Option<&RelightArgs>,
) -> Result<(Column, Report)> {
    let track = video_track(reader, size, true)
        .context("expected prepared HEVC MP4, see dits prepare-hevc")?;
    let profile = track.metadata.hevc.context("missing HEVC profile")?;
    let samples = &track.metadata.sizes;
    ensure!(
        samples.len() % 2 == 0 && track.table > 0,
        "expected source/display pairs and a size table"
    );
    let layout = Layout {
        at:      track.at,
        length:  track.length,
        table:   track.table,
        records: samples.len() as u32,
        stride:  2,
        phase:   1,
        within:  WITHIN,
        width:   3,
    };
    layout.validate(size).map_err(anyhow::Error::msg)?;
    let words = weighted::palette();
    let supported: BTreeSet<_> = words.into_iter().collect();
    let column = match args {
        Some(args) => assignment(args, layout, &words)?,
        None => {
            Column::new(layout, weighted::IDENTITY.to_vec(), vec![]).map_err(anyhow::Error::msg)?
        },
    };
    let mut report = Report {
        frames:            layout.records / 2,
        depth:             profile.depth,
        transquant_bypass: profile.bypass,
        input_bytes:       size,
        changed_frames:    0,
        changed_positions: 0,
        recipe_bytes:      0,
        commit:            None,
    };
    let mut offset = track.at;
    let mut template = None;
    let mut display = Vec::new();
    for (frame, &[original, len]) in samples.as_chunks::<2>().0.iter().enumerate() {
        let frame = frame as u32;
        ensure!((15..=65536).contains(&len), "unexpected display size");
        let mut header = [0u8; 14];
        reader.seek(SeekFrom::Start(offset))?;
        reader.read_exact(&mut header)?;
        weighted::hidden(&header, original, frame)
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("unsupported source at frame {frame}"))?;
        offset += u64::from(original);
        display.resize(len as usize, 0);
        reader.seek(SeekFrom::Start(offset))?;
        reader.read_exact(&mut display)?;
        offset += u64::from(len);
        let old = weighted::display(profile, &display, frame, template.as_deref())
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("unsupported display at frame {frame}"))?;
        ensure!(supported.contains(&old), "unknown brightness word in frame {frame}");
        template.get_or_insert_with(|| display.clone());
        let new = column.value(frame).context("missing field")?;
        if new != old {
            report.changed_frames += 1;
            report.changed_positions +=
                new.iter().zip(old).filter(|(x, y)| **x != *y).count() as u64;
        }
    }
    Ok((column, report))
}

pub fn record(args: RelightArgs) -> Result<()> {
    let work = Workspace::open_read_only()?;
    let repo = &work.repo;
    let path = work.path(&args.file)?;
    let parent = repo.find_revision(&args.from)?;
    let manifest = repo.load_commit(&parent)?.manifest;
    let source = repo
        .load_manifest(&manifest)?
        .remove(&path)
        .context("missing recorded movie")?;
    let (column, mut report) = plan(&mut repo.open_entry(&source)?, source.size, Some(&args))?;
    let op = Assembly::column(manifest, path.clone(), source.size, column)
        .map_err(anyhow::Error::msg)?;
    report.recipe_bytes = Recipe::Assembly(op.clone())
        .encode()
        .map_err(anyhow::Error::msg)?
        .len();
    if let Some(branch) = args.branch {
        ensure!(report.changed_frames > 0, "brightness is already set");
        let message = args
            .message
            .unwrap_or_else(|| format!("Set prepared HEVC brightness for {path}"));
        let (commit, entry) = repo.commit_assembly(parent, &branch, op, &message)?;
        report.commit = Some(commit.hash.to_hex());
        report.recipe_bytes = entry.chunks[0].size as usize;
        if !args.json {
            println!("Created {branch} at {}. BLAKE3 {}", commit.hash, entry.content_hash);
            println!("HEAD, index and working files are unchanged.");
        }
    }
    if args.json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        println!(
            "{} of {} display pictures change, {}-bit luma.",
            report.changed_frames, report.frames, report.depth
        );
        println!(
            "{} byte positions change in the {}-byte stream.",
            report.changed_positions, report.input_bytes
        );
        println!("{} recipe bytes.", report.recipe_bytes);
    }
    Ok(())
}
