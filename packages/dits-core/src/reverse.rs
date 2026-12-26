//! Address a fixed-width sample permutation without a per-pixel copy
//! table. Only byte coordinates reach the reader. No codec is used.
use crate::{
    pixels,
    recipe::MAX_LOGICAL,
    sample_layout::{self, Container},
};

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reverse {
    at: u64,
    unit: u64,
    items: u64,
    pad: u64,
    groups: u64,
    stride: u64,
    length: u64,
}

impl Reverse {
    /// In every group reverse the order of items, preserving the order
    /// of bytes in an item and the padding at the end of the group.
    pub fn new(at: u64, unit: u64, items: u64, pad: u64, groups: u64) -> Result<Self> {
        if unit == 0 || items < 2 || groups == 0 {
            return Err("empty or identity reversal");
        }
        let stride = unit
            .checked_mul(items)
            .and_then(|n| n.checked_add(pad))
            .ok_or("reverse group size overflow")?;
        let length = stride
            .checked_mul(groups)
            .ok_or("reverse length overflow")?;
        if at.checked_add(length).is_none_or(|end| end > MAX_LOGICAL) {
            return Err("reverse range too large");
        }
        Ok(Self {
            at,
            unit,
            items,
            pad,
            groups,
            stride,
            length,
        })
    }

    pub fn parameters(self) -> [u64; 5] {
        [self.at, self.unit, self.items, self.pad, self.groups]
    }

    pub fn start(self) -> u64 {
        self.at
    }
    pub fn length(self) -> u64 {
        self.length
    }

    /// Read with an exact source callback. Handle partial items directly
    /// (even if an item is larger than addressable memory). All complete
    /// groups in the middle share a single contiguous read.
    pub fn read<E>(
        self,
        mut offset: u64,
        output: &mut [u8],
        mut read: impl FnMut(u64, &mut [u8]) -> std::result::Result<(), E>,
    ) -> std::result::Result<usize, E> {
        let len = self.length.saturating_sub(offset).min(output.len() as u64) as usize;
        let mut dest = &mut output[..len];
        let active = self.stride - self.pad;
        while !dest.is_empty() {
            let pos = offset % self.stride;
            let group = self.at + offset - pos;
            let available = dest.len() as u64;
            let used = if pos == 0 && available >= self.stride {
                let n = (available - available % self.stride) as usize;
                read(group, &mut dest[..n])?;
                for row in dest[..n].chunks_exact_mut(self.stride as usize) {
                    reverse_units(&mut row[..active as usize], self.unit as usize);
                }
                n
            } else if pos >= active {
                let n = (self.stride - pos).min(available) as usize;
                read(group + pos, &mut dest[..n])?;
                n
            } else {
                let lane = pos % self.unit;
                if lane != 0 || available < self.unit {
                    let n = (self.unit - lane).min(available) as usize;
                    let item = active - (pos - lane) - self.unit;
                    read(group + item + lane, &mut dest[..n])?;
                    n
                } else {
                    let n = (active - pos).min(available - available % self.unit);
                    read(group + (active - pos - n), &mut dest[..n as usize])?;
                    reverse_units(&mut dest[..n as usize], self.unit as usize);
                    n as usize
                }
            };
            offset += used as u64;
            dest = &mut dest[used..];
        }
        Ok(len)
    }

    /// Test an available interval directly against the immutable source.
    pub fn matches(self, source: &[u8], target: &[u8]) -> bool {
        if source.len() != target.len() || self.at + self.length > source.len() as u64 {
            return false;
        }
        let start = self.at as usize;
        let stop = start + self.length as usize;
        if source[..start] != target[..start] || source[stop..] != target[stop..] {
            return false;
        }
        let mut scratch = [0u8; 8192];
        let mut at = 0;
        for part in target[start..stop].chunks(scratch.len()) {
            let answer = self.read(at, &mut scratch[..part.len()], |offset, dest| {
                let off = offset as usize;
                dest.copy_from_slice(&source[off..off + dest.len()]);
                Ok::<(), ()>(())
            });
            if answer != Ok(part.len()) || part != &scratch[..part.len()] {
                return false;
            }
            at += part.len() as u64;
        }
        true
    }
}

