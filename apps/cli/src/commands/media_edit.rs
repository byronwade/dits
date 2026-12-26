//! Edit recorded bytes on a new branch and stream a revision without checkout.

use std::{
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use clap::{Args, ValueEnum};
use dits_core::{
    assemble::{Assembly, Piece},
    recipe::{Edit, Patch, Transform, MAX_LITERAL},
};

use crate::{commands::workspace::Workspace, store::VerifyOnly};

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Layout {
    Gray8,
    Rgb24,
    Rgba,
    Yuv420p,
    Yuv422p,
    Yuv444p,
}

#[derive(Debug, Args)]
pub struct EditArgs {
    /// Path in the source commit, relative to the current folder
    file:       String,
    /// Source commit or branch
    #[arg(long, default_value = "HEAD")]
    from:       String,
    /// New branch for the edited version. HEAD stays put
    #[arg(short, long)]
    branch:     String,
    /// Commit message
    #[arg(short, long)]
    message:    Option<String>,
    /// Authenticate a local change with a prebuilt verification index
    #[arg(long)]
    indexed:    bool,
    /// Assemble source byte ranges in order. Repeat --copy for each range
    #[arg(long, value_name="OFFSET:LENGTH", conflicts_with_all=["start","length","repeat","brightness","gain_q16","curves","at","indexed"])]
    copy:       Vec<String>,
    /// Select a byte range before applying the edit
    #[arg(long, default_value_t = 0)]
    start:      u64,
    /// Bytes in the selected range (default through EOF)
    #[arg(long)]
    length:     Option<u64>,
    /// Repeat the selected range
    #[arg(long, default_value_t = 1)]
    repeat:     u64,
    /// Saturating code-value offset for raw frames only (-255 to 255)
    #[arg(long,allow_negative_numbers=true,requires="layout",conflicts_with_all=["gain_q16","curves"])]
    brightness: Option<i16>,
    /// Only grade this byte interval (OFFSET:LENGTH), preserving the rest
    #[arg(long, requires = "brightness", value_name = "OFFSET:LENGTH")]
    within:     Option<String>,
    /// Raw layout, no container header. Planar YUV also needs width and height
    #[arg(long, value_enum, requires = "brightness")]
    layout:     Option<Layout>,
    #[arg(long,requires_all=["layout","height"])]
    width:      Option<u32>,
    #[arg(long,requires_all=["layout","width"])]
    height:     Option<u32>,
    /// Signed 16-bit little-endian PCM gain, in units of 1/65536
    #[arg(long, allow_negative_numbers = true, conflicts_with = "curves")]
    gain_q16:   Option<i32>,
    /// Binary file of 1 to 4 consecutive 256-byte per-channel lookup tables
    #[arg(long)]
    curves:     Option<PathBuf>,
    /// Byte position in the result at which to splice
    #[arg(long)]
    at:         Option<u64>,
    /// Number of bytes to remove at --at
    #[arg(long, requires = "at", default_value_t = 0)]
    remove:     u64,
    /// Insert the bytes of a file at --at (up to 8 MiB)
    #[arg(long, requires = "at")]
    insert:     Option<PathBuf>,
}

fn bounded(path: &Path, limit: usize) -> Result<Vec<u8>> {
    ensure!(path.is_file(), "{} is not a regular file", path.display());
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "{} exceeds the {limit}-byte limit", path.display());
    Ok(bytes)
}

fn brightness(args: &EditArgs, length: u64) -> Result<Transform> {
    let delta = args.brightness.context("missing brightness offset")?;
    let layout = args.layout.context("missing raw layout")?;
    let interval = args
        .within
        .as_deref()
        .map(|v| -> Result<_> {
            let (begin, bytes) = v
                .split_once(':')
                .context("--within needs OFFSET:LENGTH in bytes")?;
            Ok((begin.parse::<u64>()?, bytes.parse::<u64>()?))
        })
        .transpose()?;
    let (begin, length) = interval.unwrap_or((0, length));
    let dims = args.width.zip(args.height);
    let (period, active) = match layout {
        Layout::Gray8 | Layout::Rgb24 | Layout::Rgba => {
            let stride = match layout {
                Layout::Gray8 => 1,
                Layout::Rgb24 => 3,
                _ => 4,
            };
            let frame = match dims {
                Some((w, h)) => (u64::from(w) * u64::from(h))
                    .checked_mul(stride)
                    .context("frame size overflow")?,
                None => stride,
            };
            ensure!(
                frame > 0 && begin.is_multiple_of(frame) && length.is_multiple_of(frame),
                "incomplete packed frame or pixel"
            );
            if stride == 4 {
                (4, 3)
            } else {
                (1, 1)
            }
        },
        Layout::Yuv420p | Layout::Yuv422p | Layout::Yuv444p => {
            let (w, h) = dims.context("planar YUV needs --width and --height")?;
            ensure!(w > 0 && h > 0, "empty frame");
            let y = u64::from(w) * u64::from(h);
            let cw = if matches!(layout, Layout::Yuv444p) {
                w
            } else {
                w.div_ceil(2)
            };
            let ch = if matches!(layout, Layout::Yuv420p) {
                h.div_ceil(2)
            } else {
                h
            };
            let frame = (u64::from(cw) * u64::from(ch))
                .checked_mul(2)
                .and_then(|c| c.checked_add(y))
                .context("frame size overflow")?;
            ensure!(
                begin.is_multiple_of(frame) && length.is_multiple_of(frame),
                "incomplete planar frame"
            );
            (frame, y)
        },
    };
    Ok(if interval.is_some() {
        Transform::Region { delta, begin, length, period, active }
    } else {
        Transform::Add { delta, period, active }
    })
}

