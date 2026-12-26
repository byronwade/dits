//! Exact spatial and temporal code-value adjustments for raw frames and
//! uncompressed images or movies.

use std::io::{Read, Seek, SeekFrom};

use anyhow::{bail, ensure, Context, Result};
use clap::{ArgGroup, Args, ValueEnum};
use dits_core::{
    lighting::{Frame, Key, Lighting, LAYOUTS},
    pixels::{Container, LIMIT, MARKER},
    recipe::{Edit, Transform},
    strided::Strided,
};

use super::workspace::Workspace;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Input {
    Y4m,
    Bmp,
    Pgm,
    Ppm,
}

impl From<Input> for Container {
    fn from(input: Input) -> Self {
        match input {
            Input::Y4m => Self::Y4m,
            Input::Bmp => Self::Bmp,
            Input::Pgm => Self::Pgm,
            Input::Ppm => Self::Ppm,
        }
    }
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("input").required(true).args(["layout","format"])))]
#[command(group(ArgGroup::new("effect").required(true).args(["key","brightness"])))]
pub struct GradeArgs {
    /// Pixel data in a recorded revision
    file:       String,
    #[arg(long, default_value = "HEAD")]
    from:       String,
    /// New branch for the result
    #[arg(short, long)]
    branch:     String,
    #[arg(short, long)]
    message:    Option<String>,
    /// Read geometry from the recorded file. Y4M requires fixed FRAME markers.
    #[arg(long, value_enum)]
    format:     Option<Input>,
    /// Raw layout. YUV changes only luma. RGBA preserves alpha.
    #[arg(long,value_parser=clap::builder::PossibleValuesParser::new(LAYOUTS),requires_all=["width","height"])]
    layout:     Option<String>,
    #[arg(long, requires = "layout")]
    width:      Option<u32>,
    #[arg(long, requires = "layout")]
    height:     Option<u32>,
    /// Explicit pixel addressing in bytes, e.g. for frames with row padding.
    #[arg(long,requires_all=["layout","key"],value_name="OFFSET:ROW_STRIDE:FRAME_STRIDE")]
    address:    Option<String>,
    /// One signed code-value offset over all frames.
    #[arg(long, allow_negative_numbers = true)]
    brightness: Option<i32>,
    /// Optional affected area in pixels
    #[arg(long, value_name = "X:Y:WIDTH:HEIGHT")]
    rect:       Option<String>,
    /// Repeat in increasing frame order. Frames are zero-based. Only
    /// the first through the last specified frames (inclusive) change.
    /// Give one signed offset or four in TL,TR,BL,BR order, in sample units.
    #[arg(long, value_name = "FRAME:DELTA[,TR,BL,BR]")]
    key:        Vec<String>,
    /// Authenticate only affected verification blocks using a prior index
    #[arg(long)]
    indexed:    bool,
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
    let corners = match *values.as_slice() {
        [v] => [v; 4],
        [a, b, c, d] => [a, b, c, d],
        _ => bail!("expected one or four offsets per key"),
    };
    Ok(Key { frame: frame.parse()?, corners })
}

pub fn record(args: GradeArgs) -> Result<()> {
    let w = Workspace::open_read_only()?;
    let path = w.path(&args.file)?;
    let repo = &w.repo;
    let parent = repo.find_revision(&args.from)?;
    let manifest = repo.load_commit(&parent)?.manifest;
    let source = repo
        .load_manifest(&manifest)?
        .remove(&path)
        .context("file absent from source revision")?;
    let container = if let Some(fmt) = args.format {
        let mut bytes = vec![0; source.size.min(LIMIT as u64) as usize];
        repo.open_entry(&source)?.read_exact(&mut bytes)?;
        Some(
            Container::from(fmt)
                .parse(&bytes, source.size)
                .map_err(anyhow::Error::msg)?,
        )
    } else {
        None
    };
    let frame = if let Some(info) = container {
        info.frame()
    } else {
        Frame::new(
            args.layout.as_deref().context("specify a pixel layout")?,
            args.width.context("specify width")?,
            args.height.context("specify height")?,
        )
        .map_err(anyhow::Error::msg)?
    };
    let [width, height] = frame.dimensions();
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
        [0, 0, width, height]
    };
    let keys = if let Some(delta) = args.brightness {
        let n = container.map_or(source.size / frame.bytes(), |v| v.count());
        let mut result = vec![Key { frame: 0, corners: [delta; 4] }];
        if n > 1 {
            result.push(Key { frame: n - 1, corners: [delta; 4] })
        }
        result
    } else {
        args.key
            .iter()
            .map(|s| parse_key(s))
            .collect::<Result<Vec<_>>>()?
    };
    let count = keys.len();
    let first = keys.first().context("missing first key")?.frame;
    let last = keys.last().context("missing last key")?.frame;
    let mut edit = Edit::source(manifest, path.clone(), source.size);
    edit.transform = if let Some(info) = container {
        let transform = info.grade(rect, keys).map_err(anyhow::Error::msg)?;
        if info.marker(first).is_some() {
            let mut reader = repo.open_entry(&source)?;
            for t in first..=last {
                reader.seek(SeekFrom::Start(info.marker(t).context("unknown frame address")?))?;
                let mut bytes = [0; MARKER.len()];
                reader.read_exact(&mut bytes)?;
                ensure!(&bytes == MARKER, "missing or variable Y4M marker at frame {t}");
            }
        }
        transform
    } else {
        let light = Lighting::new(frame, rect, keys).map_err(anyhow::Error::msg)?;
        if let Some(spec) = args.address {
            let mut values = spec.split(':');
            let mut next = || {
                values
                    .next()
                    .context("expected OFFSET:ROW_STRIDE:FRAME_STRIDE")
            };
            let map = Strided::new(light, next()?.parse()?, next()?.parse()?, next()?.parse()?)
                .map_err(anyhow::Error::msg)?;
            ensure!(values.next().is_none(), "expected exactly three addressing parameters");
            Transform::Strided(map)
        } else {
            Transform::Lighting(light)
        }
    };
    edit.output_size().map_err(anyhow::Error::msg)?;
    let message = args
        .message
        .unwrap_or_else(|| format!("Grade {path} with {count} lighting keys"));
    let (commit, entry) = if args.indexed {
        repo.commit_indexed_edit(parent, &args.branch, edit, &message)?
    } else {
        repo.commit_edit(parent, &args.branch, edit, &message)?
    };
    println!("Created {} at {}", args.branch, commit.hash);
    println!(
        "{} key(s), frames {} through {}, {} recipe bytes",
        count, first, last, entry.chunks[0].size
    );
    println!("{} logical bytes, verified BLAKE3 {}", entry.size, entry.content_hash);
    println!("HEAD, index and working files are unchanged.");
    Ok(())
}
