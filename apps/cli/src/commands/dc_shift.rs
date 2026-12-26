//! Authored ProRes luma effect. The visual shift is quantized. Only
//! byte-exact reconstruction of the actual MOV is a version guarantee.

use std::io::{Read, Seek, SeekFrom};

use anyhow::{ensure, Context, Result};
use clap::{Args, ValueEnum};
use dits_core::{
    assemble::{Assembly, Piece},
    prores::{Policy, Processor, Run},
    recipe::MAX_BLOCK_SIZE,
};
use serde::Serialize;

use super::{
    matrix_scale::{prores_track, Track},
    workspace::Workspace,
};
use crate::store::EntryReader;

#[derive(Debug, Clone, Copy, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
enum Fit {
    /// Preserve each first code width. Few byte changes, potentially visible
    /// errors.
    Prefix,
    /// Preserve every slice and luma plane size.
    Plane,
    /// Share up to eight bytes across slice boundaries within a frame.
    Frame,
    /// Closest constrained DC values. May change MOV length and displace later
    /// bytes.
    Nearest,
}

impl From<Fit> for Policy {
    fn from(value: Fit) -> Self {
        match value {
            Fit::Prefix => Self::Prefix,
            Fit::Plane => Self::Plane,
            Fit::Frame => Self::Frame,
            Fit::Nearest => Self::Nearest,
        }
    }
}

#[derive(Debug, Args)]
pub struct DcShiftArgs {
    /// Trusted, single-track progressive ProRes 422 MOV.
    file:         String,
    #[arg(long, default_value = "HEAD")]
    from:         String,
    /// Fresh branch containing the resulting movie.
    #[arg(short, long, required_unless_present = "dry_run", conflicts_with = "dry_run")]
    branch:       Option<String>,
    /// Target offset in 10-bit code values from -255 to 255. Approximate.
    #[arg(long, allow_negative_numbers = true)]
    delta:        i16,
    /// Specify which boundaries to preserve.
    #[arg(long, value_enum)]
    policy:       Fit,
    /// Refuse to publish if any slice exceeds this DC shift error in
    /// code units. This does not bound decoded pixel error.
    #[arg(long)]
    max_dc_error: Option<u16>,
    /// Measure DC error and changed bytes without writing a revision.
    #[arg(long)]
    dry_run:      bool,
    #[arg(long)]
    json:         bool,
    #[arg(short, long)]
    message:      Option<String>,
}

#[derive(Serialize)]
struct Report {
    policy:            Fit,
    delta:             i16,
    reused_frames:     u64,
    frames:            usize,
    slices:            u64,
    shifted:           u64,
    resized:           u64,
    repacked:          u64,
    max_dc_error:      f64,
    rms_dc_error:      f64,
    input_bytes:       u64,
    output_bytes:      u64,
    changed_positions: Option<u64>,
    recipe_bytes:      usize,
    commit:            Option<String>,
}

fn assemble(track: Track, run: Run, sizes: Vec<u32>, size: u64) -> Result<Vec<Piece>> {
    // Keep all positions in original source coordinates. Table edits
    // also account for moved chunks and, when necessary, a larger moov.
    let mut edits = Vec::new();
    if !sizes.is_empty() {
        let metadata = track
            .metadata
            .resize(track.movie, track.wide_moov, &sizes)
            .map_err(anyhow::Error::msg)?;
        for edit in metadata {
            edits.push((edit.at, edit.remove as u64, Piece::Literal(edit.data)));
        }
        if run.output_len() != track.length {
            let field = if track.wide {
                (run.output_len() + 16).to_be_bytes().to_vec()
            } else {
                u32::try_from(run.output_len() + 8)
                    .context("a 32-bit mdat cannot grow beyond 4 GiB")?
                    .to_be_bytes()
                    .to_vec()
            };
            edits.push((track.at - 8, field.len() as u64, Piece::Literal(field)));
        }
    }
    edits.push((track.at, track.length, Piece::ProRes(run)));
    edits.sort_by_key(|(at, _, _)| *at);
    let mut pieces = Vec::new();
    let mut pos = 0;
    for (at, len, piece) in edits {
        ensure!(pos <= at && at + len <= size, "overlapping MOV fields");
        if at > pos {
            pieces.push(Piece::Copy { at: pos, length: at - pos })
        }
        if let (Some(Piece::Literal(previous)), Piece::Literal(bytes)) = (pieces.last_mut(), &piece)
        {
            previous.extend(bytes);
        } else {
            pieces.push(piece);
        }
        pos = at + len;
    }
    if pos < size {
        pieces.push(Piece::Copy { at: pos, length: size - pos })
    }
    Ok(pieces)
}

