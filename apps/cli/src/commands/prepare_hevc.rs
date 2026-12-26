//! Optional, explicit HEVC preparation. Only an author invokes FFmpeg.
//! The original stays in place. The candidate must pass two decoded
//! stream checks and the same structural checks as relight before it
//! can be published at a fresh path.

mod shared;

use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use clap::Args;
use dits_core::{
    recipe::{MAX_BLOCKS, MAX_BLOCK_SIZE},
    weighted::{self, author, color::Channels, GOP},
};
use serde::Serialize;

use crate::util::metadata_component;

const START: [u8; 4] = [0, 0, 0, 1];
const PROFILE: &str = concat!(
    "pools=none:frame-threads=1:wpp=0:repeat-headers=1:annexb=1:info=0:aud=0:",
    "keyint=12:min-keyint=12:bframes=0:scenecut=0:open-gop=0:ref=1:weightp=1:",
    "weightb=0:sao=0:deblock=0:cutree=0:aq-mode=0:rc-lookahead=0:lossless=1:",
    "log-level=error:temporal-mvp=0:strong-intra-smoothing=0:log2-max-poc-lsb=9"
);

#[derive(Debug, Args)]
pub struct PrepareArgs {
    /// Trusted local input. Prepare only the first video stream.
    input:  PathBuf,
    /// A fresh MP4 path. The original must be retained separately.
    #[arg(short, long)]
    output: PathBuf,
    /// Explicitly normalize other pixel formats to 8- or 10-bit 4:2:0.
    #[arg(long)]
    depth:  Option<u8>,
    /// Enable independent Y, Cb and Cr gain and offset controls (13 extra bytes
    /// per frame).
    #[arg(long)]
    color:  bool,
    /// Reuse one display packet per GOP position. Global controls only.
    /// Requires a seekable player supporting non-monotonic MP4 offsets.
    #[arg(long)]
    shared: bool,
    /// Use only independent source pictures, with one shared control.
    /// May substantially increase the size of the prepared copy.
    #[arg(long, requires = "shared")]
    intra:  bool,
    /// Assign a constant display rate, e.g. 24 or 30000/1001.
    #[arg(long)]
    fps:    Option<String>,
    #[arg(long)]
    json:   bool,
}

#[derive(Debug, Serialize)]
struct Plan {
    color:               bool,
    shared:              bool,
    intra:               bool,
    width:               u32,
    height:              u32,
    source_pixel_format: String,
    format:              &'static str,
    depth:               u8,
    fps_num:             u32,
    fps_den:             u32,
    rate_override:       bool,
    omitted_streams:     usize,
}

