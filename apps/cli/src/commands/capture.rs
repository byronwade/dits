//! Import piped bytes without creating a duplicate working file.
use std::io;

use anyhow::Result;
use clap::Args;

use crate::{commands::workspace::Workspace, core::Hash, store::Capture};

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
    /// Exact number of bytes required on stdin, followed by end of stream
    #[arg(long)]
    bytes:       u64,
    /// Fixed block size. Maximum 16 MiB, at most 1,048,576 blocks
    #[arg(long,default_value_t=4<<20)]
    block_bytes: usize,
    /// Optional expected standard BLAKE3 file digest, in hexadecimal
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
    let (commit, entry, stats) = w.repo.capture(spec, io::stdin().lock())?;
    println!("Created {} at {}", args.branch, commit.hash);
    println!(
        "{} input bytes, {} new payload bytes, {} block map bytes, verified BLAKE3 {}",
        entry.size, stats.new_bytes, stats.recipe_bytes, entry.content_hash
    );
    println!("HEAD, index and working files are unchanged.");
    Ok(())
}
