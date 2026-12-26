//! Assign absolute luma and chroma parameters in a prepared, video-only HEVC
//! MP4. Parsing is only for authoring. Replay merely substitutes a fixed-width
//! field.

mod shared;

use std::{
    collections::BTreeSet,
    io::{Read, Seek, SeekFrom},
};

use anyhow::{ensure, Context, Result};
use clap::Args;
use dits_core::{
    assemble::Assembly,
    column::{Column, Key, Layout},
    recipe::{Edit, Recipe},
    weighted::{
        self,
        color::{self, Channels},
        WITHIN,
    },
};
use serde::Serialize;

use super::workspace::Workspace;
use crate::store::movie::video_track;

#[derive(Debug, Args)]
pub struct RelightArgs {
    /// Trusted video-only MP4 produced by prepare-hevc or the research adapter.
    file:        String,
    #[arg(long, default_value = "HEAD")]
    from:        String,
    /// Create a branch without changing the working movie.
    #[arg(short, long, required_unless_present_any = ["dry_run","build_index"], conflicts_with = "dry_run")]
    branch:      Option<String>,
    /// Absolute signed offset (-128..127). Multiplied by four for 10-bit video.
    #[arg(
        long,
        allow_negative_numbers = true,
        required_unless_present_any = ["build_index","key","gain","contrast","saturation","cb_gain","cr_gain","cb_offset","cr_offset"],
        conflicts_with = "key"
    )]
    offset:      Option<i8>,
    /// Linear interpolation between zero-based FRAME:OFFSET keys. Repeat in
    /// order.
    #[arg(long, value_name = "FRAME:OFFSET")]
    key:         Vec<String>,
    /// Luma gain at zero. Exact multiple of 1/128, e.g. 1.25 or 5/4. Requires
    /// color preparation.
    #[arg(long, value_parser=gain, value_name="RATIO")]
    gain:        Option<u8>,
    /// Luma gain about midpoint 128. Requires color preparation.
    #[arg(long,value_parser=midpoint,value_name="RATIO",conflicts_with_all=["gain","offset","key"])]
    contrast:    Option<u8>,
    /// Both chroma gains about midpoint 128. Requires color preparation.
    #[arg(long,value_parser=midpoint,value_name="RATIO",conflicts_with_all=["cb_gain","cr_gain","cb_offset","cr_offset"])]
    saturation:  Option<u8>,
    /// Cb gain at zero, in increments of 1/128.
    #[arg(long,value_parser=gain,value_name="RATIO")]
    cb_gain:     Option<u8>,
    /// Cr gain at zero, in increments of 1/128.
    #[arg(long,value_parser=gain,value_name="RATIO")]
    cr_gain:     Option<u8>,
    /// Signed Cb offset in 8-bit units.
    #[arg(long, allow_negative_numbers = true)]
    cb_offset:   Option<i8>,
    /// Signed Cr offset in 8-bit units.
    #[arg(long, allow_negative_numbers = true)]
    cr_offset:   Option<i8>,
    /// Replay once and cache authenticated headers locally for future edits.
    #[arg(long,conflicts_with_all=["indexed","dry_run","branch","message","offset","key","contrast","saturation","gain","cb_gain","cb_offset","cr_gain","cr_offset"])]
    build_index: bool,
    /// Verify the change from a previously checked local field index.
    #[arg(long)]
    indexed:     bool,
    /// Check sample boundaries and count byte changes only.
    #[arg(long)]
    dry_run:     bool,
    #[arg(long)]
    json:        bool,
    #[arg(short, long)]
    message:     Option<String>,
}

#[derive(Serialize)]
struct Report {
    index_bytes:       u64,
    shared_slots:      u32,
    retained_bytes:    u64,
    color:             bool,
    gains_128:         [u8; 3],
    offsets_8:         [Option<i8>; 3],
    frames:            u32,
    depth:             u8,
    transquant_bypass: bool,
    input_bytes:       u64,
    changed_frames:    u32,
    changed_positions: u64,
    recipe_bytes:      usize,
    commit:            Option<String>,
}