impl Plan {
    fn read(input: &Path, args: &PrepareArgs) -> Result<Self> {
        let check = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "file",
                "-show_entries",
                "stream=codec_type,width,height,pix_fmt,field_order,r_frame_rate,avg_frame_rate",
                "-of",
                "json",
            ])
            .arg(input)
            .stdin(Stdio::null())
            .output()
            .context("ffprobe is required to prepare HEVC")?;
        ensure!(check.status.success(), "ffprobe could not read the input");
        let probed: serde_json::Value = serde_json::from_slice(&check.stdout)?;
        let streams = probed["streams"]
            .as_array()
            .context("missing stream descriptions")?;
        let v = streams
            .iter()
            .find(|s| s["codec_type"] == "video")
            .context("no video stream")?;
        let width = u32::try_from(v["width"].as_u64().context("missing width")?)?;
        let height = u32::try_from(v["height"].as_u64().context("missing height")?)?;
        ensure!(
            (64..=4096).contains(&width)
                && (64..=4096).contains(&height)
                && width * height <= 4096 * 2160
                && width % 2 == 0
                && height % 2 == 0,
            "expected even dimensions from 64 to 4096, at most 4096 × 2160 pixels"
        );
        ensure!(
            matches!(v["field_order"].as_str(), Some("progressive" | "unknown") | None),
            "interlaced input is unsupported"
        );
        let pix = v["pix_fmt"].as_str().context("unknown pixel format")?;
        let depth = match (args.depth, pix) {
            (Some(d @ (8 | 10)), _) => d,
            (None, "yuv420p") => 8,
            (None, "yuv420p10le") => 10,
            _ => bail!("use --depth 8 or --depth 10 to convert {pix} to planar 4:2:0"),
        };
        let rate = if let Some(text) = args.fps.as_deref() {
            text
        } else {
            let avg = v["avg_frame_rate"].as_str().unwrap_or("0/0");
            let nominal = v["r_frame_rate"]
                .as_str()
                .context("specify --fps for this input")?;
            ensure!(
                avg == "0/0" || avg == nominal,
                "non-uniform or uncertain frame rate, specify --fps to retime"
            );
            nominal
        };
        let (a, b) = rate.split_once('/').unwrap_or((rate, "1"));
        let (num, den) = (a.parse::<u32>()?, b.parse::<u32>()?);
        ensure!(
            (1..=1001).contains(&den)
                && (den..=120 * den).contains(&num)
                && (1_200_000 * den) % (2 * num) == 0,
            "unsupported rate, use e.g. --fps 24 or 30000/1001"
        );
        Ok(Self {
            color: args.color,
            shared: args.shared,
            intra: args.intra,
            width,
            height,
            source_pixel_format: pix.to_owned(),
            format: if depth == 8 { "yuv420p" } else { "yuv420p10le" },
            depth,
            fps_num: num,
            fps_den: den,
            rate_override: args.fps.is_some(),
            omitted_streams: streams.len() - 1,
        })
    }

    fn encoder(&self, cmd: &mut Command) {
        cmd.args([
            "-pix_fmt",
            self.format,
            "-fps_mode",
            "passthrough",
            "-threads:v",
            "1",
            "-c:v",
            "libx265",
            "-preset",
            "veryfast",
            "-x265-params",
            PROFILE,
            "-f",
            "hevc",
            "pipe:1",
        ]);
    }

    fn blank(&self) -> Result<Vec<u8>> {
        let mut cmd = ffmpeg();
        cmd.args([
            "-f",
            "lavfi",
            "-i",
            &format!("color=c=black:size={}x{}:rate=24", self.width, self.height),
            "-frames:v",
            "2",
        ]);
        self.encoder(&mut cmd);
        let output = cmd
            .output()
            .context("FFmpeg with libx265 is required to prepare HEVC")?;
        ensure!(output.status.success(), "failed to generate the skip picture");
        let mut data = output.stdout.as_slice();
        start_stream(&mut data)?;
        let mut buffer = Vec::new();
        for kind in [32, 33, 34, 20, 1] {
            ensure!(
                unit(&mut data, &mut buffer)? && buffer[0] >> 1 == kind,
                "unsupported x265 output"
            );
        }
        ensure!(data.is_empty(), "extra template NAL units");
        Ok(buffer)
    }
}

fn ffmpeg() -> Command {
    let mut cmd = Command::new("ffmpeg");
    cmd.stdin(Stdio::null()).stderr(Stdio::inherit()).args([
        "-nostdin",
        "-v",
        "error",
        "-xerror",
        "-filter_threads",
        "1",
        "-filter_complex_threads",
        "1",
        "-threads",
        "1",
    ]);
    cmd
}

fn hash_output(cmd: &mut Command) {
    cmd.args([
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-fps_mode",
        "passthrough",
        "-f",
        "streamhash",
        "-hash",
        "sha256",
    ]);
}

fn hashes(data: &[u8], count: usize) -> Result<Vec<String>> {
    let mut result = Vec::new();
    for (i, line) in std::str::from_utf8(data)?.lines().enumerate() {
        let word = line
            .strip_prefix(&format!("{i},v,SHA256="))
            .context("unexpected frame hash format")?;
        ensure!(
            word.len() == 64 && word.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid stream hash"
        );
        result.push(word.to_owned());
    }
    ensure!(result.len() == count, "missing decoded hashes");
    Ok(result)
}

/// Child processes exchange data via pipes. Close inputs before waiting.
/// On any earlier error, reap only the processes this command started.
struct Worker(Child);

