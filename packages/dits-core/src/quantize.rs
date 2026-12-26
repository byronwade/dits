//! Locate **explicit luma quantization tables** in two conservative subsets.
//! This is not a decoder. The caller supplies already trusted, valid media;
//! parsing here checks table ownership and bounds, not entropy-coded data.
//! The resulting recipe is codec-independent and uses integer arithmetic.

pub mod playback;
mod resize;
pub mod shared;
pub use resize::TableEdit;

use crate::{
    recipe::{Edit, Patch, Transform, MAX_BLOCKS},
    sites::Sites,
};

type Result<T> = std::result::Result<T, &'static str>;
pub const MAX_MOOV: usize = 64 << 20;
pub const MAX_JPEG_HEADER: usize = 1 << 20;

/// Scale dequantization coefficients in thousandths, nearest, halves up.
/// Keep nonzero coefficients. Preserving the entropy data changes contrast
/// about the codec's midpoint, including DC. It is not an RGB linear grade.
pub struct Scale {
    lut: [u8; 256],
    offsets: Vec<u64>,
    common: Option<[u8; 64]>,
    changed: u64,
}

impl Scale {
    pub fn new(factor: u16) -> Result<Self> {
        if !(500..=2000).contains(&factor) || factor == 1000 {
            return Err("use a matrix scaling factor from 500 to 2000 other than 1000");
        }
        let lut = std::array::from_fn(|x| {
            ((x as u32 * u32::from(factor) + 500) / 1000).clamp(1, 255) as u8
        });
        Ok(Self {
            lut,
            offsets: vec![],
            common: None,
            changed: 0,
        })
    }

    pub fn push(&mut self, at: u64, table: &[u8; 64]) -> Result<()> {
        if self.offsets.len() == MAX_BLOCKS
            || table.contains(&0)
            || at > crate::recipe::MAX_LOGICAL - 64
            || self
                .offsets
                .last()
                .is_some_and(|previous| *previous + 64 > at)
        {
            return Err("invalid, overlapping or too many quantization tables");
        }
        let new = table.map(|v| self.lut[v as usize]);
        if self.offsets.is_empty() {
            self.common = Some(new);
        } else if self.common != Some(new) {
            self.common = None;
        }
        self.changed += table.iter().zip(new).filter(|(a, b)| **a != *b).count() as u64;
        self.offsets.push(at);
        Ok(())
    }

    pub fn count(&self) -> usize {
        self.offsets.len()
    }

    /// Fill a fresh whole-file edit. Return the exact count of different bytes.
    pub fn finish(self, edit: &mut Edit) -> Result<u64> {
        if self.changed == 0 {
            return Err("scaling would leave all matrix bytes unchanged");
        }
        if edit.transform != Transform::Identity
            || !edit.patches.is_empty()
            || edit.start != 0
            || edit.repeat != 1
            || self.offsets.last().is_some_and(|v| v + 64 > edit.length)
        {
            return Err("expected fresh whole-file edit");
        }
        match self.common {
            Some(table) if self.offsets.len() == 1 => edit.patches.push(Patch {
                at: self.offsets[0],
                remove: 64,
                data: table.to_vec(),
            }),
            Some(table) => {
                edit.transform = Transform::Sites(Sites::replace(self.offsets, table.to_vec())?)
            }
            None => edit.transform = Transform::Sites(Sites::map(64, self.offsets, self.lut)?),
        }
        edit.output_size()?;
        Ok(self.changed)
    }
}

fn fixed<const N: usize>(bytes: &[u8], at: usize) -> Result<&[u8; N]> {
    bytes
        .get(at..)
        .and_then(|s| s.first_chunk())
        .ok_or("truncated media header")
}

fn be16(bytes: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_be_bytes(*fixed(bytes, at)?))
}

fn be32(bytes: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_be_bytes(*fixed(bytes, at)?))
}

#[derive(Debug)]
pub struct Jpeg {
    pub offset: usize,
    pub data_start: usize,
}

/// Baseline, 8-bit, single interleaved scan, with one distinct table
/// dedicated to Y. Do not guess the meaning of shared or RGB components.
pub fn jpeg(bytes: &[u8]) -> Result<Jpeg> {
    jpeg_header(bytes, true)
}