fn plan(mut reader: EntryReader<'_>, args: &DcShiftArgs) -> Result<(Vec<Piece>, Report)> {
    let track = prores_track(&mut reader)?;
    let mut report = Report {
        policy:            args.policy,
        delta:             args.delta,
        reused_frames:     0,
        frames:            track.metadata.sizes.len(),
        slices:            0,
        shifted:           0,
        resized:           0,
        repacked:          0,
        max_dc_error:      0.,
        rms_dc_error:      0.,
        input_bytes:       reader.size(),
        output_bytes:      0,
        changed_positions: Some(0),
        recipe_bytes:      0,
        commit:            None,
    };
    reader.seek(SeekFrom::Start(track.at))?;
    let mut input = Vec::new();
    let mut changes = Vec::new();
    let mut processor = Processor::default();
    let mut sizes = Vec::new();
    let mut sum = 0u128;
    let mut blocks = 0u64;
    for (i, &len) in track.metadata.sizes.iter().enumerate() {
        ensure!(len <= MAX_BLOCK_SIZE, "ProRes frame {i} exceeds 16 MiB");
        input.resize(len as usize, 0);
        reader.read_exact(&mut input)?;
        track.metadata.luma(&input, i).map_err(anyhow::Error::msg)?;
        let frame = processor
            .apply(&input, args.delta, args.policy.into())
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("cannot adjust ProRes frame {i}"))?;
        let stats = frame.stats;
        report.slices += stats.slices;
        report.resized += stats.resized;
        report.repacked += stats.repacked;
        report.shifted += stats.shifted;
        blocks += stats.blocks;
        sum += u128::from(stats.loss);
        report.max_dc_error = report.max_dc_error.max(f64::from(stats.max_error) / 32.);
        if let Some(limit) = args.max_dc_error {
            ensure!(
                stats.max_error <= u32::from(limit) * 32,
                "frame {i} exceeds --max-dc-error {limit} (DC error {} code values)",
                f64::from(stats.max_error) / 32.
            );
        }
        if matches!(args.policy, Fit::Nearest) {
            changes.push(frame.data.len() as i32 - len as i32);
            sizes.push(frame.data.len() as u32);
        } else {
            ensure!(input.len() == frame.data.len(), "DC shift violated frame size budget")
        }
        if input.len() != frame.data.len() {
            report.changed_positions = None
        } else if let Some(ref mut changed) = report.changed_positions {
            *changed += frame.known_differences.unwrap_or_else(|| {
                input
                    .iter()
                    .zip(&frame.data)
                    .filter(|(a, b)| a != b)
                    .count() as u64
            });
        }
    }
    report.reused_frames = processor.hits();
    report.rms_dc_error = (sum as f64 / blocks as f64).sqrt() / 32.;
    if changes.iter().all(|&d| d == 0) {
        sizes.clear()
    }
    let run = Run::new(
        track.at,
        track.length,
        track.table,
        report.frames as u32,
        args.delta,
        args.policy.into(),
        changes,
    )
    .map_err(anyhow::Error::msg)?;
    let pieces = assemble(track, run, sizes, reader.size())?;
    report.output_bytes = pieces.iter().map(Piece::size).sum();
    Ok((pieces, report))
}

pub fn record(args: DcShiftArgs) -> Result<()> {
    let w = Workspace::open_read_only()?;
    let repo = &w.repo;
    let path = w.path(&args.file)?;
    let parent = repo.find_revision(&args.from)?;
    let manifest = repo.load_commit(&parent)?.manifest;
    let source = repo
        .load_manifest(&manifest)?
        .remove(&path)
        .context("missing source file")?;
    let (pieces, mut report) = plan(repo.open_entry(&source)?, &args)?;
    let assembly = Assembly { manifest, path: path.clone(), source_size: source.size, pieces };
    let program = dits_core::recipe::Recipe::Assembly(assembly.clone());
    report.recipe_bytes = program.encode().map_err(anyhow::Error::msg)?.len();
    ensure!(
        program.output_size().map_err(anyhow::Error::msg)? == report.output_bytes,
        "wrong output length"
    );
    if let Some(branch) = args.branch {
        ensure!(report.shifted > 0, "no representable DC change under this policy");
        let note = args.message.unwrap_or_else(|| {
            format!("Shift ProRes DC in {path} by {} ({:?})", args.delta, args.policy)
        });
        let (commit, entry) = repo.commit_assembly(parent, &branch, assembly, &note)?;
        report.commit = Some(commit.hash.to_hex());
        if !args.json {
            println!("Created {branch} at {}. BLAKE3 {}", commit.hash, entry.content_hash);
            println!("HEAD, index and working files are unchanged.");
        }
    }
    if args.json {
        println!("{}", serde_json::to_string(&report)?)
    } else {
        println!(
            "{} of {} slices shifted over {} frames",
            report.shifted, report.slices, report.frames
        );
        println!(
            "Requested {} code values. Approximate DC shift, RMS error {:.3}, maximum {:.3}.",
            report.delta, report.rms_dc_error, report.max_dc_error
        );
        println!("Decoded pixel errors can differ. Review the result visually.");
        println!("{} recipe bytes, {} output bytes", report.recipe_bytes, report.output_bytes);
        if let Some(n) = report.changed_positions {
            println!("{n} byte positions change.")
        } else {
            println!("Frame sizes change. Subsequent bytes may move.")
        }
    }
    Ok(())
}
