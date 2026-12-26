//! A versioned look changes only an ordinary sidecar, even if the master is
//! inter-frame compressed. Applying it to decoded pixels is always explicit.
//! No renderer is run by sync, checkout, merge, archive or verification.

use std::{
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
};

use anyhow::{bail, ensure, Context, Result};
use clap::{Args, ValueEnum};
use dits_core::look::Look;

use super::{
    media_edit::{bounded, output},
    view,
    workspace::Workspace,
};
use crate::{
    core::{Hasher, ManifestEntry},
    store::{Capture, Repository},
};

#[derive(Debug, Args)]
pub struct LookArgs {
    /// Recorded master. A sibling FILE.dits.cube holds the grade
    file:       String,
    /// Base revision containing the master
    #[arg(long, default_value = "HEAD")]
    from:       String,
    /// A new branch. No working files will be changed
    #[arg(short, long)]
    branch:     String,
    /// Offset in 8-bit RGB code values, applied after contrast
    #[arg(long, allow_negative_numbers = true, conflicts_with = "curves")]
    brightness: Option<i16>,
    /// Contrast in thousandths around 127.5. 1000 is neutral
    #[arg(long, conflicts_with = "curves")]
    contrast:   Option<u16>,
    /// One shared 256-byte table or three tables in RGB order
    #[arg(long)]
    curves:     Option<PathBuf>,
    /// Apply these changes after the previous grade instead of replacing it
    #[arg(long)]
    compose:    bool,
    #[arg(short, long)]
    message:    Option<String>,
}

fn read_look(repo: &Repository, source: &ManifestEntry, table: &ManifestEntry) -> Result<Look> {
    ensure!(table.size <= Look::MAX_SIZE as u64, "oversized look sidecar");
    let data = repo.reconstruct_entry_bytes(table)?;
    Look::parse(&data, source.content_hash, source.size).map_err(anyhow::Error::msg)
}