// Decimal and fractional arguments are exact. Never round a request
// silently to a nearby representable ratio.
fn gain(text: &str) -> Result<u8, &'static str> {
    let message = "use an exact gain from 0 through 255/128 in steps of 1/128";
    let parse = |x: &str| -> Result<u64, &'static str> {
        if x.is_empty() || !x.bytes().all(|v| v.is_ascii_digit()) {
            return Err(message);
        }
        x.parse().map_err(|_| message)
    };
    let (num, den) = if let Some((a, b)) = text.split_once('/') {
        (parse(a)?, parse(b)?)
    } else if let Some((a, b)) = text.split_once('.') {
        let b = b.trim_end_matches('0');
        if b.len() > 7 {
            return Err(message);
        }
        let whole = if a.is_empty() { 0 } else { parse(a)? };
        let den = 10_u64.pow(b.len() as u32);
        let tail = if b.is_empty() { 0 } else { parse(b)? };
        if whole > 1 || text == "." {
            return Err(message);
        }
        (whole * den + tail, den)
    } else {
        (parse(text)?, 1)
    };
    let mul = u128::from(num) * 128;
    let by = u128::from(den);
    if by == 0 || !mul.is_multiple_of(by) {
        return Err(message);
    }
    u8::try_from(mul / by).map_err(|_| message)
}

fn midpoint(text: &str) -> Result<u8, &'static str> {
    let value = gain(text)?;
    if value == 0 {
        return Err("zero gain about the midpoint would require offset +128");
    }
    Ok(value)
}

fn controls(args: &RelightArgs) -> Channels {
    let centered = |n: u8| (128i16 - i16::from(n)) as i8;
    let uv = args.saturation.map(centered);
    Channels {
        gain:   [
            args.contrast.or(args.gain).unwrap_or(128),
            args.saturation.or(args.cb_gain).unwrap_or(128),
            args.saturation.or(args.cr_gain).unwrap_or(128),
        ],
        offset: [
            args.contrast.map(centered).or(args.offset).unwrap_or(0),
            uv.or(args.cb_offset).unwrap_or(0),
            uv.or(args.cr_offset).unwrap_or(0),
        ],
    }
}

fn assignment(
    args: &RelightArgs,
    layout: Layout,
    channels: Channels,
    color: bool,
) -> Result<Column> {
    ensure!(
        color || channels == Channels::lift(channels.offset[0]),
        "this copy supports only brightness. Prepare a fresh copy with --color"
    );
    let mut keys = Vec::new();
    for text in &args.key {
        let (item, value) = text.split_once(':').context("expected FRAME:OFFSET")?;
        keys.push(Key {
            item:  item.parse()?,
            value: (128 + i16::from(value.parse::<i8>()?)) as u8,
        });
    }
    let patterns = if keys.is_empty() {
        if color {
            channels.encode().to_vec()
        } else {
            weighted::control(channels.offset[0]).to_vec()
        }
    } else {
        ensure!(keys.len() >= 2, "give at least two keys or use --offset");
        if color {
            let mut current = channels;
            (i8::MIN..=i8::MAX)
                .flat_map(|y| {
                    current.offset[0] = y;
                    current.encode()
                })
                .collect()
        } else {
            weighted::palette().as_flattened().to_vec()
        }
    };
    Column::new(layout, patterns, keys).map_err(anyhow::Error::msg)
}