// A DC edit never changes a quantizer, so a shared luma/chroma
// quantizer is harmless there. Scaling the matrix still requires
// independent ownership of the luma table.
pub(crate) fn jpeg_header(bytes: &[u8], dedicated: bool) -> Result<Jpeg> {
    let bytes = &bytes[..bytes.len().min(MAX_JPEG_HEADER)];
    if !bytes.starts_with(&[0xff, 0xd8]) {
        return Err("expected JPEG SOI");
    }
    let mut tables = [None; 4];
    let mut components = Vec::new();
    let mut at = 2;
    while at < bytes.len() {
        let &[lead, marker] = fixed(bytes, at)?;
        if lead != 0xff || marker == 0 || marker == 0xff {
            return Err("unsupported JPEG marker");
        }
        let len = usize::from(be16(bytes, at + 2)?);
        let end = at + 2 + len;
        let payload = bytes
            .get(at + 4..end)
            .ok_or("truncated JPEG segment or header too large")?;
        match marker {
            0xdb => {
                if payload.is_empty() || !payload.len().is_multiple_of(65) {
                    return Err("expected complete 8-bit JPEG tables");
                }
                for (i, t) in payload.as_chunks::<65>().0.iter().enumerate() {
                    let slot = tables
                        .get_mut(t[0] as usize)
                        .ok_or("unsupported DQT precision or index")?;
                    if slot.is_some() || t[1..].contains(&0) {
                        return Err("invalid or repeated DQT");
                    }
                    *slot = Some(at + 5 + i * 65);
                }
            }
            0xc0 => {
                let header: &[u8; 6] = fixed(payload, 0)?;
                let n = usize::from(header[5]);
                if !components.is_empty()
                    || header[0] != 8
                    || !matches!(n, 1 | 3)
                    || be16(payload, 1)? == 0
                    || be16(payload, 3)? == 0
                    || payload.len() != 6 + n * 3
                {
                    return Err("expected baseline grayscale or YCbCr JPEG");
                }
                for (i, c) in payload[6..].as_chunks::<3>().0.iter().enumerate() {
                    if usize::from(c[0]) != i + 1
                        || c[2] > 3
                        || !(1..=4).contains(&(c[1] >> 4))
                        || !(1..=4).contains(&(c[1] & 15))
                    {
                        return Err("unsupported JPEG component order or sampling");
                    }
                    components.push(usize::from(c[2]));
                }
            }
            0xda => {
                let n = components.len();
                if n == 0
                    || payload.len() != 4 + n * 2
                    || usize::from(payload[0]) != n
                    || payload[1 + n * 2..] != [0, 63, 0]
                    || (0..n).any(|i| payload[1 + 2 * i] as usize != i + 1)
                {
                    return Err("expected a single complete baseline scan");
                }
                let y = components[0];
                if (dedicated && components[1..].contains(&y))
                    || components.iter().any(|&c| tables[c].is_none())
                {
                    return Err("missing or shared luma table");
                }
                return Ok(Jpeg {
                    offset: tables[y].ok_or("missing luma table")?,
                    data_start: end,
                });
            }
            0xee if payload.starts_with(b"Adobe") => {
                if payload.get(11) != Some(&1) {
                    return Err("Adobe JPEG without explicit YCbCr");
                }
            }
            0xc4 | 0xdd | 0xe0..=0xef | 0xfe => {}
            _ => return Err("unsupported JPEG type, expected baseline with one scan"),
        }
        at = end;
    }
    Err("missing JPEG scan")
}

/// Inspect the entropy envelope without decoding. DQT after SOS, extra
/// images, premature EOI and trailing bytes all fall outside this subset.
#[derive(Default)]
pub struct Scan {
    escape: bool,
    ended: bool,
    nonempty: bool,
}

impl Scan {
    pub fn feed(&mut self, bytes: &[u8]) -> Result<()> {
        for &b in bytes {
            if self.ended {
                return Err("trailing data after JPEG EOI");
            }
            if self.escape {
                self.escape = false;
                match b {
                    0 => self.nonempty = true,
                    0xd0..=0xd7 => {}
                    0xd9 => self.ended = true,
                    _ => return Err("unexpected marker in baseline JPEG scan"),
                }
            } else if b == 0xff {
                self.escape = true;
            } else {
                self.nonempty = true;
            }
        }
        Ok(())
    }

    pub fn finish(self) -> Result<()> {
        if self.nonempty && self.ended {
            Ok(())
        } else {
            Err("missing JPEG scan data or EOI")
        }
    }
}

/// Atom size includes the header and is checked against the enclosing size.
pub struct Atom {
    pub kind: [u8; 4],
    pub length: u64,
    pub header: usize,
}

pub fn atom(bytes: &[u8], remaining: u64) -> Result<Atom> {
    let kind = *fixed(bytes, 4)?;
    let (header, length) = match be32(bytes, 0)? {
        0 => return Err("unbounded MOV atom"),
        1 => (16, u64::from_be_bytes(*fixed(bytes, 8)?)),
        size => (8, u64::from(size)),
    };
    if length < header as u64 || length > remaining {
        return Err("invalid MOV atom length");
    }
    Ok(Atom {
        kind,
        length,
        header,
    })
}

