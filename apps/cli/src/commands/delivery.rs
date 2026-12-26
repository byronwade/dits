//! Explicit, local rendition of a pinned master + look. Sync only sees
//! ordinary files. It cannot start FFmpeg. Only publish a newly rendered
//! file after checking both the encoder output and the corrected result.

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
};

use anyhow::{bail, ensure, Context, Result};
use clap::Args;
use dits_core::{
    delivery::{budget, Preset, Receipt, MAX_RECEIPT},
    predict::Corrections,
    recipe::{Patch, MAX_LOGICAL},
};

use super::{look, media_edit::output, view, workspace::Workspace};
use crate::{
    core::{Hash, Hasher, ManifestEntry},
    store::{hash_file, Capture, Repository},
};

#[derive(Debug, Args)]
pub struct DeriveArgs {
    /// Trusted master with a matching FILE.dits.cube
    file:      String,
    /// Source branch or revision
    #[arg(long, default_value = "HEAD")]
    from:      String,
    /// Create a new branch containing FILE.dits.export
    #[arg(short, long)]
    branch:    String,
    /// Local FFmpeg export. PNG and JPEG render the first frame only
    #[arg(long, value_parser=["h264-mp4","prores-mov","vp9-webm","ffv1-mkv","png","jpeg"])]
    preset:    String,
    /// Require the exact bytes of an existing same-length export, with only
    /// small corrections
    #[arg(long = "match")]
    reference: Option<PathBuf>,
    #[arg(short, long)]
    message:   Option<String>,
}

#[derive(Debug, Args)]
pub struct ReproduceArgs {
    /// Trusted recorded master with matching .dits.cube and .dits.export
    file:   String,
    /// Source branch or revision
    #[arg(short, long, default_value = "HEAD")]
    source: String,
    /// New local export file. Never overwrite an existing path
    #[arg(short, long)]
    output: PathBuf,
}

struct Materials {
    repo:   Arc<Repository>,
    parent: Hash,
    entry:  ManifestEntry,
    table:  Vec<u8>,
    name:   String,
    prior:  Option<Receipt>,
}

impl Materials {
    fn open(file: &str, revision: &str) -> Result<Self> {
        let w = Workspace::open_read_only()?;
        let path = w.path(file)?;
        let parent = w.repo.find_revision(revision)?;
        let mut tree = w.repo.manifest_of(&parent)?;
        let entry = tree.remove(&path).context("master missing")?;
        let table_entry = tree
            .get(&format!("{path}.dits.cube"))
            .context("a source-bound Dits look is required")?;
        let look = look::read_look(&w.repo, &entry, table_entry)?;
        // Write only a canonical table to the renderer, never an untrusted
        // filter script.
        let table = look.cube(entry.content_hash, entry.size);
        let name = format!("{path}.dits.export");
        let prior = if let Some(e) = tree.get(&name) {
            ensure!(e.size <= MAX_RECEIPT as u64, "oversized export receipt");
            let previous =
                Receipt::decode(&w.repo.reconstruct_entry_bytes(e)?).map_err(anyhow::Error::msg)?;
            ensure!(
                (previous.source, previous.source_size) == (entry.content_hash, entry.size),
                "export receipt is for a different source"
            );
            Some(previous)
        } else {
            None
        };
        Ok(Self { repo: Arc::new(w.repo), parent, entry, table, name, prior })
    }

    /// Keep a random loopback resource alive only during this explicit
    /// operation.
    async fn render<T: Send + 'static>(
        self,
        preset: Preset,
        work: impl FnOnce(Self, &mut Command) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let mut cmd = look::decoder_base();
        cmd.args(["-cpuflags", "0"]);
        look::trusted_demuxer(&mut cmd, &self.entry)?;
        let (socket, router, url) = view::bind(self.repo.clone(), &self.entry, 0, 0, None).await?;
        let server = tokio::spawn(async move { axum::serve(socket, router).await });
        let result = tokio::task::spawn_blocking(move || {
            let scratch = tempfile::tempdir()?;
            fs::write(scratch.path().join("grade.cube"), &self.table)?;
            cmd.current_dir(scratch.path()).args([
                "-i",
                &url,
                "-map",
                "0:v:0",
                "-map_metadata",
                "-1",
                "-map_chapters",
                "-1",
                "-fps_mode",
                "passthrough",
                "-vf",
                "format=rgb24,lut1d=file=grade.cube:interp=nearest",
                "-threads:v",
                "1",
                "-flags:v",
                "+bitexact",
                "-fflags",
                "+bitexact",
            ]);
            configure(&mut cmd, preset);
            cmd.arg("pipe:1")
                .stdin(Stdio::null())
                .stdout(Stdio::piped());
            work(self, &mut cmd)
        })
        .await;
        server.abort();
        result?
    }
}

