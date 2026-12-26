//! A seek-dependent MP4 profile for constant-size global adjustments.
//!
//! Decoding order alternates a hidden source with a disposable P picture.
//! Store the sources once, in order. Store one identical display sample per
//! phase of the GOP after the last source. Each pair of co64 entries selects
//! its own source and the corresponding shared sample. Many demuxers expect
//! forward-only offsets, so this is a separate opt-in preparation mode.
//! Enumerate the complete permitted mapping, never arbitrary file offsets.

use super::{be32, fixed, single, table, Result, MAX_MOOV};
use crate::{recipe::MAX_BLOCKS, weighted::GOP};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Bank {
    /// First byte of the length-prefixed display samples.
    pub at: u64,
    pub width: u32,
    pub period: u32,
    pub frames: u32,
}

impl Bank {
    pub fn count(self) -> u32 {
        self.period.min(self.frames)
    }

    pub fn size(self) -> u64 {
        u64::from(self.count()) * u64::from(self.width)
    }

    pub fn uses(self, n: u32) -> u32 {
        if n >= self.count() {
            return 0;
        }
        1 + (self.frames - 1 - n) / self.period.max(1)
    }

    fn location(self, n: u32) -> u64 {
        self.at + u64::from(n % self.period) * u64::from(self.width)
    }
}

const SINGLE: [u8; 12] = [0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1];

/// Select only the non-interleaved, one-sample-per-chunk variant. A
/// normal contiguous file continues through the original MOV parser.
pub(super) fn parse(
    stbl: &[u8],
    chunks: &[u8],
    samples: &[u32],
    start: u64,
    len: u64,
) -> Result<Option<Bank>> {
    if samples.len() < 2
        || !samples.len().is_multiple_of(2)
        || chunks.len() != samples.len() * 8
        || (samples.len() > 2
            && u64::from_be_bytes(*fixed(chunks, 8)?) == start + u64::from(samples[0]))
    {
        return Ok(None);
    }
    if table(single(stbl, b"stsc")?, 12)? != SINGLE {
        return Err("unexpected shared-sample chunk mapping");
    }
    let frames = samples.len() as u32 / 2;
    let keys = table(single(stbl, b"stss")?, 4)?.as_chunks::<4>().0;
    let period = if keys.len() == frames as usize {
        1
    } else {
        GOP
    };
    if keys.len() != frames.div_ceil(period) as usize
        || keys
            .iter()
            .enumerate()
            .any(|(i, &k)| u32::from_be_bytes(k) != 1 + 2 * period * i as u32)
    {
        return Err("unexpected sync sample cadence");
    }
    let width = samples[1];
    let at = u64::from_be_bytes(*fixed(chunks, 8)?);
    let bank = Bank {
        at,
        width,
        frames,
        period,
    };
    if !(15..=65536).contains(&width) || at.checked_add(bank.size()) != Some(start + len) {
        return Err("invalid display sample extent");
    }
    let mut pos = start;
    for (i, &[source, display]) in samples.as_chunks::<2>().0.iter().enumerate() {
        let source_at = u64::from_be_bytes(*fixed(chunks, 16 * i)?);
        let display_at = u64::from_be_bytes(*fixed(chunks, 16 * i + 8)?);
        if source < 14
            || source_at != pos
            || display != width
            || display_at != bank.location(i as u32)
        {
            return Err("inconsistent shared source or display reference");
        }
        pos += u64::from(source);
    }
    if pos != at {
        return Err("shared sample tables do not cover the payload");
    }
    Ok(Some(bank))
}

/// Four-byte length, type, payload. All metadata is bounded by MAX_MOOV.
fn boxed(name: &[u8; 4], fields: &[&[u8]]) -> Vec<u8> {
    let n = fields.iter().map(|s| s.len()).sum::<usize>() + 8;
    let mut bytes = Vec::with_capacity(n);
    bytes.extend_from_slice(&(n as u32).to_be_bytes());
    bytes.extend_from_slice(name);
    for item in fields {
        bytes.extend_from_slice(item);
    }
    bytes
}

fn entries(kind: &[u8; 4], count: u32, data: &[u8]) -> Vec<u8> {
    boxed(kind, &[&[0; 4], &count.to_be_bytes(), data])
}

fn timing(tag: &[u8; 4], data: &[u8], pos: usize, tick: u32, frames: u32) -> Result<Vec<u8>> {
    let n = be32(data, pos)?;
    if data[0] != 0 || n != tick * 2 {
        return Err("unexpected single-frame clock");
    }
    let mut value = data.to_vec();
    value[pos..pos + 4].copy_from_slice(&(frames * n).to_be_bytes());
    Ok(boxed(tag, &[&value]))
}