impl Worker {
    fn spawn(mut cmd: Command) -> Result<Self> {
        Ok(Self(cmd.spawn().context("failed to start FFmpeg")?))
    }
    fn sink(&mut self) -> Result<ChildStdin> {
        self.0.stdin.take().context("missing encoder input")
    }
    fn finish(mut self, stage: &str) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        if let Some(mut f) = self.0.stdout.take() {
            f.read_to_end(&mut out)?;
        }
        ensure!(self.0.wait()?.success(), "FFmpeg failed during {stage}");
        Ok(out)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn start_stream(input: &mut impl Read) -> Result<()> {
    let mut first = [0; 4];
    input
        .read_exact(&mut first)
        .context("incomplete x265 output")?;
    ensure!(first == START, "expected Annex B start code");
    Ok(())
}

/// Read one bounded Annex B unit. Delimiters may straddle any pair of
/// buffers. A malformed or unexpectedly large unit cannot grow the Vec
/// indefinitely. Preserve all escaped entropy bytes.
fn unit(input: &mut impl BufRead, out: &mut Vec<u8>) -> Result<bool> {
    out.clear();
    loop {
        let data = input.fill_buf()?;
        if data.is_empty() {
            if out.is_empty() {
                return Ok(false);
            }
            break;
        }
        let n = data
            .iter()
            .position(|&v| v == 1)
            .map_or(data.len(), |i| i + 1);
        ensure!(out.len() + n <= MAX_BLOCK_SIZE as usize + 4, "HEVC unit exceeds 16 MiB");
        out.extend_from_slice(&data[..n]);
        input.consume(n);
        if out.ends_with(&[0, 0, 1]) {
            let separator = if out.ends_with(&START) { 4 } else { 3 };
            out.truncate(out.len() - separator);
            break;
        }
    }
    ensure!((2..=MAX_BLOCK_SIZE as usize).contains(&out.len()), "malformed HEVC unit");
    Ok(true)
}

fn submit(writer: &mut impl Write, header: &[u8], payload: &[u8]) -> Result<()> {
    writer.write_all(&START)?;
    writer.write_all(header)?;
    writer.write_all(payload)?;
    Ok(())
}

fn convert(
    input: impl Read,
    display: &author::Display<'_>,
    challenge: Option<Channels>,
    mut neutral: impl Write,
    mut shifted: impl Write,
    mut shared: Option<&mut shared::Movie>,
    intra: bool,
) -> Result<u32> {
    let mut input = BufReader::with_capacity(256 << 10, input);
    start_stream(&mut input)?;
    let word = weighted::control(17);
    let mut frames = 0u32;
    let mut data = Vec::new();
    let mut parameter = 0;
    while unit(&mut input, &mut data)? {
        let kind = data[0] >> 1;
        let phase = if intra { 0 } else { frames % GOP };
        if phase == 0 && parameter < 3 {
            ensure!(kind == 32 + parameter, "expected VPS/SPS/PPS before a closed GOP");
            if kind == 34 {
                data = author::output_flags(&data)
                    .map_err(anyhow::Error::msg)?
                    .to_vec()
            }
            if let Some(movie) = shared.as_deref_mut() {
                movie.parameter(parameter, &data)?;
            }
            if shared.is_none() || frames == 0 {
                submit(&mut neutral, &data, &[])?;
            }
            submit(&mut shifted, &data, &[])?;
            parameter += 1;
            continue;
        }
        ensure!(frames < MAX_BLOCKS as u32 / 2, "too many HEVC picture pairs");
        let (header, start) = author::hidden_header(&data, phase)
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("unsupported x265 source at frame {frames}"))?;
        submit(&mut shifted, &header, &data[start..])?;
        let (original, altered) = if let Some(trial) = challenge {
            (display.color_frame(phase, Channels::default()), display.color_frame(phase, trial))
        } else {
            (display.frame(phase, weighted::IDENTITY), display.frame(phase, word))
        };
        let original = original.map_err(anyhow::Error::msg)?;
        if let Some(movie) = shared.as_deref_mut() {
            movie.pair(&header, &data[start..], &original)?;
        }
        if shared.is_none() || frames == 0 {
            submit(&mut neutral, &header, &data[start..])?;
            submit(&mut neutral, &original, &[])?;
        }
        submit(&mut shifted, &altered.map_err(anyhow::Error::msg)?, &[])?;
        frames += 1;
        parameter = 0;
    }
    ensure!(frames > 0 && parameter == 0, "empty or incomplete HEVC output");
    Ok(frames)
}