pub(super) fn validate_new(
    file: &mut std::fs::File,
    frames: u32,
    depth: u8,
    color: bool,
    shared: bool,
) -> Result<()> {
    let size = file.metadata()?.len();
    let track = video_track(file, size, true)?;
    ensure!(shared == track.metadata.shared.is_some(), "wrong output layout");
    let report = if shared {
        shared::plan(file, &track, size, None)?.1
    } else {
        plan(file, size, None)?.1
    };
    ensure!(
        report.frames == frames
            && report.depth == depth
            && report.color == color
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
    ensure!(track.metadata.shared.is_none(), "expected interleaved display samples");
    let profile = track.metadata.hevc.context("missing HEVC profile")?;
    let samples = &track.metadata.sizes;
    ensure!(
        samples.len() % 2 == 0 && track.table > 0,
        "expected source/display pairs and a size table"
    );
    let mut first = [0; 9];
    reader.seek(SeekFrom::Start(track.at + u64::from(samples[0])))?;
    reader.read_exact(&mut first)?;
    let color = weighted::has_color(&first).map_err(anyhow::Error::msg)?;
    let layout = Layout {
        at:      track.at,
        length:  track.length,
        table:   track.table,
        records: samples.len() as u32,
        stride:  2,
        phase:   1,
        within:  WITHIN,
        width:   if color { color::WIDTH as u16 } else { 3 },
    };
    layout.validate(size).map_err(anyhow::Error::msg)?;
    let supported: BTreeSet<_> = if color {
        BTreeSet::new()
    } else {
        weighted::palette().into_iter().collect()
    };
    let channels = args.map(controls).unwrap_or_default();
    let column = match args {
        Some(args) => assignment(args, layout, channels, color)?,
        None => {
            let neutral = if color {
                channels.encode().to_vec()
            } else {
                weighted::IDENTITY.to_vec()
            };
            Column::new(layout, neutral, vec![]).map_err(anyhow::Error::msg)?
        },
    };
    let mut offsets = channels.offset.map(Some);
    if !column.keys().is_empty() {
        offsets[0] = None;
    }
    let mut report = Report {
        retained_bytes: 0,
        index_bytes: 0,
        shared_slots: 0,
        color,
        gains_128: channels.gain,
        offsets_8: offsets,
        frames: layout.records / 2,
        depth: profile.depth,
        transquant_bypass: profile.bypass,
        input_bytes: size,
        changed_frames: 0,
        changed_positions: 0,
        recipe_bytes: 0,
        commit: None,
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
        let old = weighted::display(profile, color, &display, frame, template.as_deref())
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("unsupported display at frame {frame}"))?;
        if color {
            Channels::decode(old.try_into()?)
                .map_err(anyhow::Error::msg)
                .with_context(|| format!("invalid color field at frame {frame}"))?;
        } else {
            ensure!(supported.contains(old), "unknown brightness word in frame {frame}");
        }
        template.get_or_insert_with(|| display.clone());
        let new = column.value(frame).context("missing field")?;
        if new != old {
            report.changed_frames += 1;
            report.changed_positions += new.iter().zip(old).filter(|(x, y)| x != y).count() as u64;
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
    let mut reader = repo.open_entry(&source)?;
    let track = video_track(&mut reader, source.size, true)
        .context("expected prepared HEVC MP4, see dits prepare-hevc")?;
    let shared = track.metadata.shared.is_some();
    let mut cache = None;
    let (program, mut report) = if shared {
        let (patches, report) = shared::plan(&mut reader, &track, source.size, Some(&args))?;
        let mut edit = Edit::source(manifest, path.clone(), source.size);
        edit.patches = patches;
        (Recipe::Edit(edit), report)
    } else {
        drop(track);
        let (column, report) = if args.indexed || args.build_index {
            let bytes = if args.build_index {
                repo.build_hevc_index(&source)?
            } else {
                0
            };
            let mut index = repo.open_field_index(&source)?;
            let (column, mut report) = plan(&mut index, source.size, Some(&args))?;
            report.index_bytes = bytes.max(index.cache_bytes());
            report.retained_bytes = index.retained_bytes();
            cache = Some(index);
            (column, report)
        } else {
            plan(&mut reader, source.size, Some(&args))?
        };
        let op = Assembly::column(manifest, path.clone(), source.size, column)
            .map_err(anyhow::Error::msg)?;
        (Recipe::Assembly(op), report)
    };
    if args.build_index {
        if shared {
            report.index_bytes = repo.build_hevc_index(&source)?;
        }
        if args.json {
            println!(
                "{}",
                serde_json::json!({
                    "content_hash":source.content_hash.to_hex(),"input_bytes":source.size,
                    "index_bytes":report.index_bytes,"retained_bytes":report.retained_bytes,
                    "frames":report.frames,"color":report.color,"depth":report.depth,
                    "shared_slots":report.shared_slots
                })
            );
        } else {
            println!(
                "Verified {} bytes. Saved {} bytes of verification index locally.",
                source.size, report.index_bytes
            );
        }
        return Ok(());
    }
    report.recipe_bytes = program.encode().map_err(anyhow::Error::msg)?.len();
    if let Some(branch) = args.branch {
        ensure!(report.changed_frames > 0, "these values are already set");
        let message = args
            .message
            .unwrap_or_else(|| format!("Set prepared HEVC display for {path}"));
        let (commit, entry) = match program {
            Recipe::Edit(edit) if args.indexed && source.size > dits_core::range_index::WIDTH => {
                repo.commit_indexed_edit(parent, &branch, edit, &message)?
            },
            Recipe::Edit(edit) => repo.commit_edit(parent, &branch, edit, &message)?,
            Recipe::Assembly(op) => match cache {
                Some(index) => repo.commit_indexed_column(parent, &branch, op, &message, index)?,
                None => repo.commit_assembly(parent, &branch, op, &message)?,
            },
            _ => anyhow::bail!("unexpected display operation"),
        };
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
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rational_gains_are_exact_and_unrepresentable_requests_are_refused() {
        for n in 0..=255 {
            for arg in [format!("{n}/128"), format!("{:.7}", f64::from(n) / 128.)] {
                assert_eq!(gain(&arg).unwrap(), n);
            }
        }
        assert_eq!(gain(".5").unwrap(), 64);
        for text in [
            "",
            "NaN",
            "1.01",
            "1/10",
            "0/0",
            "1/0",
            "2",
            "1.99218751",
            "-1",
            ".",
            "123456789012345678901234",
        ] {
            assert!(gain(text).is_err(), "{text}");
        }
        assert!(midpoint("0").is_err());
    }
}
