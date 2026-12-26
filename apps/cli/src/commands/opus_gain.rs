//! Change playback gain in an existing Ogg Opus file. No transcoding.
//! The page checksum and signed Q8 field are ordinary byte patches.
use std::io::Read;

use anyhow::{ensure, Context, Result};
use clap::Args;
use dits_core::{
    opus,
    range_index::WIDTH,
    recipe::{Edit, Recipe},
};

use super::workspace::Workspace;

#[derive(Debug, Args)]
pub struct OpusGainArgs {
    /// Trusted recorded Ogg Opus file. Sets the first logical stream only.
    file:     String,
    /// Revision or branch holding the source file
    #[arg(long, default_value = "HEAD")]
    from:     String,
    /// Commit to a fresh branch without changing local files
    #[arg(short, long, required_unless_present = "dry_run", conflicts_with = "dry_run")]
    branch:   Option<String>,
    /// Output gain in decimal dB (-128 to +127.99609375). Rounded to 1/256 dB.
    #[arg(long,allow_negative_numbers=true,value_parser=opus::parse_db)]
    db:       i16,
    /// Add the change to the current gain instead of setting a new value
    #[arg(long)]
    relative: bool,
    /// Use the local index for files over 4 MiB (see cat --verify-only
    /// --build-index)
    #[arg(long, conflicts_with = "dry_run")]
    indexed:  bool,
    /// Inspect the first identification page without creating a branch
    #[arg(long)]
    dry_run:  bool,
    #[arg(long)]
    json:     bool,
    #[arg(short, long)]
    message:  Option<String>,
}

pub fn record(args: OpusGainArgs) -> Result<()> {
    let w = Workspace::open_read_only()?;
    let path = w.path(&args.file)?;
    let parent = w.repo.find_revision(&args.from)?;
    let tree = w.repo.load_commit(&parent)?.manifest;
    let source = w
        .repo
        .load_manifest(&tree)?
        .remove(&path)
        .context("missing recorded Opus file")?;
    let mut prefix = Vec::new();
    w.repo
        .open_entry(&source)?
        .take((opus::MAX_HEADER + 4) as u64)
        .read_to_end(&mut prefix)?;
    let gain = opus::gain(&prefix, args.db, args.relative).map_err(anyhow::Error::msg)?;
    ensure!(
        source.size >= gain.page_bytes as u64 + 27
            && prefix[gain.page_bytes..].starts_with(b"OggS"),
        "missing Ogg page after OpusHead"
    );
    let mut edit = Edit::source(tree, path.clone(), source.size);
    edit.patches = gain.patches;
    let mut bytes = Recipe::Edit(edit.clone())
        .encode()
        .map_err(anyhow::Error::msg)?
        .len() as u64;
    let db = |x: i16| f64::from(x) / 256.;
    let mut commit = None;
    let mut id = None;
    let indexed = args.indexed && source.size > WIDTH;
    if let Some(branch) = args.branch {
        let message = args
            .message
            .unwrap_or_else(|| format!("Set {path} Opus output gain to {} dB", db(gain.after)));
        let (rev, entry) = if indexed {
            w.repo
                .commit_indexed_edit(parent, &branch, edit, &message)?
        } else {
            w.repo.commit_edit(parent, &branch, edit, &message)?
        };
        bytes = entry.chunks[0].size;
        commit = Some(rev.hash.to_hex());
        id = Some(entry.content_hash.to_hex());
        if !args.json {
            println!("Created {branch} at {}. Verified BLAKE3 {}", rev.hash, entry.content_hash);
            println!("HEAD, index and working files are unchanged.");
        }
    }
    if args.json {
        println!(
            "{}",
            serde_json::json!({
                "commit":commit, "blake3":id, "file_bytes":source.size, "indexed":indexed,
                "recipe_bytes":bytes, "channels":gain.channels, "changed_positions":gain.changed,
                "serial":gain.serial, "page_bytes":gain.page_bytes,
                "from_q8":gain.before, "to_q8":gain.after, "from_db":db(gain.before), "to_db":db(gain.after)
            })
        );
    } else {
        println!(
            "First Opus stream {} ({} channels). Output gain {} to {} dB.",
            gain.serial,
            gain.channels,
            db(gain.before),
            db(gain.after)
        );
        println!(
            "{} changed bytes, {bytes} recipe bytes. Audio packets are unchanged.",
            gain.changed
        );
        println!("Check playback for clipping and player-specific loudness adjustments.");
    }
    Ok(())
}
