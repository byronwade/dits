//! Bounded container reads for explicit authoring and indexing. Ordinary
//! byte reconstruction and object exchange do not parse video.

use std::io::{Read, Seek, SeekFrom};

use anyhow::{bail, ensure, Context, Result};
use dits_core::{
    field_index::Plan,
    quantize::{atom, VideoTrack, MAX_MOOV},
};

use super::Repository;
use crate::core::ManifestEntry;

pub struct Track {
    pub metadata:  VideoTrack,
    pub movie:     u64,
    pub wide_moov: bool,
    pub at:        u64,
    pub length:    u64,
    pub wide:      bool,
    pub table:     u64,
}

pub fn video_track(reader: &mut (impl Read + Seek), size: u64, hevc: bool) -> Result<Track> {
    let mut at = 0;
    let mut mdat = None;
    let mut moov = None;
    let mut ftyp = false;
    let mut buf = [0; 156];
    for _ in 0..4096 {
        if at == size {
            break;
        }
        reader.seek(SeekFrom::Start(at))?;
        let left = size - at;
        let n = left.min(16) as usize;
        reader.read_exact(&mut buf[..n])?;
        let item = atom(&buf[..n], left).map_err(anyhow::Error::msg)?;
        let start = at + item.header as u64;
        let length = item.length - item.header as u64;
        match &item.kind {
            b"moov" if moov.is_none() && length <= MAX_MOOV as u64 => {
                let mut data = vec![0; length as usize];
                reader.seek(SeekFrom::Start(start))?;
                reader.read_exact(&mut data)?;
                moov = Some((start, data, item.header == 16));
            },
            b"ftyp" if !ftyp && length >= 8 => ftyp = true,
            b"mdat" if mdat.is_none() && length != 0 => {
                mdat = Some((start, length, item.header == 16))
            },
            b"free" | b"wide" | b"skip" => {},
            _ => bail!("unsupported or repeated MOV atom"),
        }
        at += item.length;
    }
    ensure!(at == size && ftyp, "expected a complete QuickTime container");
    let (at, length, wide) = mdat.context("missing mdat")?;
    let (begin, bytes, wide_moov) = moov.context("missing moov")?;
    let metadata = if hevc {
        VideoTrack::prepared_hevc(&bytes, at, length)
    } else {
        VideoTrack::parse(&bytes, at, length)
    }
    .map_err(anyhow::Error::msg)?;
    let table = metadata.size_table.map_or(0, |pos| begin + pos as u64);
    Ok(Track { metadata, at, length, wide, table, movie: begin, wide_moov })
}

// Retain exactly the portions of the file that the authoring parser
// inspects. BLAKE3 rounds each window out to whole input chunks. Group
// each display picture with the first bytes of the next source picture.
fn coverage(track: Track, size: u64) -> Result<Plan> {
    let samples = &track.metadata.sizes;
    ensure!(
        samples.len().is_multiple_of(2) && track.table > 0,
        "expected paired samples and an stsz table"
    );
    let mut spans = Plan::new(size).map_err(anyhow::Error::msg)?;
    spans.include(0, track.at).map_err(anyhow::Error::msg)?;
    let mut pos = track.at;
    for &[hidden, display] in samples.as_chunks::<2>().0 {
        ensure!(hidden >= 14 && (15..=65536).contains(&display), "invalid picture sizes");
        spans.include(pos, 14).map_err(anyhow::Error::msg)?;
        pos += u64::from(hidden);
        spans
            .include(pos, u64::from(display))
            .map_err(anyhow::Error::msg)?;
        pos += u64::from(display);
    }
    ensure!(pos == track.at + track.length, "inconsistent picture positions");
    if pos < size {
        spans.include(pos, size - pos).map_err(anyhow::Error::msg)?;
    }
    Ok(spans)
}

impl Repository {
    /// Build a disposable local proof for the original, immutable track.
    pub fn build_hevc_index(&self, entry: &ManifestEntry) -> Result<u64> {
        let track = video_track(&mut self.open_entry(entry)?, entry.size, true)?;
        if track.metadata.shared.is_some() {
            if entry.size <= dits_core::range_index::WIDTH {
                self.materialize(entry, &mut super::VerifyOnly)?;
                return Ok(0);
            }
            return Ok(self.build_verification_index(entry)?);
        }
        let spans = coverage(track, entry.size)?;
        Ok(self.build_field_index(entry, spans)?)
    }
}
