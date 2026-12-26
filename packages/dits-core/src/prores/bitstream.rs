//! Bounded inspection of the SMPTE RDD 36 syntax. Work is proportional
//! to the number of slices and coded coefficients, never the decoded size.
use super::{Adjusted, Result, Stats, MAX_BLOCK_SIZE, MIN_FRAME};

type Book = (u32, u32, u32);

/// Rice order, exponential order, number of Rice prefixes.
fn dc(prev: u32) -> Book {
    match prev {
        0 => (0, 1, 1),
        1 | 2 => (1, 2, 1),
        3 | 4 => (2, 3, 2),
        _ => (3, 4, 1),
    }
}
fn run(prev: u32) -> Book {
    match prev {
        0 | 1 => (0, 1, 3),
        2 | 3 => (0, 1, 2),
        4 => (0, 1, 1),
        5..=8 => (1, 2, 2),
        9..=14 => (1, 2, 1),
        _ => (2, 3, 1),
    }
}
fn level(prev: u32) -> Book {
    match prev {
        0 | 4 => (0, 1, 1),
        1 => (0, 2, 3),
        2 => (0, 1, 2),
        3 => (0, 1, 3),
        5..=8 => (1, 2, 1),
        _ => (2, 3, 1),
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}
impl Reader<'_> {
    fn peek(&self) -> u32 {
        let rest = &self.data[self.pos / 8..];
        let word = if let Some(array) = rest.first_chunk::<8>() {
            u64::from_be_bytes(*array)
        } else {
            let mut scratch = [0; 8];
            scratch[..rest.len()].copy_from_slice(rest);
            u64::from_be_bytes(scratch)
        };
        ((word << (self.pos % 8)) >> 32) as u32
    }
    fn remaining(&self) -> usize {
        self.data.len() * 8 - self.pos
    }
    fn symbol(&mut self, (r, e, s): Book) -> Result<u32> {
        let bits = self.peek();
        let p = bits.leading_zeros();
        let count = if p < s { p + 1 + r } else { 2 * p + 1 + e - s };
        if count > 31 || count as usize > self.remaining() {
            return Err("truncated or overlong ProRes symbol");
        }
        self.pos += count as usize;
        let field = bits >> (32 - count);
        Ok(if p < s {
            (p << r) + field - (1 << r)
        } else {
            field - (1 << e) + (s << r)
        })
    }
    fn end_of_ac(&mut self, blocks: u32) -> Result<usize> {
        let (mut gap, mut magnitude) = (4, 2);
        let mut at = blocks;
        while self.remaining() > 7 || self.peek() != 0 {
            gap = self.symbol(run(gap))?;
            at += gap;
            if at >= blocks * 64 {
                return Err("AC position out of range");
            }
            magnitude = 1 + self.symbol(level(magnitude))?;
            if self.remaining() == 0 || magnitude > 32767 {
                return Err("invalid AC value");
            }
            self.pos += 1;
            at += 1;
        }
        Ok(self.pos)
    }
}

#[derive(Debug)]
pub(super) struct Slice<'a> {
    pub data: &'a [u8],
    pub y: usize,
    pub scale: i32,
    pub blocks: u32,
    pub first: i32,
    pub width: usize,
    pub min: i32,
    pub max: i32,
    pub payload: usize,
}

fn be16(data: &[u8], at: usize) -> usize {
    u16::from_be_bytes([data[at], data[at + 1]]) as usize
}
fn be32(data: &[u8], at: usize) -> usize {
    u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]) as usize
}
pub(super) fn code(dc: i32) -> (usize, u32) {
    let value = ((dc << 1) ^ (dc >> 31)) as u32 + 32;
    (2 * (32 - value.leading_zeros()) as usize - 6, value)
}

impl<'a> Slice<'a> {
    fn parse(data: &'a [u8], matrix: i32, blocks: u32) -> Result<Self> {
        if data.len() < 9 || data[0] != 48 || !(1..=224).contains(&data[1]) {
            return Err("expected a 6-byte progressive ProRes slice header");
        }
        let y = be16(data, 2);
        let cb = be16(data, 4);
        if y == 0 || cb == 0 || 6 + y + cb >= data.len() {
            return Err("invalid plane size");
        }
        let q = i32::from(data[1]);
        let scale = matrix * if q <= 128 { q } else { 4 * (q - 96) };
        if !(1..=32767).contains(&scale) {
            return Err("DC quantizer out of range");
        }
        let mut reader = Reader {
            data: &data[6..6 + y],
            pos: 0,
        };
        let zig = reader.symbol((5, 6, 1))? as i32;
        let first = (zig >> 1) ^ -(zig & 1);
        let width = reader.pos;
        let (mut low, mut high, mut value) = (first, first, first);
        let (mut symbol, mut sign) = (5, 1);
        for _ in 1..blocks {
            symbol = reader.symbol(dc(symbol))?;
            if symbol == 0 {
                sign = 1
            } else if symbol % 2 != 0 {
                sign = -sign
            }
            value += sign * (symbol as i32 + 1) / 2;
            low = low.min(value);
            high = high.max(value);
        }
        // Compare before multiplication even for malicious DC values.
        if low < -16384 / scale || high > 16384 / scale {
            return Err("input DC outside supported product range");
        }
        let payload = reader.end_of_ac(blocks)? - width;
        Ok(Self {
            data,
            y,
            scale,
            blocks,
            first,
            width,
            min: low,
            max: high,
            payload,
        })
    }