#[derive(Debug, Serialize)]
struct Report {
    plan:           Plan,
    frames:         u32,
    source_bytes:   u64,
    prepared_bytes: u64,
    decoded_sha256: String,
    check_offset:   u32,
    check_gains:    [u8; 3],
    check_offsets:  [i32; 3],
    shifted_sha256: String,
}

fn prepare(input: &Path, candidate: &Path, reference: &Path, plan: Plan) -> Result<Report> {
    let initial = input.metadata()?;
    let blank = plan.blank()?;
    let display = author::Display::from_blank(&blank).map_err(anyhow::Error::msg)?;
    let control = plan
        .color
        .then_some(Channels { gain: [144, 96, 160], offset: [17, 32, -32] });
    let effect = control.unwrap_or_else(|| Channels::lift(17));
    let check_gains = effect.gain;
    let check_offsets = effect.offset.map(|n| i32::from(n) << (plan.depth - 8));
    let check_offset = check_offsets[0] as u32;
    let mut encode = ffmpeg();
    // Evaluate the requested arithmetic on the planar encoder input.
    // The default lutyuv expressions can clip out-of-range chroma.
    let expressions = ["y", "u", "v"]
        .into_iter()
        .enumerate()
        .map(|(i, channel)| {
            format!(
                "{channel}='clip(floor((val*{}+64)/128){:+},0,{})'",
                check_gains[i],
                check_offsets[i],
                (1u32 << plan.depth) - 1
            )
        })
        .collect::<Vec<_>>()
        .join(":");
    let filters = format!(
        "[0:v:0]format={},split=3[src][test][flat];[test]lutyuv={expressions}[up]",
        plan.format,
    );
    encode
        .args(["-n", "-noautorotate", "-protocol_whitelist", "file", "-i"])
        .arg(input)
        .args(["-filter_complex", &filters, "-map", "[src]"]);
    if plan.intra {
        encode.args(["-force_key_frames", "expr:gte(n,0)", "-forced-idr", "1"]);
    }
    plan.encoder(&mut encode);
    encode.args(["-map", "[flat]", "-map", "[up]"]);
    hash_output(&mut encode);
    encode.arg(reference).stdout(Stdio::piped());

    let mut movie = plan
        .shared
        .then(|| shared::Movie::new(candidate, plan.intra))
        .transpose()?;
    let template = reference.with_file_name("first-pair.mp4");
    let package_path = if plan.shared {
        template.as_path()
    } else {
        candidate
    };
    let mut package = ffmpeg();
    let rate = plan.fps_num * 2;
    let ticks = 1_200_000 * plan.fps_den / rate;
    let filter = format!(
        "hevc_metadata=tick_rate={rate}/{},extract_extradata=remove=1,setts=pts=N*{ticks}:dts=N*\
         {ticks}:duration={ticks}",
        plan.fps_den
    );
    // All outputs are private to this preparation. In shared mode
    // FFmpeg only sees one pair, to obtain the hvc1 configuration.
    package
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .args([
            "-y",
            "-f",
            "hevc",
            "-i",
            "pipe:0",
            "-map",
            "0:v:0",
            "-c:v",
            "copy",
            "-tag:v",
            "hvc1",
            "-bsf:v",
            &filter,
            "-video_track_timescale",
            &rate.to_string(),
            "-movie_timescale",
            &rate.to_string(),
            "-fflags",
            "+bitexact",
            "-f",
            "mp4",
        ])
        .arg(package_path);

    let mut check = ffmpeg();
    check
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .args(["-f", "hevc", "-i", "pipe:0", "-map", "0:v:0"]);
    hash_output(&mut check);
    check.arg("pipe:1");

    let mut muxer = Worker::spawn(package)?;
    let mut challenge = Worker::spawn(check)?;
    let mut encoder = Worker::spawn(encode)?;
    let source = encoder.0.stdout.take().context("missing encoder output")?;
    let frames = convert(
        source,
        &display,
        control,
        muxer.sink()?,
        challenge.sink()?,
        movie.as_mut(),
        plan.intra,
    )?;
    encoder.finish("encoding")?;
    muxer.finish("MP4 muxing")?;
    let altered = challenge.finish("shifted picture validation")?;
    let expected = hashes(&fs::read(reference)?, 2)?;
    ensure!(
        hashes(&altered, 1)?[0] == expected[1],
        "shifted decode differs from the independent sample calculation"
    );

    if let Some(movie) = movie {
        movie.finish(&template, plan.fps_den)?;
    }
    let mut f = File::open(candidate)?;
    super::relight::validate_new(&mut f, frames, plan.depth, plan.color, plan.shared)?;
    let mut decode = ffmpeg();
    decode
        .args(["-noautorotate", "-protocol_whitelist", "file", "-i"])
        .arg(candidate)
        .args(["-map", "0:v:0"]);
    hash_output(&mut decode);
    let neutral = decode.arg("pipe:1").output()?;
    ensure!(
        neutral.status.success() && hashes(&neutral.stdout, 1)?[0] == expected[0],
        "prepared MP4 differs from the decoded encoder input"
    );
    let after = input.metadata()?;
    ensure!(
        initial.len() == after.len() && initial.modified()? == after.modified()?,
        "source changed during preparation"
    );
    let prepared_bytes = f.metadata()?.len();
    f.sync_all()?;
    Ok(Report {
        plan,
        frames,
        source_bytes: initial.len(),
        prepared_bytes,
        decoded_sha256: expected[0].clone(),
        check_offset,
        check_gains,
        check_offsets,
        shifted_sha256: expected[1].clone(),
    })
}