fn reverse_units(bytes: &mut [u8], unit: usize) {
    if unit == 1 {
        bytes.reverse();
    } else {
        let half = bytes.len() / unit / 2 * unit;
        let (left, right) = bytes.split_at_mut(half);
        for (a, b) in left
            .chunks_exact_mut(unit)
            .zip(right.rchunks_exact_mut(unit))
        {
            a.swap_with_slice(b);
        }
    }
}

/// Spatial axes for packed photos. A vertical flip reverses complete
/// stored rows, including their row padding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, Copy)]
struct Raster {
    start: u64,
    unit: u64,
    columns: u64,
    stride: u64,
    rows: u64,
}

impl Raster {
    fn parse(prefix: &[u8], size: u64) -> Result<Self> {
        if matches!(prefix.get(..4), Some(b"II*\0" | b"MM\0*")) {
            return tiff(prefix, size);
        }
        let container = pixels::Container::guess(prefix).ok_or("not a packed photo")?;
        if container == pixels::Container::Y4m {
            return Err("use explicit raw groups for movie data");
        }
        let layout = container.parse(prefix, size)?;
        let (start, stride) = layout.stored_rows();
        let [w, h] = layout.frame().dimensions();
        let columns = u64::from(w);
        let unit = layout.frame().row_bytes() / columns;
        Ok(Self {
            start,
            unit,
            columns,
            stride,
            rows: u64::from(h),
        })
    }

    fn reverse(self, axis: Axis) -> Result<Reverse> {
        match axis {
            Axis::Horizontal => Reverse::new(
                self.start,
                self.unit,
                self.columns,
                self.stride - self.columns * self.unit,
                self.rows,
            ),
            Axis::Vertical => Reverse::new(self.start, self.stride, self.rows, 0, 1),
        }
    }
}

/// Accept a bounded classic TIFF/IFD with one tightly packed RGB or
/// grayscale strip. More elaborate containers use ordinary exact ingest.
fn tiff(prefix: &[u8], size: u64) -> Result<Raster> {
    let bad = "unsupported or malformed single-strip TIFF";
    let little = prefix.starts_with(b"II");
    let word = |at: usize| -> Result<u16> {
        let bytes = *prefix.get(at..).and_then(|s| s.first_chunk()).ok_or(bad)?;
        Ok(if little {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        })
    };
    let long = |at: usize| -> Result<u32> {
        let bytes = *prefix.get(at..).and_then(|s| s.first_chunk()).ok_or(bad)?;
        Ok(if little {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        })
    };
    let offset = long(4)? as usize;
    if !(8..=sample_layout::LIMIT).contains(&offset) {
        return Err(bad);
    }
    let count = word(offset)? as usize;
    if count == 0 || count > 512 {
        return Err(bad);
    }
    let end = offset + 2 + count * 12;
    if long(end)? != 0 {
        return Err(bad);
    }
    let mut fields = [None; 30];
    let mut bits = None;
    let mut header_end = end + 4;
    for entry in (offset + 2..end).step_by(12) {
        let tag = word(entry)?;
        let ty = word(entry + 2)?;
        let n = long(entry + 4)?;
        if tag == 258 {
            if ty != 3 || bits.is_some() || !matches!(n, 1 | 3 | 4) {
                return Err(bad);
            }
            let loc = if n == 1 {
                entry + 8
            } else {
                let loc = long(entry + 8)? as usize;
                if loc < end + 4 || loc > sample_layout::LIMIT {
                    return Err(bad);
                }
                header_end = header_end.max(loc + 2 * n as usize);
                loc
            };
            let depth = word(loc)?;
            if !matches!(depth, 8 | 16) || (1..n as usize).any(|i| word(loc + i * 2) != Ok(depth)) {
                return Err(bad);
            }
            bits = Some((u64::from(depth / 8), u64::from(n)));
        } else if matches!(
            tag,
            256 | 257 | 259 | 262 | 273 | 274 | 277 | 278 | 279 | 284
        ) {
            let f = &mut fields[(tag - 256) as usize];
            if n != 1 || f.is_some() {
                return Err(bad);
            }
            *f = Some(match ty {
                3 => u64::from(word(entry + 8)?),
                4 => u64::from(long(entry + 8)?),
                _ => return Err(bad),
            });
        } else if matches!(tag, 266 | 317 | 322..=325 | 330 | 339) {
            return Err(bad);
        }
    }
    let get = |t: usize| fields[t - 256];
    let columns = get(256).ok_or(bad)?;
    let rows = get(257).ok_or(bad)?;
    let (bytes, channels) = bits.ok_or(bad)?;
    let unit = bytes * channels;
    let stride = unit * columns;
    let start = get(273).ok_or(bad)?;
    let length = stride.checked_mul(rows).ok_or(bad)?;
    if columns == 0
        || rows == 0
        || start < header_end as u64
        || start.checked_add(length).is_none_or(|end| end > size)
        || get(259).unwrap_or(1) != 1
        || get(274).unwrap_or(1) != 1
        || get(277).unwrap_or(1) != channels
        || get(278).unwrap_or(rows) < rows
        || get(279) != Some(length)
        || get(284).unwrap_or(1) != 1
        || !matches!((channels, get(262)), (1, Some(0 | 1)) | (3 | 4, Some(2)))
    {
        return Err(bad);
    }
    Ok(Raster {
        start,
        unit,
        columns,
        stride,
        rows,
    })
}