    pub fn new_size(&self, width: usize) -> usize {
        (self.payload + width).div_ceil(8)
    }

    fn append(&self, x: i32, out: &mut Vec<u8>) -> Result<()> {
        let (width, value) = code(x);
        let n = self.new_size(width);
        let count = u16::try_from(n).map_err(|_| "DC-adjusted plane too large")?;
        let y = &self.data[6..6 + self.y];
        out.extend(&self.data[..2]);
        out.extend(count.to_be_bytes());
        out.extend(&self.data[4..6]);
        let prefix = (value << (32 - width)).to_be_bytes();
        let start = out.len();
        if width == self.width {
            out.extend(y);
        } else {
            // Copy the unchanged suffix as a bit string. A partial byte
            // at the front is overlaid by the replacement prefix below.
            out.resize(start + width / 8, 0);
            for i in width / 8..n {
                let at = i * 8 + self.width - width;
                let a = y.get(at / 8).copied().unwrap_or(0);
                let b = y.get(at / 8 + 1).copied().unwrap_or(0);
                out.push((u16::from_be_bytes([a, b]) >> (8 - at % 8)) as u8);
            }
        }
        for (i, v) in prefix.iter().enumerate().take(width.div_ceil(8)) {
            let mask = 0xffu8 << (8 - (width - i * 8).min(8));
            out[start + i] = (out[start + i] & !mask) | (v & mask);
        }
        out.extend(&self.data[6 + self.y..]);
        Ok(())
    }
}

pub(super) struct Picture<'a> {
    pub header: &'a [u8],
    pub slices: Vec<Slice<'a>>,
}

impl<'a> Picture<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        if !(MIN_FRAME as usize..=MAX_BLOCK_SIZE as usize).contains(&data.len())
            || be32(data, 0) != data.len()
            || &data[4..8] != b"icpf"
            || be16(data, 10) != 0
            || data[20] & 0xcc != 0x80
            || data[25] & 15 != 0
        {
            return Err("expected a bounded progressive 422 frame");
        }
        let header = match data[27] {
            2 => 84,
            3 => 148,
            _ => return Err("expected an explicit luma matrix"),
        };
        let pic = header + 8;
        let w = be16(data, 16).div_ceil(16);
        let h = be16(data, 18).div_ceil(16);
        if be16(data, 8) != header
            || pic + 8 > data.len()
            || w == 0
            || h == 0
            || data[28..pic].contains(&0)
            || data[pic] != 64
            || be32(data, pic + 1) != data.len() - pic
            || !matches!(data[pic + 7], 0 | 16 | 32 | 48)
        {
            return Err("unexpected picture dimensions, matrix or framing");
        }
        let count = be16(data, pic + 5);
        let width = 1usize << (data[pic + 7] / 16);
        let expected = h * (w / width + (w % width).count_ones() as usize);
        let mut pos = pic + 8 + 2 * count;
        if expected != count || pos > data.len() {
            return Err("wrong number of slices");
        }
        let mut slices = Vec::with_capacity(count);
        for _ in 0..h {
            let mut remain = w;
            while remain != 0 {
                let columns = width.min(1 << remain.ilog2());
                let size = be16(data, pic + 8 + 2 * slices.len());
                let bytes = data.get(pos..pos + size).ok_or("truncated slice")?;
                slices.push(Slice::parse(
                    bytes,
                    i32::from(data[28]),
                    columns as u32 * 4,
                )?);
                pos += size;
                remain -= columns;
            }
        }
        if pos != data.len() {
            return Err("trailing frame data");
        }
        Ok(Self {
            header: &data[..pic + 8],
            slices,
        })
    }

    pub fn render(&self, values: &[i32], delta: i16) -> Result<Adjusted> {
        let pic = self.header.len() - 8;
        let mut data = Vec::with_capacity(be32(self.header, 0));
        data.extend(self.header);
        data.resize(data.len() + 2 * self.slices.len(), 0);
        let mut stats = Stats::default();
        for (i, (s, &x)) in self.slices.iter().zip(values).enumerate() {
            let at = data.len();
            s.append(x, &mut data)?;
            let len =
                u16::try_from(data.len() - at).map_err(|_| "adjusted slice exceeds 16 bits")?;
            data[pic + 8 + 2 * i..pic + 10 + 2 * i].copy_from_slice(&len.to_be_bytes());
            stats.slices += 1;
            stats.shifted += u64::from(s.first != x);
            stats.repacked += u64::from(s.width != code(x).0);
            stats.resized += u64::from(s.data.len() != usize::from(len));
            let error = ((x - s.first) * s.scale - 32 * i32::from(delta)).unsigned_abs();
            stats.max_error = stats.max_error.max(error);
            stats.blocks += u64::from(s.blocks);
            stats.loss += u64::from(s.blocks) * u64::from(error).pow(2);
        }
        let n = data.len() as u32;
        if !(MIN_FRAME..=MAX_BLOCK_SIZE).contains(&n) {
            return Err("DC output exceeds frame limit");
        }
        data[..4].copy_from_slice(&n.to_be_bytes());
        data[pic + 1..pic + 5].copy_from_slice(&(n - pic as u32).to_be_bytes());
        Ok(Adjusted {
            data,
            stats,
            known_differences: None,
        })
    }
}