pub fn run(args: PrepareArgs) -> Result<()> {
    let input = args
        .input
        .canonicalize()
        .context("input must be a local file")?;
    ensure!(input.is_file(), "input must be a regular file");
    let parent = args
        .output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let target = parent.join(
        args.output
            .file_name()
            .ok_or_else(|| anyhow!("missing output filename"))?,
    );
    ensure!(
        target
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("mp4")),
        "choose a new .mp4 output path"
    );
    for path in [&input, &target] {
        ensure!(
            metadata_component(&path.to_string_lossy().replace('\\', "/")).is_none(),
            "cannot use repository metadata paths"
        );
    }
    ensure!(
        !target.try_exists()? && target.symlink_metadata().is_err(),
        "refusing to replace {}",
        target.display()
    );
    let plan = Plan::read(&input, &args)?;
    let dir = tempfile::Builder::new()
        .prefix(".dits-hevc-")
        .tempdir_in(parent)?;
    let temp = tempfile::NamedTempFile::new_in(dir.path())?.into_temp_path();
    let report = prepare(&input, &temp, &dir.path().join("reference.txt"), plan)?;
    temp.persist_noclobber(&target).map_err(|e| e.error)?;
    if args.json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        println!(
            "Saved {} video frames to {} ({} bytes).",
            report.frames,
            target.display(),
            report.prepared_bytes
        );
        println!(
            "Verified {} samples at neutral and test gains {:?}/128 with offsets {:?}.",
            report.plan.format, report.check_gains, report.check_offsets
        );
        if report.plan.shared {
            println!(
                "Shared display samples require a seekable, compatible MP4 reader. Global edits \
                 only."
            );
        }
        println!(
            "Keep the original. The copy uses constant-rate 4:2:0 video only, without audio or \
             other streams."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn units_cross_read_boundaries_and_preserve_escaped_payload() {
        let source =
            b"\0\0\0\x01\x40\x01\x11\0\0\x03\x01\0\0\x01\x42\x01\x33\0\0\0\x01\x44\x01\xff";
        for n in 1..=source.len() {
            let mut reader = BufReader::with_capacity(n, source.as_slice());
            start_stream(&mut reader).unwrap();
            let mut buf = Vec::new();
            for expected in
                [b"\x40\x01\x11\0\0\x03\x01".as_slice(), b"\x42\x01\x33", b"\x44\x01\xff"]
            {
                assert!(unit(&mut reader, &mut buf).unwrap());
                assert_eq!(buf, expected);
            }
            assert!(!unit(&mut reader, &mut buf).unwrap());
        }
    }
}
