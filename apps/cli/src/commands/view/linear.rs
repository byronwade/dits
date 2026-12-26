//! Prepare a derived, seekable MP4 layout. Copy small headers once.
//! Requests only access original immutable packets, never a working file.

use std::io::{Read, Seek, SeekFrom};

use anyhow::{ensure, Context, Result};
use dits_core::quantize::{atom, playback::Playback, MAX_MOOV};

use crate::{
    core::ManifestEntry,
    store::{movie::video_track, Repository},
};

pub(super) struct Linear {
    pub layout:   Playback,
    // Full responses hash the original input, including the old mdat
    // header, bank, padding and original moov in the original order.
    pub leading:  Vec<u8>,
    pub trailing: Vec<u8>,
}

impl Linear {
    pub fn new(repo: &Repository, entry: &ManifestEntry) -> Result<Self> {
        let mut reader = repo.open_entry(entry)?;
        let track = video_track(&mut reader, entry.size, true)?;
        let bank = track
            .metadata
            .shared
            .context("--linear-hevc requires a shared HEVC MP4")?;
        let tail = entry
            .size
            .checked_sub(bank.at)
            .context("invalid display position")?;
        ensure!(track.at + tail <= MAX_MOOV as u64, "shared MP4 non-picture data exceeds 64 MiB");
        let mut leading = vec![0; track.at as usize];
        let mut trailing = vec![0; tail as usize];
        reader.seek(SeekFrom::Start(0))?;
        reader.read_exact(&mut leading)?;
        reader.seek(SeekFrom::Start(bank.at))?;
        reader.read_exact(&mut trailing)?;
        let start = track
            .movie
            .checked_sub(if track.wide_moov { 16 } else { 8 })
            .context("invalid moov header")?;
        let region = if start < track.at {
            leading.get(start as usize..)
        } else {
            let off = start.checked_sub(bank.at).context("moov inside media")?;
            trailing.get(usize::try_from(off)?..)
        }
        .context("missing moov")?;
        let item = atom(region, region.len() as u64).map_err(anyhow::Error::msg)?;
        ensure!(&item.kind == b"moov", "inconsistent movie header");
        let moov = &region[item.header..item.length as usize];
        let layout = Playback::new(moov, track.at, track.length, &trailing[..bank.size() as usize])
            .map_err(anyhow::Error::msg)?;
        Ok(Self { layout, leading, trailing })
    }
}