pub fn record(args: LookArgs) -> Result<()> {
    let w = Workspace::open_read_only()?;
    let path = w.path(&args.file)?;
    let parent = w.repo.find_revision(&args.from)?;
    let tree = w.repo.manifest_of(&parent)?;
    let source = tree
        .get(&path)
        .context("master is absent from source revision")?;
    ensure!(source.size > 0, "empty master");
    let sidecar = format!("{path}.dits.cube");
    let mut look = if let Some(p) = args.curves {
        Look::curves(&bounded(&p, 768)?)
    } else {
        ensure!(
            args.brightness.is_some() || args.contrast.is_some(),
            "specify --brightness, --contrast or --curves"
        );
        Look::adjust(args.brightness.unwrap_or(0), args.contrast.unwrap_or(1000))
    }
    .map_err(anyhow::Error::msg)?;
    if let Some(existing) = tree.get(&sidecar) {
        let previous = read_look(&w.repo, source, existing)
            .context("refusing to replace an unrelated or stale sidecar")?;
        if args.compose {
            look = previous.then(&look);
        }
    } else {
        ensure!(!args.compose, "--compose needs a previous Dits look");
    }
    let cube = look.cube(source.content_hash, source.size);
    let message = args.message.unwrap_or_else(|| format!("Grade {path}"));
    let (commit, entry, stats) = w.repo.capture(
        Capture {
            path:        &sidecar,
            branch:      &args.branch,
            parent:      Some(parent),
            message:     &message,
            size:        cube.len() as u64,
            block_bytes: cube.len(),
            expected:    Some(Hasher::hash(&cube)),
        },
        cube.as_slice(),
    )?;
    println!("Created {} at {}", args.branch, commit.hash);
    println!("Unchanged master {} bytes, BLAKE3 {}", source.size, source.content_hash);
    println!("{} bytes in {sidecar}, verified BLAKE3 {}", entry.size, entry.content_hash);
    println!("{} new payload bytes. HEAD, index and working files are unchanged.", stats.new_bytes);
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Input {
    /// Packed 8-bit RGB, no header. Output is RGB
    Rgb24,
    /// Packed 8-bit RGBA, no header. Output keeps the original alpha
    Rgba,
    /// 8-bit gray, no header. Requires matching curves, output is gray
    Gray8,
    /// Decode this trusted file with local FFmpeg. Output is RGB24
    Decode,
    /// Use FFmpeg on raw 8-bit YUV 4:2:0 frames. Output is RGB24
    Yuv420p,
    /// Use FFmpeg on raw 8-bit YUV 4:2:2 frames. Output is RGB24
    Yuv422p,
    /// Use FFmpeg on raw 8-bit YUV 4:4:4 frames. Output is RGB24
    Yuv444p,
}

#[derive(Debug, Args)]
pub struct RenderArgs {
    /// Recorded master with its matching FILE.dits.cube
    file:     String,
    /// Branch or revision containing both files
    #[arg(short, long, default_value = "HEAD")]
    source:   String,
    /// Raw packed pixels or explicit FFmpeg decoding of trusted local footage
    #[arg(long, value_enum)]
    input:    Input,
    /// Output raw samples to a new file. Defaults to stdout
    #[arg(short, long)]
    output:   Option<PathBuf>,
    /// Source byte offset for raw layouts only
    #[arg(long, default_value_t = 0)]
    offset:   u64,
    /// Number of source bytes for raw layouts, aligned to pixels or YUV frames
    #[arg(long)]
    length:   Option<u64>,
    /// Frame width for planar YUV
    #[arg(long, requires = "height")]
    width:    Option<u32>,
    /// Frame height for planar YUV
    #[arg(long, requires = "width")]
    height:   Option<u32>,
    /// Seek by milliseconds with --input decode
    #[arg(long)]
    start_ms: Option<u64>,
    /// Limit the number of decoded frames with --input decode
    #[arg(long)]
    frames:   Option<u32>,
}

impl RenderArgs {
    fn range(&self, size: u64, unit: u64) -> Result<u64> {
        let remaining = size.checked_sub(self.offset).context("offset past EOF")?;
        let length = self.length.unwrap_or(remaining);
        ensure!(
            unit > 0
                && size.is_multiple_of(unit)
                && self.offset.is_multiple_of(unit)
                && length > 0
                && length <= remaining
                && length.is_multiple_of(unit),
            "expected complete pixels or frames within the selected file"
        );
        ensure!(
            self.start_ms.is_none() && self.frames.is_none(),
            "use --offset and --length with raw inputs"
        );
        Ok(length)
    }

    fn decoder(&self, source: &ManifestEntry) -> Result<(Command, Option<u64>)> {
        let mut expected = None;
        let mut cmd = Command::new("ffmpeg");
        // The only URL ever opened is our private loopback view. Do not
        // auto-detect playlists, follow external tracks, or send a URL to
        // an HTTP proxy set in the user's environment.
        cmd.env_remove("http_proxy")
            .env_remove("HTTP_PROXY")
            .env("no_proxy", "127.0.0.1")
            .args([
                "-nostdin",
                "-hide_banner",
                "-v",
                "error",
                "-xerror",
                "-threads",
                "1",
                "-filter_threads",
                "1",
                "-protocol_whitelist",
                "http,tcp",
            ]);
        if self.input == Input::Decode {
            ensure!(
                self.width.is_none() && self.offset == 0 && self.length.is_none(),
                "use --start-ms and --frames with decoded files"
            );
            let ext = Path::new(&source.path)
                .extension()
                .and_then(|x| x.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let demuxer = match ext.as_str() {
                "mov" | "mp4" | "m4v" | "avif" => "mov",
                "mkv" | "webm" => "matroska",
                "mpg" | "mpeg" => "mpeg",
                "avi" => "avi",
                "h264" | "264" => "h264",
                "hevc" | "h265" => "hevc",
                "jpg" | "jpeg" => "jpeg_pipe",
                "png" => "png_pipe",
                "bmp" => "bmp_pipe",
                "ppm" => "ppm_pipe",
                "webp" => "webp_pipe",
                "gif" => "gif",
                "tif" | "tiff" => "tiff_pipe",
                "jp2" | "j2k" => "j2k_pipe",
                _ => bail!(
                    "no supported decoder for this extension. Export the .cube sidecar for an \
                     external renderer"
                ),
            };
            cmd.args(["-f", demuxer]);
            if demuxer == "mov" {
                cmd.args(["-enable_drefs", "0", "-use_absolute_path", "0"]);
            }
            if let Some(ms) = self.start_ms {
                ensure!(ms <= u32::MAX as u64, "start time too large");
                cmd.arg("-ss").arg(format!("{ms}ms"));
            }
            ensure!(self.frames != Some(0), "zero frames requested");
        } else {
            let (w, h) = self
                .width
                .zip(self.height)
                .context("planar YUV needs --width and --height")?;
            ensure!(
                (1..=65535).contains(&w) && (1..=65535).contains(&h),
                "invalid frame dimensions"
            );
            let (format, x, y) = match self.input {
                Input::Yuv420p => ("yuv420p", 2, 2),
                Input::Yuv422p => ("yuv422p", 2, 1),
                Input::Yuv444p => ("yuv444p", 1, 1),
                _ => bail!("expected planar YUV"),
            };
            let pixels = u64::from(w) * u64::from(h);
            let frame = pixels + 2 * u64::from(w.div_ceil(x)) * u64::from(h.div_ceil(y));
            let length = self.range(source.size, frame)?;
            cmd.args(["-f", "rawvideo", "-pixel_format", format, "-video_size"])
                .arg(format!("{w}x{h}"));
            expected = Some(
                (length / frame)
                    .checked_mul(pixels * 3)
                    .context("RGB stream too long")?,
            );
        }
        Ok((cmd, expected))
    }
}

fn apply(look: &Look, channels: usize, mut input: impl Read, out: &mut dyn Write) -> Result<u64> {
    let mut count = 0;
    let mut buf = vec![0; 1 << 20];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        look.apply(count, &mut buf[..n], channels)
            .map_err(anyhow::Error::msg)?;
        out.write_all(&buf[..n])?;
        count += n as u64;
    }
    ensure!(count > 0 && count.is_multiple_of(channels as u64), "empty or partial pixel stream");
    out.flush()?;
    Ok(count)
}

pub async fn render(args: RenderArgs) -> Result<()> {
    let w = Workspace::open_read_only()?;
    let path = w.path(&args.file)?;
    let tree = w.repo.manifest_of(&w.repo.find_revision(&args.source)?)?;
    let source = tree.get(&path).context("recorded master not found")?;
    let sidecar = tree
        .get(&format!("{path}.dits.cube"))
        .context("no look for this source")?;
    let look = read_look(&w.repo, source, sidecar)?;
    let channels = match args.input {
        Input::Gray8 => 1,
        Input::Rgb24 => 3,
        Input::Rgba => 4,
        _ => 0,
    };
    if channels > 0 {
        ensure!(args.width.is_none(), "dimensions are only needed for YUV");
        let length = args.range(source.size, channels as u64)?;
        let mut reader = w.repo.open_entry(source)?;
        reader.seek(SeekFrom::Start(args.offset))?;
        return output(&w.repo, &args.output, |out| {
            let count = apply(&look, channels, (&mut reader).take(length), out)?;
            ensure!(count == length, "short input");
            if length == source.size {
                reader.verify_to_end()?;
            }
            Ok(())
        });
    }
    let (mut cmd, expected) = args.decoder(source)?;
    let repo = Arc::new(w.repo);
    let (socket, router, url) =
        view::bind(repo.clone(), source, 0, args.offset, args.length).await?;
    cmd.args(["-i", &url, "-map", "0:v:0", "-an", "-sn", "-dn", "-fps_mode", "passthrough"]);
    if let Some(frames) = args.frames {
        cmd.arg("-frames:v").arg(frames.to_string());
    }
    cmd.args(["-threads", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"]);
    let server = tokio::spawn(async move { axum::serve(socket, router).await });
    let result = tokio::task::spawn_blocking(move || {
        output(&repo, &args.output, |out| {
            let mut child = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .context("start the local FFmpeg decoder")?;
            let stream = child.stdout.take().context("missing decoder stdout")?;
            let rendered = apply(&look, 3, stream, out);
            if rendered.is_err() {
                let _ = child.kill();
            }
            let status = child.wait()?;
            let count = rendered?;
            ensure!(status.success(), "FFmpeg did not complete the render");
            ensure!(
                expected.is_none_or(|n| n == count),
                "decoder did not produce the expected number of pixels"
            );
            Ok(())
        })
    })
    .await;
    server.abort();
    result?
}
