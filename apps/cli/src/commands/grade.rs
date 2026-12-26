//! Exact spatial and temporal code-value adjustments for raw movies.

use anyhow::{bail, Context, Result};
use clap::Args;
use dits_core::{
    lighting::{Frame, Key, Lighting, LAYOUTS},
    recipe::{Edit, Transform},
};

use super::workspace::Workspace;

#[derive(Debug, Args)]
pub struct GradeArgs {
    /// Raw pixels in a recorded revision
    file:    String,
    #[arg(long, default_value = "HEAD")]
    from:    String,
    /// New branch for the result
    #[arg(short, long)]
    branch:  String,
    #[arg(short, long)]
    message: Option<String>,
    /// Tightly packed pixels. YUV changes only luma. RGBA preserves alpha.
    #[arg(long,value_parser=clap::builder::PossibleValuesParser::new(LAYOUTS))]
    layout:  String,
    #[arg(long)]
    width:   u32,
    #[arg(long)]
    height:  u32,
    /// Optional affected area in pixels
    #[arg(long, value_name = "X:Y:WIDTH:HEIGHT")]
    rect:    Option<String>,
    /// Repeat in increasing frame order. Frames are zero-based. Only
    /// the first through the last specified frames (inclusive) change.
    /// Give one signed offset or four in TL,TR,BL,BR order, in sample units.
    #[arg(long, required = true, value_name = "FRAME:DELTA[,TR,BL,BR]")]
    key:     Vec<String>,
    /// Authenticate only affected verification blocks using a prior index
    #[arg(long)]
    indexed: bool,
}

fn parse_key(value: &str) -> Result<Key> {
    let (frame, delta) = value
        .split_once(':')
        .context("expected FRAME:DELTA or FRAME:TL,TR,BL,BR")?;
    let values = delta
        .split(',')
        .take(5)
        .map(str::parse::<i32>)
        .collect::<Result<Vec<_>, _>>()?;
    let corners = match values.as_slice() {
        &[v] => [v; 4],
        &[a, b, c, d] => [a, b, c, d],
        _ => bail!("expected one or four offsets per key"),
    };
    Ok(Key { frame: frame.parse()?, corners })
}

pub fn record(args: GradeArgs) -> Result<()> {
    let w = Workspace::open_read_only()?;
    let path = w.path(&args.file)?;
    let frame = Frame::new(&args.layout, args.width, args.height).map_err(anyhow::Error::msg)?;
    let rect = if let Some(s) = args.rect {
        let coords = s
            .split(':')
            .take(5)
            .map(str::parse::<u32>)
            .collect::<Result<Vec<_>, _>>()?;
        let &[x, y, width, height] = coords.as_slice() else {
            bail!("expected --rect X:Y:WIDTH:HEIGHT")
        };
        [x, y, width, height]
    } else {
        [0, 0, args.width, args.height]
    };
    let keys = args
        .key
        .iter()
        .map(|s| parse_key(s))
        .collect::<Result<Vec<_>>>()?;
    let light = Lighting::new(frame, rect, keys).map_err(anyhow::Error::msg)?;
    let (start, stop) = light.span();
    let repo = &w.repo;
    let parent = repo.find_revision(&args.from)?;
    let manifest = repo.load_commit(&parent)?.manifest;
    let source = repo
        .load_manifest(&manifest)?
        .remove(&path)
        .context("file absent from source revision")?;
    let mut edit = Edit::source(manifest, path.clone(), source.size);
    edit.transform = Transform::Lighting(light);
    edit.output_size().map_err(anyhow::Error::msg)?;
    let message = args
        .message
        .unwrap_or_else(|| format!("Grade {path} with {} lighting keys", args.key.len()));
    let (commit, entry) = if args.indexed {
        repo.commit_indexed_edit(parent, &args.branch, edit, &message)?
    } else {
        repo.commit_edit(parent, &args.branch, edit, &message)?
    };
    println!("Created {} at {}", args.branch, commit.hash);
    println!(
        "{} key(s), frames {} through {}, {} recipe bytes",
        args.key.len(),
        start / frame.bytes(),
        stop / frame.bytes() - 1,
        entry.chunks[0].size
    );
    println!("{} logical bytes, verified BLAKE3 {}", entry.size, entry.content_hash);
    println!("HEAD, index and working files are unchanged.");
    Ok(())
}
