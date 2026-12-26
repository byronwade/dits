//! Record a typed edit without ever writing the working master.

use std::io::Read;

use anyhow::{bail, ensure, Context, Result};
use clap::{ArgGroup, Args, ValueEnum};
use dits_core::{
    recipe::{Edit, Transform},
    sample_layout::{Container, LIMIT},
    samples::{Field, Format, Samples},
};

use super::workspace::Workspace;

#[derive(Clone, Copy, Debug, ValueEnum)]
#[value(rename_all = "lower")]
enum Input {
    /// Linear RIFF/WAVE PCM or binary32
    Wav,
    /// Uncompressed AIFF PCM
    Aiff,
    /// Vertex positions in binary STL
    Stl,
    /// Binary PLY vertex x,y,z or the red byte
    Ply,
    U8,
    S16Le,
    S16Be,
    S24Le,
    S24Be,
    S32Le,
    S32Be,
    F32Le,
    F32Be,
}

impl Input {
    fn raw(self) -> Option<Format> {
        Some(match self {
            Self::U8 => Format::Byte,
            Self::S16Le => Format::S16Le,
            Self::S16Be => Format::S16Be,
            Self::S24Le => Format::S24Le,
            Self::S24Be => Format::S24Be,
            Self::S32Le => Format::S32Le,
            Self::S32Be => Format::S32Be,
            Self::F32Le => Format::F32Le,
            Self::F32Be => Format::F32Be,
            _ => return None,
        })
    }
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("action").required(true).args(["gain_q16","scale_ppm","shift"])))]
pub struct SampleArgs {
    /// Recorded master
    file:      String,
    #[arg(long, default_value = "HEAD")]
    from:      String,
    /// Fresh destination branch
    #[arg(short, long)]
    branch:    String,
    #[arg(long, value_enum)]
    format:    Input,
    /// Raw formats only. Select a repeated field, in bytes.
    #[arg(long, value_name = "START:COUNT:STRIDE:ACTIVE")]
    field:     Option<String>,
    /// Signed integer PCM gain in units of 1/65536 (maximum magnitude 16x)
    #[arg(long, allow_negative_numbers = true)]
    gain_q16:  Option<i32>,
    /// Binary32 scale in millionths (maximum magnitude 16x)
    #[arg(long, allow_negative_numbers = true)]
    scale_ppm: Option<i32>,
    /// Add to unsigned bytes or the PLY vertex red channel, with saturation
    #[arg(long, allow_negative_numbers = true)]
    shift:     Option<i32>,
    #[arg(short, long)]
    message:   Option<String>,
}

fn raw_field(format: Format, description: Option<&str>, size: u64) -> Result<Field> {
    let Some(description) = description else {
        return Field::packed(format, 0, size).map_err(anyhow::Error::msg);
    };
    let mut values = description.split(':');
    let mut next = || {
        values
            .next()
            .context("expected --field START:COUNT:STRIDE:ACTIVE")
    };
    let field = Field {
        format,
        start: next()?.parse()?,
        count: next()?.parse()?,
        stride: next()?.parse()?,
        active: next()?.parse()?,
    };
    ensure!(values.next().is_none(), "expected exactly four field parameters");
    Ok(field)
}

pub fn record(args: SampleArgs) -> Result<()> {
    let w = Workspace::open_read_only()?;
    let path = w.path(&args.file)?;
    let repo = &w.repo;
    let parent = repo.find_revision(&args.from)?;
    let id = repo.load_commit(&parent)?.manifest;
    let entry = repo
        .load_manifest(&id)?
        .remove(&path)
        .context("master absent from source revision")?;
    let field = if let Some(format) = args.format.raw() {
        raw_field(format, args.field.as_deref(), entry.size)?
    } else {
        ensure!(args.field.is_none(), "--field requires an explicit raw sample type");
        let container = match args.format {
            Input::Wav => Container::Wave,
            Input::Aiff => Container::Aiff,
            Input::Ply => Container::Ply,
            Input::Stl => Container::Stl,
            _ => bail!("unsupported container"),
        };
        let mut bytes = vec![0; entry.size.min(LIMIT as u64) as usize];
        repo.open_entry(&entry)?.read_exact(&mut bytes)?;
        let layout = container
            .layout(&bytes, entry.size)
            .map_err(anyhow::Error::msg)?;
        if args.shift.is_some() {
            layout
                .red
                .context("a shift requires a PLY red byte or raw u8")?
        } else {
            layout.primary
        }
    };
    let amount = match field.format {
        Format::Byte => args.shift.context("this field requires --shift")?,
        f if f.is_float() => args
            .scale_ppm
            .context("binary32 fields require --scale-ppm")?,
        _ => args
            .gain_q16
            .context("signed PCM fields require --gain-q16")?,
    };
    let mut edit = Edit::source(id, path.clone(), entry.size);
    edit.transform = Transform::Samples(Samples { field, amount });
    edit.output_size().map_err(anyhow::Error::msg)?;
    let message = args
        .message
        .unwrap_or_else(|| format!("Transform {:?} samples of {path} by {amount}", field.format));
    let (commit, entry) = repo.commit_edit(parent, &args.branch, edit, &message)?;
    println!("Created {} at {}", args.branch, commit.hash);
    println!(
        "{} records, {} logical bytes, {} recipe bytes, verified BLAKE3 {}",
        field.count, entry.size, entry.chunks[0].size, entry.content_hash
    );
    println!("HEAD, index and working files are unchanged.");
    Ok(())
}