/// Select exactly one child. Differing alternatives such as stco + co64
/// are ambiguous too. Each scan is shallow and the traversal depth is fixed.
fn child<'a>(mut data: &'a [u8], kinds: &[[u8; 4]]) -> Result<([u8; 4], &'a [u8])> {
    let mut found = None;
    for _ in 0..4096 {
        if data.is_empty() {
            return found.ok_or("missing required MOV atom");
        }
        let item = atom(data, data.len() as u64)?;
        if kinds.contains(&item.kind) {
            if found.is_some() {
                return Err("ambiguous MOV layout, expected one video track");
            }
            found = Some((item.kind, &data[item.header..item.length as usize]));
        }
        data = &data[item.length as usize..];
    }
    Err("too many MOV child atoms")
}

fn single<'a>(data: &'a [u8], kind: &[u8; 4]) -> Result<&'a [u8]> {
    Ok(child(data, &[*kind])?.1)
}

fn table(data: &[u8], width: usize) -> Result<&[u8]> {
    let count = be32(data, 4)? as usize;
    if be32(data, 0)? != 0 || !(1..=MAX_BLOCKS).contains(&count) || data.len() != 8 + count * width
    {
        return Err("invalid MOV table count");
    }
    Ok(&data[8..])
}

/// Require an unfragmented, self-contained, single video track whose sample
/// and chunk tables account for the entire mdat. Only the dedicated HEVC
/// path can select the bounded shared-display mapping.
#[derive(Debug)]
pub struct VideoTrack {
    pub hevc: Option<crate::weighted::Profile>,
    pub shared: Option<shared::Bank>,
    width: u16,
    height: u16,
    pub sizes: Vec<u32>,
    /// Offset within the moov payload of the first variable stsz entry.
    /// A single uniform sample size has no array.
    pub size_table: Option<usize>,
    pub chunks: usize,
    tables: resize::Tables,
}

pub type ProRes = VideoTrack;

impl VideoTrack {
    pub fn parse(moov: &[u8], data_start: u64, data_len: u64) -> Result<Self> {
        Self::parse_format(moov, data_start, data_len, false)
    }

    pub fn prepared_hevc(moov: &[u8], data_start: u64, data_len: u64) -> Result<Self> {
        Self::parse_format(moov, data_start, data_len, true)
    }

