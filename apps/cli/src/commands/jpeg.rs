//! Explicit, coefficient-domain edits of trusted baseline JPEGs. A
//! prepared copy is optional. The byte replay program needs no decoder.
use std::{
    fs::File,
    io::{Read, Write},
    path::PathBuf,
};

use anyhow::{ensure, Context, Result};
use clap::Args;
use dits_core::{
    jpeg::{self, Change, MAX_JPEG},
    Hasher,
};
use serde_json::json;

use super::workspace::Workspace;

#[derive(Debug, Args)]
pub struct PrepareJpegArgs {
    /// Trusted 8-bit baseline grayscale or YCbCr JPEG, at most 64 MiB.
    input:  PathBuf,
    /// New .jpg or .jpeg file. Keep the original.
    output: PathBuf,
    #[arg(long)]
    json:   bool,
}

pub fn prepare(args: PrepareJpegArgs) -> Result<()> {
    let (input, parent, target) =
        super::prepared_paths(&args.input, &args.output, &["jpg", "jpeg"])?;
    let mut data = Vec::new();
    File::open(input)?
        .take(MAX_JPEG as u64 + 1)
        .read_to_end(&mut data)?;
    let prep = jpeg::prepare(&data).map_err(anyhow::Error::msg)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(&prep.bytes)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(&target).map_err(|e| e.error)?;
    if args.json {
        println!(
            "{}",
            json!({
                "source_bytes": data.len(), "prepared_bytes": prep.bytes.len(),
                "source_blake3": Hasher::hash(&data).to_hex(),
                "prepared_blake3": Hasher::hash(&prep.bytes).to_hex(),
                "coefficient_tokens_blake3": prep.tokens.to_hex(),
                "control_at": prep.control_at, "y_blocks":prep.y_blocks,
                "quantizer":prep.quantizer, "swapped_ac":prep.swapped_ac,
                "restarts_removed":prep.restarts_removed,
            })
        );
    } else {
        println!(
            "Prepared {} ({} bytes, original {} bytes).",
            target.display(),
            prep.bytes.len(),
            data.len()
        );
        println!("Verified the coefficient stream. The original remains unchanged.");
        println!("Add and commit this copy, then use jpeg-shift --fixed for representable shifts.");
    }
    Ok(())
}

#[derive(Debug, Args)]
pub struct JpegShiftArgs {
    /// Trusted recorded 8-bit baseline JPEG, at most 64 MiB.
    file:     String,
    /// Recorded input file, relative to this revision.
    #[arg(long, default_value = "HEAD")]
    from:     String,
    /// New branch. The source, working files and index stay unchanged.
    #[arg(short, long, required_unless_present = "dry_run", conflicts_with = "dry_run")]
    branch:   Option<String>,
    /// Desired luma change in code values (-255..255). Rounded to the
    /// nearest DC step. Decoders may round or clip individual pixels.
    #[arg(long, allow_negative_numbers = true)]
    delta:    i16,
    /// Require an exact DC shift before decoding and clipping.
    #[arg(long)]
    exact_dc: bool,
    /// Refuse a change in bit alignment, escape count or Huffman table.
    #[arg(long)]
    fixed:    bool,
    /// Inspect the effect without creating a branch.
    #[arg(long)]
    dry_run:  bool,
    #[arg(short, long)]
    message:  Option<String>,
    #[arg(long)]
    json:     bool,
}

pub fn record(args: JpegShiftArgs) -> Result<()> {
    let w = Workspace::open_read_only()?;
    let repo = &w.repo;
    let path = w.path(&args.file)?;
    let parent = repo.find_revision(&args.from)?;
    let manifest = repo.load_commit(&parent)?.manifest;
    let source = repo
        .load_manifest(&manifest)?
        .remove(&path)
        .context("missing source JPEG")?;
    ensure!(source.size <= MAX_JPEG as u64, "JPEG exceeds 64 MiB");
    let data = repo.reconstruct_entry_bytes(&source)?;
    let op =
        jpeg::shift(&data, args.delta, args.exact_dc, args.fixed).map_err(anyhow::Error::msg)?;
    let recipe = op.recipe(manifest, path.clone());
    let mut recipe_bytes = recipe.encode().map_err(anyhow::Error::msg)?.len() as u64;
    let mut commit = None;
    if let Some(branch) = args.branch {
        let message = args
            .message
            .unwrap_or_else(|| format!("Shift JPEG luma DC in {path} by {} steps", op.dc));
        let (id, entry) = repo.commit_expected(parent, &branch, recipe, &message, op.expected)?;
        recipe_bytes = entry.chunks[0].size;
        commit = Some(id.hash.to_hex());
        if !args.json {
            println!("Created {branch} at {}. Verified BLAKE3 {}", id.hash, entry.content_hash);
            println!("HEAD, index and working files are unchanged.");
        }
    }
    let effective = f64::from(op.dc * i32::from(op.quantizer)) / 8.;
    if args.json {
        println!(
            "{}",
            json!({
                "commit":commit,"expected_blake3":op.expected.to_hex(),
                "delta":args.delta, "quantized_dc":op.dc,"quantizer":op.quantizer,
                "effective_dc_shift":effective,"y_blocks":op.y_blocks,"intervals":op.intervals,
                "codes_added":op.codes_added,"repacked_intervals":op.repacked,
                "fixed":matches!(op.change,Change::Fixed(_)),
                "source_bytes":op.input, "output_bytes":op.output,
                "changed_positions":op.positions,"recipe_bytes":recipe_bytes,
            })
        );
    } else {
        println!(
            "Shifted {} luma blocks by {effective} code values before clipping and rounding.",
            op.y_blocks
        );
        println!("{recipe_bytes} recipe bytes. {} output bytes.", op.output);
        if let Some(changed) = op.positions {
            println!("{changed} byte positions change.");
        } else {
            println!("The compressed byte length changes.");
        }
        println!("Review the decoded result for clipping and color changes.");
    }
    Ok(())
}
