//! Author a fixed-width byte permutation over a pinned immutable source.
use std::io::Read;

use anyhow::{ensure, Context, Result};
use clap::{ArgGroup, Args, ValueEnum};
use dits_core::{
    assemble::Assembly,
    reverse::{self, Axis, Reverse},
    sample_layout::LIMIT,
};

use super::workspace::Workspace;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Direction {
    Horizontal,
    Vertical,
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("kind").required(true).args(["mirror", "audio", "unit_bytes"])))]
pub struct ReverseArgs {
    /// Recorded path relative to the current folder
    file:       String,
    #[arg(long, default_value = "HEAD")]
    from:       String,
    /// New branch. The source branch and working file stay in place.
    #[arg(short, long)]
    branch:     String,
    /// Mirror a supported uncompressed BMP, PGM, PPM or single-strip TIFF
    #[arg(long, value_enum)]
    mirror:     Option<Direction>,
    /// Reverse PCM sample instants in a supported WAVE or AIFF
    #[arg(long)]
    audio:      bool,
    /// Raw data. Preserve this many bytes together, e.g. one video frame.
    #[arg(long)]
    unit_bytes: Option<u64>,
    /// Number of items per group. The default uses one group.
    #[arg(long, requires = "unit_bytes")]
    items:      Option<u64>,
    /// Bytes of unchanged padding after each group
    #[arg(long, requires = "items")]
    padding:    Option<u64>,
    /// Raw data only. Limit the operation to this exact byte range
    #[arg(long, requires = "unit_bytes", value_name = "START:LENGTH")]
    within:     Option<String>,
    #[arg(short, long)]
    message:    Option<String>,
}

impl ReverseArgs {
    fn raw(&self, size: u64, unit: u64) -> Result<Reverse> {
        let (start, length) = match &self.within {
            None => (0, size),
            Some(range) => {
                let (a, b) = range
                    .split_once(':')
                    .context("--within needs START:LENGTH in bytes")?;
                (a.parse::<u64>()?, b.parse::<u64>()?)
            },
        };
        let pad = self.padding.unwrap_or(0);
        ensure!(unit != 0, "unit size must be positive");
        let items = self.items.unwrap_or(length / unit);
        let stride = unit
            .checked_mul(items)
            .and_then(|n| n.checked_add(pad))
            .context("group size overflow")?;
        ensure!(stride != 0 && length.is_multiple_of(stride), "expected complete groups");
        let op =
            Reverse::new(start, unit, items, pad, length / stride).map_err(anyhow::Error::msg)?;
        ensure!(start + length <= size, "range outside source file");
        Ok(op)
    }
}

pub fn record(args: ReverseArgs) -> Result<()> {
    let w = Workspace::open_read_only()?;
    let repo = &w.repo;
    let path = w.path(&args.file)?;
    let parent = repo.find_revision(&args.from)?;
    let id = repo.load_commit(&parent)?.manifest;
    let entry = repo
        .load_manifest(&id)?
        .remove(&path)
        .context("master absent from source revision")?;
    let op = if let Some(unit) = args.unit_bytes {
        args.raw(entry.size, unit)?
    } else {
        let mut prefix = vec![0; entry.size.min(LIMIT as u64) as usize];
        repo.open_entry(&entry)?.read_exact(&mut prefix)?;
        if args.audio {
            reverse::sound(&prefix, entry.size)
        } else {
            let direction = match args.mirror.context("missing mirror direction")? {
                Direction::Horizontal => Axis::Horizontal,
                Direction::Vertical => Axis::Vertical,
            };
            reverse::photo(&prefix, entry.size, direction)
        }
        .map_err(anyhow::Error::msg)?
    };
    let plan = Assembly::reverse(id, path, entry.size, op).map_err(anyhow::Error::msg)?;
    let message = args
        .message
        .unwrap_or_else(|| format!("Reverse records in {}", args.file));
    let (commit, result) = repo.commit_assembly(parent, &args.branch, plan, &message)?;
    println!("Created {} at {}", args.branch, commit.hash);
    println!(
        "{} logical bytes, {} recipe bytes, verified BLAKE3 {}",
        result.size, result.chunks[0].size, result.content_hash
    );
    println!("HEAD, index and working files are unchanged.");
    Ok(())
}