fn configure(cmd: &mut Command, preset: Preset) {
    if !matches!(preset, Preset::Jpeg | Preset::Png) {
        cmd.args(["-map", "0:a?", "-c:a", "copy"]);
    }
    // Fixed preset IDs, no user-provided encoder options or shell.
    match preset {
        Preset::H264Mp4 => cmd.args([
            "-c:v",
            "libx264",
            "-preset",
            "medium",
            "-crf",
            "18",
            "-x264-params",
            "asm=0:threads=1:lookahead-threads=1",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+frag_keyframe+empty_moov+default_base_moof",
            "-f",
            "mp4",
        ]),
        Preset::ProresMov => cmd.args([
            "-c:v",
            "prores_ks",
            "-profile:v",
            "2",
            "-pix_fmt",
            "yuv422p10le",
            "-movflags",
            "+frag_keyframe+empty_moov+default_base_moof",
            "-f",
            "mov",
        ]),
        Preset::Vp9Webm => cmd.args([
            "-c:v",
            "libvpx-vp9",
            "-crf",
            "24",
            "-b:v",
            "0",
            "-row-mt",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "webm",
        ]),
        Preset::Ffv1Mkv => {
            cmd.args(["-c:v", "ffv1", "-level", "3", "-pix_fmt", "bgr0", "-f", "matroska"])
        },
        Preset::Png => {
            cmd.args(["-frames:v", "1", "-c:v", "png", "-pix_fmt", "rgb24", "-f", "image2pipe"])
        },
        Preset::Jpeg => cmd.args([
            "-frames:v",
            "1",
            "-c:v",
            "mjpeg",
            "-q:v",
            "2",
            "-pix_fmt",
            "yuvj444p",
            "-f",
            "image2pipe",
        ]),
    };
}

struct Identity {
    size:      u64,
    predicted: Hash,
    target:    Hash,
    patches:   Vec<Patch>,
}