/// Keep the codec configuration produced from a **single** source/display
/// pair. Generate all sample tables from the lengths actually emitted. The
/// movie and track clocks both run at twice the frame rate numerator.
pub fn movie(
    template: &[u8],
    start: u64,
    hidden: &[u32],
    width: u32,
    intra: bool,
    tick: u32,
) -> Result<Vec<u8>> {
    if hidden.is_empty()
        || hidden.len() > MAX_BLOCKS / 2
        || hidden.iter().any(|&v| v < 14)
        || !(15..=65536).contains(&width)
        || !(1..=1001).contains(&tick)
        || template.len() > 1 << 20
    {
        return Err("invalid shared movie dimensions");
    }
    let frames = hidden.len() as u32;
    let period = if intra { 1 } else { GOP };
    let count = frames * 2;
    let at = start
        .checked_add(hidden.iter().map(|&x| u64::from(x)).sum())
        .ok_or("movie overflow")?;
    let bank = Bank {
        at,
        width,
        frames,
        period,
    };
    if at
        .checked_add(bank.size())
        .is_none_or(|n| n > crate::recipe::MAX_LOGICAL)
    {
        return Err("movie too large");
    }
    let trak = single(template, b"trak")?;
    let mdia = single(trak, b"mdia")?;
    let minf = single(mdia, b"minf")?;
    let stbl = single(minf, b"stbl")?;
    let stsd = single(stbl, b"stsd")?;
    let description = match be32(stsd, 4)? {
        1 => &stsd[8..],
        2 => {
            let (a, b) = stsd[8..].split_at((stsd.len() - 8) / 2);
            if a != b {
                return Err("unequal template sample descriptions");
            }
            a
        }
        _ => return Err("unexpected number of sample descriptions"),
    };
    if be32(description, 0)? as usize != description.len() || fixed::<4>(description, 4)? != b"hvc1"
    {
        return Err("expected an HEVC description");
    }
    // Omit optional single-frame bitrate estimates and retain the exact
    // decoder configuration. Encoded dimensions are already in the entry.
    let hvcc = single(description.get(86..).ok_or("short video entry")?, b"hvcC")?;
    let hvc1 = boxed(b"hvc1", &[&description[8..86], &boxed(b"hvcC", &[hvcc])]);
    let mut offsets = Vec::with_capacity(16 * hidden.len());
    let mut sizes = Vec::with_capacity(8 * hidden.len());
    let mut keys = Vec::with_capacity(4 * frames.div_ceil(period) as usize);
    let mut pos = start;
    for (i, &n) in hidden.iter().enumerate() {
        if (i as u32).is_multiple_of(period) {
            keys.extend((1 + i as u32 * 2).to_be_bytes());
        }
        sizes.extend(n.to_be_bytes());
        sizes.extend(width.to_be_bytes());
        offsets.extend(pos.to_be_bytes());
        offsets.extend(bank.location(i as u32).to_be_bytes());
        pos += u64::from(n);
    }
    let table = boxed(
        b"stbl",
        &[
            &entries(b"stsd", 1, &hvc1),
            &entries(
                b"stts",
                1,
                &[count.to_be_bytes(), tick.to_be_bytes()].concat(),
            ),
            &entries(b"stss", frames.div_ceil(period), &keys),
            &entries(b"stsc", 1, &SINGLE),
            &boxed(b"stsz", &[&[0; 8], &count.to_be_bytes(), &sizes]),
            &entries(b"co64", count, &offsets),
        ],
    );
    let minf = boxed(
        b"minf",
        &[
            &boxed(b"vmhd", &[single(minf, b"vmhd")?]),
            &boxed(b"dinf", &[single(minf, b"dinf")?]),
            &table,
        ],
    );
    let movie_clock = single(template, b"mvhd")?;
    let media_clock = single(mdia, b"mdhd")?;
    if be32(movie_clock, 12)? != be32(media_clock, 12)? || be32(movie_clock, 12)? == 0 {
        return Err("inconsistent template time bases");
    }
    let mdia = boxed(
        b"mdia",
        &[
            &timing(b"mdhd", media_clock, 16, tick, frames)?,
            &boxed(b"hdlr", &[single(mdia, b"hdlr")?]),
            &minf,
        ],
    );
    let trak = boxed(
        b"trak",
        &[
            &timing(b"tkhd", single(trak, b"tkhd")?, 20, tick, frames)?,
            &mdia,
        ],
    );
    let moov = boxed(
        b"moov",
        &[&timing(b"mvhd", movie_clock, 16, tick, frames)?, &trak],
    );
    if moov.len() > MAX_MOOV {
        return Err("shared metadata exceeds limit");
    }
    Ok(moov)
}
