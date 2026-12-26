//! Expose a monotonically addressed virtual MP4 from a shared display
//! bank. Emit each display packet after its corresponding source sample.
//! A range of output intersects exactly one contiguous interval of source
//! pictures, even if it contains many insertions. No decoding is involved.

use std::ops::Range;

use super::{single, Result, VideoTrack};

/// An ftyp followed by moov and a wide mdat. All codec configuration,
/// sample sizes, timestamps and edit lists come from the original moov.
/// Only the chunk positions change.
const FTYP: &[u8; 28] = b"\0\0\0\x1cftypisom\0\0\x02\0isomiso2mp41";

pub struct Playback {
    header: Vec<u8>,
    bank: Vec<u8>,
    starts: Vec<u64>,
    source: u64,
    width: usize,
    count: usize,
}

impl Playback {
    pub fn new(moov: &[u8], start: u64, len: u64, display: &[u8]) -> Result<Self> {
        let track = VideoTrack::prepared_hevc(moov, start, len)?;
        let bank = track.shared.ok_or("expected a shared HEVC display bank")?;
        if bank.size() != display.len() as u64 {
            return Err("inconsistent display bank");
        }
        let mut data = moov;
        for tag in [b"trak", b"mdia", b"minf", b"stbl", b"co64"] {
            data = single(data, tag)?;
        }
        let moov_pos = FTYP.len() + 8;
        let first = moov_pos + (data.as_ptr() as usize - moov.as_ptr() as usize) + 8;
        let mut header = Vec::with_capacity(moov_pos + moov.len() + 16);
        header.extend_from_slice(FTYP);
        header.extend(((moov.len() + 8) as u32).to_be_bytes());
        header.extend(b"moov");
        header.extend_from_slice(moov);
        let size = track.sizes.iter().map(|&n| u64::from(n)).sum::<u64>();
        header.extend(b"\0\0\0\x01mdat");
        header.extend((size + 16).to_be_bytes());
        let mut pos = header.len() as u64;
        let mut starts = Vec::with_capacity(bank.frames as usize + 1);
        for (i, &n) in track.sizes.iter().enumerate() {
            if i.is_multiple_of(2) {
                starts.push(pos);
            }
            let offset = first + 8 * i;
            header[offset..offset + 8].copy_from_slice(&pos.to_be_bytes());
            pos += u64::from(n);
        }
        starts.push(pos);
        Ok(Self {
            header,
            bank: display.to_vec(),
            starts,
            source: start,
            width: bank.width as usize,
            count: bank.count() as usize,
        })
    }

    pub fn size(&self) -> u64 {
        self.starts[self.starts.len() - 1]
    }

    fn frame(&self, pos: u64) -> usize {
        self.starts
            .partition_point(|&start| start <= pos)
            .saturating_sub(1)
            .min(self.starts.len() - 2)
    }

    fn cursor(&self, pos: u64) -> u64 {
        if pos <= self.starts[0] {
            return self.source;
        }
        let frame = self.frame(pos);
        let end = self.starts[frame + 1] - self.width as u64;
        self.source + pos.min(end) - self.starts[0] - frame as u64 * self.width as u64
    }

    /// Absolute offsets in the backing movie, excluding all synthesized
    /// bytes. Adjacent output windows have adjacent source windows.
    pub fn input(&self, pos: u64, len: usize) -> Result<Range<u64>> {
        let end = pos
            .checked_add(len as u64)
            .filter(|&e| e <= self.size())
            .ok_or("invalid playback range")?;
        Ok(self.cursor(pos)..self.cursor(end))
    }

    /// Interleave packet bytes from a validated range with the local bank.
    pub fn fill(&self, mut pos: u64, mut raw: &[u8], mut out: &mut [u8]) -> Result<()> {
        let span = self.input(pos, out.len())?;
        if raw.len() as u64 != span.end - span.start {
            return Err("wrong source span");
        }
        if pos < self.starts[0] {
            let start = pos as usize;
            let n = out.len().min(self.header.len() - start);
            out[..n].copy_from_slice(&self.header[start..start + n]);
            out = &mut out[n..];
            pos += n as u64;
        }
        let mut frame = self.frame(pos);
        while !out.is_empty() {
            let end = self.starts[frame + 1];
            let boundary = end - self.width as u64;
            if pos < boundary {
                let n = (boundary - pos).min(out.len() as u64) as usize;
                out[..n].copy_from_slice(&raw[..n]);
                raw = &raw[n..];
                out = &mut out[n..];
                pos += n as u64;
            } else {
                let start = frame % self.count * self.width + (pos - boundary) as usize;
                let n = out.len().min((end - pos) as usize);
                out[..n].copy_from_slice(&self.bank[start..start + n]);
                out = &mut out[n..];
                pos += n as u64;
                frame += 1;
            }
        }
        Ok(())
    }
}