enum Action<'a> {
    Predict(Option<&'a Path>),
    Check(&'a Receipt),
}

fn process(cmd: &mut Command, action: Action<'_>, sink: &mut dyn Write) -> Result<Identity> {
    let mut child = cmd.spawn().context("start local FFmpeg encoder")?;
    let result = (|| {
        let output = child.stdout.take().context("missing encoder stdout")?;
        compare(output, action, sink)
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let info = result?;
    ensure!(status.success(), "encoder failed to complete the export");
    Ok(info)
}

fn compare(mut output: impl Read, action: Action<'_>, sink: &mut dyn Write) -> Result<Identity> {
    let mut reference = None;
    if let Action::Predict(Some(path)) = action {
        ensure!(path.symlink_metadata()?.is_file(), "expected an ordinary comparison file");
        let f = File::open(path)?;
        let size = f.metadata()?.len();
        ensure!((1..=MAX_LOGICAL).contains(&size), "unsupported export size");
        reference = Some((f, size, Corrections::default()));
    }
    let mut size = 0u64;
    let (mut encoded, mut target) = (Hasher::new(), Hasher::new());
    let mut buf = vec![0; 256 << 10];
    let mut wanted = vec![0; buf.len()];
    loop {
        // Use deterministic comparison windows, independent of pipe read sizes.
        let mut n = 0;
        while n < buf.len() {
            let read = output.read(&mut buf[n..])?;
            if read == 0 {
                break;
            }
            n += read;
        }
        if n == 0 {
            break;
        }
        ensure!(size + n as u64 <= MAX_LOGICAL, "export too large");
        let bytes = &mut buf[..n];
        encoded.update(bytes);
        if let Some((file, total, exceptions)) = &mut reference {
            let observed = &mut wanted[..n];
            file.read_exact(observed)
                .context("comparison export shorter than generated output")?;
            ensure!(
                exceptions.extend(bytes, observed, budget(*total)),
                "export differs beyond the correction budget. Keep the original and use dits add"
            );
            target.update(observed);
        } else {
            if let Action::Check(receipt) = action {
                receipt.apply(size, bytes).map_err(anyhow::Error::msg)?;
            }
            target.update(bytes);
            sink.write_all(bytes)?;
        }
        size += n as u64;
    }
    ensure!(size > 0, "empty encoder result");
    let patches = if let Some((mut file, total, exceptions)) = reference {
        ensure!(
            size == total && file.read(&mut [0u8; 1])? == 0,
            "comparison export has a different length"
        );
        exceptions.finish()
    } else {
        vec![]
    };
    let predicted = encoded.finalize();
    let target = target.finalize();
    if let Action::Check(receipt) = action {
        ensure!(
            size == receipt.size && predicted == receipt.predicted,
            "encoder output differs. A compatible FFmpeg build is required"
        );
        ensure!(target == receipt.target, "corrected export failed its final byte identity check");
    }
    Ok(Identity { size, predicted, target, patches })
}

pub async fn derive(args: DeriveArgs) -> Result<()> {
    let preset = match args.preset.as_str() {
        "h264-mp4" => Preset::H264Mp4,
        "prores-mov" => Preset::ProresMov,
        "vp9-webm" => Preset::Vp9Webm,
        "ffv1-mkv" => Preset::Ffv1Mkv,
        "png" => Preset::Png,
        "jpeg" => Preset::Jpeg,
        _ => bail!("unknown preset"),
    };
    let m = Materials::open(&args.file, &args.from)?;
    ensure!(!m.repo.branch_exists(&args.branch)?, "branch already exists");
    m.render(preset, move |m, cmd| {
        let export = process(cmd, Action::Predict(args.reference.as_deref()), &mut io::sink())?;
        let plan = Receipt::new(
            preset,
            (m.entry.content_hash, m.entry.size),
            Hasher::hash(&m.table),
            export.size,
            export.predicted,
            export.target,
            export.patches,
        )
        .map_err(anyhow::Error::msg)?;
        let bytes = plan.encode().map_err(anyhow::Error::msg)?;
        let replay = Receipt::decode(&bytes).map_err(anyhow::Error::msg)?;
        // The exact encoded *bytes* must repeat before this branch can exist.
        process(cmd, Action::Check(&replay), &mut io::sink())?;
        if let Some(path) = args.reference {
            ensure!(
                hash_file(&path)? == (plan.target, plan.size),
                "comparison export changed during recording"
            );
        }
        let message = args
            .message
            .unwrap_or_else(|| format!("Verify {} export of {}", preset.name(), m.entry.path));
        let (commit, _, _) = m.repo.capture(
            Capture {
                path:        &m.name,
                branch:      &args.branch,
                parent:      Some(m.parent),
                message:     &message,
                size:        bytes.len() as u64,
                block_bytes: bytes.len(),
                expected:    Some(Hasher::hash(&bytes)),
            },
            bytes.as_slice(),
        )?;
        println!("Created {} at {}", args.branch, commit.hash);
        println!(
            "{} receipt bytes, {} correction(s), {} export bytes, verified BLAKE3 {}",
            bytes.len(),
            plan.corrections(),
            plan.size,
            plan.target
        );
        println!(
            "Only the receipt was recorded. Reproduction needs a compatible FFmpeg build. Keep \
             original exports."
        );
        Ok(())
    })
    .await
}

pub async fn reproduce(args: ReproduceArgs) -> Result<()> {
    let m = Materials::open(&args.file, &args.source)?;
    let receipt = m
        .prior
        .as_ref()
        .context("no export receipt for this master")?;
    ensure!(receipt.look == Hasher::hash(&m.table), "export receipt belongs to a different grade");
    let preset = receipt.preset;
    m.render(preset, move |m, cmd| {
        let receipt = m.prior.context("missing receipt")?;
        output(&m.repo, &Some(args.output), |sink| {
            process(cmd, Action::Check(&receipt), sink)?;
            Ok(())
        })?;
        println!(
            "Verified {} export, {} bytes, BLAKE3 {}",
            receipt.preset.name(),
            receipt.size,
            receipt.target
        );
        Ok(())
    })
    .await
}
