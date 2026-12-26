//! Import piped bytes without creating a duplicate working file.
use std::{
    io::{self, Read},
    path::PathBuf,
};

use anyhow::{ensure, Result};
use clap::Args;

use crate::{
    commands::workspace::Workspace,
    core::Hash,
    store::{Capture, Sequence},
};

#[derive(Args, Debug)]
pub struct CaptureArgs {
    /// Logical path of the captured content in the new commit
    file:        String,
    /// New branch to publish after checking the stream
    #[arg(short, long)]
    branch:      String,
    /// Parent commit or branch. Defaults to HEAD, or no parent in a fresh
    /// repository
    #[arg(long)]
    from:        Option<String>,
    /// Exact logical length. Without --sequence, this is the stdin byte count
    #[arg(long)]
    bytes:       u64,
    /// Fixed block size. Maximum 16 MiB, at most 1,048,576 blocks
    #[arg(long,default_value_t=4<<20)]
    block_bytes: usize,
    /// Read each block once on stdin. JSON file with lengths and a zero-based
    /// order array. Requires --expect for the entire reconstructed stream.
    #[arg(long, requires = "expect", conflicts_with = "block_bytes")]
    sequence:    Option<PathBuf>,
    /// Build the reusable local range index during verified sequence capture.
    #[arg(long, requires = "sequence")]
    build_index: bool,
    /// Expected standard BLAKE3 file digest, in hexadecimal
    #[arg(long)]
    expect:      Option<String>,
    /// Commit message
    #[arg(short, long)]
    message:     Option<String>,
}

pub fn capture(args: CaptureArgs) -> Result<()> {
    let w = Workspace::open_read_only()?;
    let path = w.path(&args.file)?;
    let parent = match args.from {
        Some(source) => Some(w.repo.find_revision(&source)?),
        None => w.repo.head()?,
    };
    let message = args.message.unwrap_or_else(|| format!("Capture {path}"));
    let spec = Capture {
        path: &path,
        branch: &args.branch,
        parent,
        message: &message,
        size: args.bytes,
        block_bytes: args.block_bytes,
        expected: args.expect.as_deref().map(Hash::from_hex).transpose()?,
    };
    let (commit, entry, stats) = if let Some(list) = args.sequence {
        const LIMIT: usize = 24 << 20;
        ensure!(list.symlink_metadata()?.is_file(), "sequence must be a regular file");
        let mut bytes = Vec::new();
        std::fs::File::open(list)?
            .take((LIMIT + 1) as u64)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= LIMIT, "sequence exceeds 24 MiB");
        let sequence: Sequence = serde_json::from_slice(&bytes)?;
        let length = sequence.validate(args.bytes)?;
        let captured =
            w.repo
                .capture_sequence(spec, io::stdin().lock(), sequence, args.build_index)?;
        println!("{length} input bytes, {} logical bytes", args.bytes);
        captured
    } else {
        w.repo.capture(spec, io::stdin().lock())?
    };
    println!("Created {} at {}", args.branch, commit.hash);
    println!(
        "{} verified bytes, {} new payload bytes, {} block map bytes, verified BLAKE3 {}",
        entry.size, stats.new_bytes, stats.recipe_bytes, entry.content_hash
    );
    println!("HEAD, index and working files are unchanged.");
    Ok(())
}