    fn parse_format(moov: &[u8], data_start: u64, data_len: u64, hevc: bool) -> Result<Self> {
        if moov.len() > MAX_MOOV
            || data_start
                .checked_add(data_len)
                .is_none_or(|n| n > crate::recipe::MAX_LOGICAL)
        {
            return Err("unsupported MOV size");
        }
        let (kind, trak) = child(moov, &[*b"trak", *b"mvex"])?;
        if &kind != b"trak" {
            return Err("fragmented MOV is unsupported");
        }
        let mdia = single(trak, b"mdia")?;
        if fixed::<4>(single(mdia, b"hdlr")?, 8)? != b"vide" {
            return Err("not a video track");
        }
        let minf = single(mdia, b"minf")?;
        let references = single(single(minf, b"dinf")?, b"dref")?;
        if references != b"\0\0\0\0\0\0\0\x01\0\0\0\x0curl \0\0\0\x01" {
            return Err("expected one self-contained MOV data reference");
        }
        let stbl = single(minf, b"stbl")?;
        let description = single(stbl, b"stsd")?;
        // FFmpeg can emit a redundant hvc1 description when a bitstream
        // filter also supplies extradata. Require byte-for-byte duplicates.
        let descriptions = be32(description, 4)?;
        if be32(description, 0)? != 0 || !(descriptions == 1 || (hevc && descriptions == 2)) {
            return Err("expected one effective sample description");
        }
        let mut entry = &description[8..];
        if descriptions == 2 {
            let (a, b) = entry.split_at(entry.len() / 2);
            if a != b {
                return Err("inconsistent HEVC sample descriptions");
            }
            entry = a;
        }
        let codec = atom(entry, entry.len() as u64)?;
        if codec.header != 8
            || codec.length != entry.len() as u64
            || entry.len() < 86
            || be16(entry, 14)? != 1
        {
            return Err("expected a single self-contained video sample description");
        }
        let hevc = if hevc {
            if &codec.kind != b"hvc1" {
                return Err("expected prepared hvc1 MP4");
            }
            Some(crate::weighted::configuration(single(
                &entry[86..],
                b"hvcC",
            )?)?)
        } else {
            if !matches!(&codec.kind, b"apco" | b"apcs" | b"apcn" | b"apch") {
                return Err("expected one ProRes 422 sample description");
            }
            None
        };
        let width = be16(entry, 32)?;
        let height = be16(entry, 34)?;
        if width == 0 || height == 0 {
            return Err("invalid video dimensions");
        }

        let (kind, stsz) = child(stbl, &[*b"stsz", *b"stz2"])?;
        if &kind != b"stsz" || be32(stsz, 0)? != 0 {
            return Err("expected an stsz sample size table");
        }
        let common = be32(stsz, 4)?;
        let count = be32(stsz, 8)? as usize;
        if !(1..=MAX_BLOCKS).contains(&count)
            || stsz.len() != 12 + if common == 0 { count * 4 } else { 0 }
        {
            return Err("invalid sample size table");
        }
        let sizes = if common == 0 {
            stsz[12..]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|s| u32::from_be_bytes(*s))
                .collect()
        } else {
            vec![common; count]
        };
        let (kind, chunks) = child(stbl, &[*b"stco", *b"co64"])?;
        let step = if &kind == b"stco" { 4 } else { 8 };
        let chunks = table(chunks, step)?;
        let entries = table(single(stbl, b"stsc")?, 12)?.as_chunks::<12>().0;
        let shared = if hevc.is_some() && step == 8 {
            shared::parse(stbl, chunks, &sizes, data_start, data_len)?
        } else {
            None
        };
        if hevc.is_some_and(|p| p.wavefront) && shared.is_none_or(|bank| bank.period != 1) {
            return Err("expected exactly one display sample for wavefront fixture");
        }
        let mut next = 0;
        let mut per_chunk = 0;
        let mut pos = data_start;
        let mut sample = 0;
        let mut first_sample = Vec::new();
        if shared.is_none() {
            for (i, offset) in chunks.chunks_exact(step).enumerate() {
                first_sample.push(sample);
                let recorded = if step == 4 {
                    u64::from(be32(offset, 0)?)
                } else {
                    u64::from_be_bytes(*fixed(offset, 0)?)
                };
                if recorded != pos {
                    return Err("non-contiguous MOV media or mismatched chunk offset");
                }
                if let Some(e) = entries.get(next) {
                    let first = be32(e, 0)? as usize;
                    if first < i + 1 || !(1..=descriptions).contains(&be32(e, 8)?) {
                        return Err("invalid sample-to-chunk mapping");
                    }
                    if first == i + 1 {
                        per_chunk = be32(e, 4)? as usize;
                        next += 1;
                    }
                }
                if per_chunk == 0 || per_chunk > count - sample {
                    return Err("invalid samples per chunk");
                }
                for &size in &sizes[sample..sample + per_chunk] {
                    if size < (if hevc.is_some() { 14 } else { 101 }) {
                        return Err("short video sample");
                    }
                    pos += u64::from(size);
                }
                sample += per_chunk;
            }
            if sample != count || next != entries.len() || pos != data_start + data_len {
                return Err("sample tables do not exactly cover mdat");
            }
        }
        Ok(Self {
            hevc,
            shared,
            width,
            height,
            sizes,
            size_table: (common == 0).then(|| stsz.as_ptr() as usize - moov.as_ptr() as usize + 12),
            chunks: chunks.len() / step,
            tables: resize::Tables::new(
                moov,
                [trak, mdia, minf, stbl, stsz],
                first_sample,
                chunks,
                step == 8,
                data_start,
            )?,
        })
    }

    /// A frame consists of length + icpf + a length-prefixed frame header,
    /// then picture data. Only accept progressive 422 with an explicit luma
    /// table. Check the frame size against the independent sample table.
    pub fn luma<'a>(&self, header: &'a [u8], sample: usize) -> Result<&'a [u8; 64]> {
        let size = *self.sizes.get(sample).ok_or("missing sample")?;
        let prefix: &[u8; 28] = fixed(header, 0)?;
        let flags = prefix[27];
        let hlen = match flags {
            2 => 84,
            3 => 148,
            _ => return Err("expected an explicit ProRes luma quantization table"),
        };
        if be32(prefix, 0)? != size
            || &prefix[4..8] != b"icpf"
            || be16(prefix, 8)? != hlen
            || be16(prefix, 10)? != 0
            || be16(prefix, 16)? != self.width
            || be16(prefix, 18)? != self.height
            || prefix[20] & 0xcc != 0x80
            || prefix[25] & 15 != 0
            || size <= u32::from(hlen) + 8
            || header.len() < 8 + usize::from(hlen)
        {
            return Err("unexpected ProRes frame layout, expected progressive 422");
        }
        if header[28..8 + usize::from(hlen)].contains(&0) {
            return Err("invalid ProRes quantizer");
        }
        fixed(header, 28)
    }
}