pub fn edit(args: EditArgs) -> Result<()> {
    let workspace = Workspace::open_read_only()?;
    let repo = &workspace.repo;
    let path = workspace.path(&args.file)?;
    let parent = repo.find_revision(&args.from)?;
    let id = repo.load_commit(&parent)?.manifest;
    let source = repo
        .load_manifest(&id)?
        .remove(&path)
        .with_context(|| format!("'{path}' is absent from {}", args.from))?;
    let length = args.length.unwrap_or(
        source
            .size
            .checked_sub(args.start)
            .context("range begins past EOF")?,
    );
    let mut edit = Edit::source(id, path.clone(), length);
    edit.start = args.start;
    edit.repeat = args.repeat;
    edit.transform = if args.brightness.is_some() {
        brightness(&args, length)?
    } else if let Some(q) = args.gain_q16 {
        Transform::Gain(q)
    } else if let Some(file) = &args.curves {
        let curves = bounded(file, 1024)?;
        ensure!(
            !curves.is_empty() && curves.len() % 256 == 0,
            "expected 1 to 4 tables of 256 bytes"
        );
        Transform::Tables(curves.as_chunks::<256>().0.to_vec())
    } else {
        Transform::Identity
    };
    if let Some(at) = args.at {
        let data = args
            .insert
            .as_deref()
            .map(|p| bounded(p, MAX_LITERAL))
            .transpose()?
            .unwrap_or_default();
        edit.patches.push(Patch { at, remove: args.remove, data });
    }
    let message = args.message.unwrap_or_else(|| format!("Edit {path}"));
    let (commit, entry) = if !args.copy.is_empty() {
        let mut pieces = Vec::<Piece>::new();
        for range in &args.copy {
            let (a, n) = range
                .split_once(':')
                .context("--copy needs OFFSET:LENGTH in bytes")?;
            let (at, length) = (a.parse::<u64>()?, n.parse::<u64>()?);
            ensure!(
                length > 0 && at.checked_add(length).is_some_and(|end| end <= source.size),
                "invalid copy range"
            );
            if let Some(Piece::Copy { at: start, length: previous }) = pieces.last_mut() {
                if *start + *previous == at {
                    *previous += length;
                    continue;
                }
            }
            pieces.push(Piece::Copy { at, length });
        }
        let assembly = Assembly { manifest: id, path, source_size: source.size, pieces };
        repo.commit_assembly(parent, &args.branch, assembly, &message)?
    } else if args.indexed {
        let count = dits_core::range_index::Plan::new(source.size, &edit)
            .map_err(anyhow::Error::msg)?
            .touched();
        let result = repo.commit_indexed_edit(parent, &args.branch, edit, &message)?;
        println!("Authenticated {count} affected 4 MiB block(s) against the original file ID.");
        result
    } else {
        repo.commit_edit(parent, &args.branch, edit, &message)?
    };
    println!("Created {} at {}", args.branch, commit.hash);
    println!(
        "{} logical bytes, {} recipe bytes, verified BLAKE3 {}",
        entry.size, entry.chunks[0].size, entry.content_hash
    );
    println!("HEAD, index and working files are unchanged.");
    Ok(())
}

#[derive(Args, Debug)]
pub struct CatArgs {
    /// Recorded file to stream
    file:        String,
    /// Branch, tag or commit
    #[arg(short, long, default_value = "HEAD")]
    source:      String,
    /// First byte to read
    #[arg(long, default_value_t = 0)]
    offset:      u64,
    /// Number of bytes (default through EOF)
    #[arg(long)]
    length:      Option<u64>,
    /// Write to a new file instead of stdout
    #[arg(short, long)]
    output:      Option<PathBuf>,
    /// Verify the full recorded file and print only its BLAKE3 hash and length
    #[arg(long,conflicts_with_all=["output","offset","length"])]
    verify_only: bool,
    /// Cache a local BLAKE3 tree during full verification for subsequent
    /// --indexed edits
    #[arg(long, requires = "verify_only")]
    build_index: bool,
}

pub fn cat(args: CatArgs) -> Result<()> {
    let w = Workspace::open_read_only()?;
    let repo = &w.repo;
    let path = w.path(&args.file)?;
    let entry = repo
        .manifest_of(&repo.find_revision(&args.source)?)?
        .remove(&path)
        .ok_or_else(|| anyhow!("file '{path}' is absent from {}", args.source))?;
    if args.verify_only {
        if args.build_index {
            let bytes = repo.build_verification_index(&entry)?;
            eprintln!("Verified and cached {bytes} bytes in the local verification index.");
        } else {
            repo.materialize(&entry, &mut VerifyOnly)?;
        }
        println!("{} {}", entry.content_hash, entry.size);
        return Ok(());
    }
    let available = entry
        .size
        .checked_sub(args.offset)
        .context("range begins past EOF")?;
    let length = args.length.unwrap_or(available);
    ensure!(length <= available, "range ends past EOF");
    let mut reader = repo.open_entry(&entry)?;
    let copy = |out: &mut dyn Write| -> Result<()> {
        reader.seek(SeekFrom::Start(args.offset))?;
        if io::copy(&mut (&mut reader).take(length), out)? != length {
            bail!("short read");
        }
        if length == entry.size {
            reader.verify_to_end()?;
        }
        out.flush()?;
        Ok(())
    };
    if let Some(output) = args.output {
        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .canonicalize()?;
        ensure!(!parent.starts_with(repo.dits_dir()), "cannot export inside repository metadata");
        ensure!(output.symlink_metadata().is_err(), "refusing to replace {}", output.display());
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        copy(temp.as_file_mut())?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(output).map_err(|e| e.error)?;
    } else {
        copy(&mut io::stdout().lock())?;
    }
    Ok(())
}