pub fn photo(prefix: &[u8], size: u64, axis: Axis) -> Result<Reverse> {
    Raster::parse(prefix, size)?.reverse(axis)
}

pub fn sound(prefix: &[u8], size: u64) -> Result<Reverse> {
    let kind = Container::guess(prefix, size).ok_or("expected PCM WAVE or AIFF")?;
    let layout = kind.layout(prefix, size)?;
    let unit = layout
        .audio_frame_bytes
        .ok_or("expected PCM WAVE or AIFF")?;
    let field = layout.primary;
    let length = field.end()? - field.start;
    Reverse::new(field.start, unit, length / unit, 0, 1)
}

/// Header-based hints. An accidental match still has to reproduce every
/// byte of the supplied version. STL changes the order of whole triangles.
pub fn candidates(prefix: &[u8], size: u64) -> Vec<Reverse> {
    let mut result = Vec::new();
    if let Ok(raster) = Raster::parse(prefix, size) {
        for axis in [Axis::Horizontal, Axis::Vertical] {
            if let Ok(plan) = raster.reverse(axis) {
                result.push(plan);
            }
        }
    } else if let Ok(plan) = sound(prefix, size) {
        result.push(plan);
    } else if Container::guess(prefix, size) == Some(Container::Stl) {
        if let Ok(plan) = Reverse::new(84, 50, (size - 84) / 50, 0, 1) {
            result.push(plan);
        }
    }
    result
}

/// Infer packed record or frame reversals without a name, header or
/// media decoder. Both the item and the full group must divide the
/// file length. Sparse probes only reject possibilities. A match needs
/// an exhaustive comparison and a second verified replay at ingest.
pub fn infer_packed(base: &[u8], target: &[u8]) -> Option<Reverse> {
    let size = base.len() as u64;
    if !(2..=crate::assemble::SEARCH_LIMIT).contains(&size) || base.len() != target.len() {
        return None;
    }
    let first = base.iter().zip(target).position(|(a, b)| a != b)? as u64;
    let last = base.iter().zip(target).rposition(|(a, b)| a != b)? as u64;
    let mut divisors = Vec::new();
    for d in 1..=size.isqrt() {
        if size.is_multiple_of(d) {
            divisors.push(d);
            if d != size / d {
                divisors.push(size / d);
            }
        }
    }
    divisors.sort_unstable();
    let mut trials = 4;
    for (i, &stride) in divisors.iter().enumerate() {
        'item: for &unit in &divisors[..i] {
            if !stride.is_multiple_of(unit) {
                continue;
            }
            let probes = [first, last]
                .into_iter()
                .chain((0..=31).map(|j| j * (size - 1) / 31));
            for pos in probes {
                let inner = pos % stride;
                let source = pos - inner + (stride - unit - inner / unit * unit) + inner % unit;
                if base[source as usize] != target[pos as usize] {
                    continue 'item;
                }
            }
            let op = Reverse::new(0, unit, stride / unit, 0, size / stride).ok()?;
            if op.matches(base, target) {
                return Some(op);
            }
            trials -= 1;
            if trials == 0 {
                return None;
            }
        }
    }
    None
}
