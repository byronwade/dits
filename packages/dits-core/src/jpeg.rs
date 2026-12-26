//! Experimental baseline JPEG luminance edits without another lossy
//! encode. Within one entropy interval each channel predicts DC from
//! the preceding block of the same channel. Changing the first luma DC
//! therefore adds a constant to every luma block until the next restart.
//!
//! Every block is checked before authoring. The version guarantee is
//! about the exact file bytes. Quantization, clipping, IDCT rounding,
//! chroma upsampling and color conversion affect the decoded samples.

mod codes;
mod prepare;
mod shift;
pub use prepare::{prepare, Prepared};
pub use shift::{shift, Change, Shift};

use crate::{entropy::MAX_BUFFER, quantize::jpeg_header};
use codes::{Bits, Table};

type Result<T> = std::result::Result<T, &'static str>;
pub const MAX_JPEG: usize = MAX_BUFFER as usize;
const MAX_INTERVALS: usize = 32_760;

#[derive(Clone, Copy, Default)]
struct Component {
    blocks: usize,
    dc: usize,
    ac: usize,
}

struct Image {
    start: usize,
    quant: u8,
    parts: Vec<Component>,
    tables: [Option<Table>; 4],
    mcus: usize,
    interval: usize,
    dri: Option<usize>,
}

#[derive(Clone, Copy)]
struct Interval {
    at: usize,
    end: usize,
    len: u8,
    pad: u8,
    dc: i32,
}

struct Scan {
    intervals: Vec<Interval>,
    y_blocks: usize,
    low: i32,
    high: i32,
    first_ac: Option<u8>,
}

impl Image {
    fn open(data: &[u8]) -> Result<Self> {
        if data.len() > MAX_JPEG {
            return Err("JPEG exceeds 64 MiB");
        }
        // Shared header validation checks the bounds of every segment,
        // component order, precision, sampling and DQT availability.
        let hdr = jpeg_header(data, false)?;
        let mut image = Image {
            start: hdr.data_start,
            quant: data[hdr.offset],
            parts: Vec::new(),
            tables: std::array::from_fn(|_| None),
            mcus: 0,
            interval: 0,
            dri: None,
        };
        let mut at = 2;
        while at < image.start {
            let end = at + 2 + usize::from(u16::from_be_bytes([data[at + 2], data[at + 3]]));
            let payload = &data[at + 4..end];
            match data[at + 1] {
                0xc0 => image.dimensions(payload)?,
                0xc4 => image.codes(data, at + 2, end)?,
                0xdd => {
                    let [a, b] = *payload else {
                        return Err("invalid JPEG restart interval");
                    };
                    if image.dri.replace(at).is_some() {
                        return Err("repeated JPEG restart interval");
                    }
                    image.interval = usize::from(u16::from_be_bytes([a, b]));
                }
                0xda => {
                    for (c, item) in image.parts.iter_mut().zip(payload[1..].as_chunks::<2>().0) {
                        if item[1] & 0xee != 0 {
                            return Err("invalid baseline selector");
                        }
                        c.dc = usize::from(item[1] >> 4);
                        c.ac = 2 + usize::from(item[1] & 1);
                        if image.tables[c.dc].is_none() || image.tables[c.ac].is_none() {
                            return Err("missing JPEG Huffman table");
                        }
                    }
                }
                _ => {}
            }
            at = end;
        }
        if image.interval == 0 {
            image.interval = image.mcus;
        }
        if image.mcus.div_ceil(image.interval) > MAX_INTERVALS {
            return Err("too many JPEG restart intervals");
        }
        Ok(image)
    }

    fn dimensions(&mut self, frame: &[u8]) -> Result<()> {
        let rows = usize::from(u16::from_be_bytes([frame[1], frame[2]]));
        let cols = usize::from(u16::from_be_bytes([frame[3], frame[4]]));
        if rows * cols > 1 << 28 {
            return Err("JPEG exceeds 268435456 pixels");
        }
        let mut h = 1;
        let mut v = 1;
        for c in frame[6..].as_chunks::<3>().0 {
            // Single-component scans always code one block per MCU.
            let (x, y) = if frame[5] == 1 {
                (1, 1)
            } else {
                (usize::from(c[1] >> 4), usize::from(c[1] & 15))
            };
            h = h.max(x);
            v = v.max(y);
            self.parts.push(Component {
                blocks: x * y,
                ..Component::default()
            });
        }
        if self.parts.iter().map(|c| c.blocks).sum::<usize>() > 10 {
            return Err("too many blocks per JPEG MCU");
        }
        self.mcus = rows.div_ceil(8 * v) * cols.div_ceil(8 * h);
        Ok(())
    }

    fn codes(&mut self, data: &[u8], size_at: usize, end: usize) -> Result<()> {
        let mut pos = size_at + 2;
        if pos == end {
            return Err("empty JPEG DHT");
        }
        while pos < end {
            let id = data[pos];
            if id & 0xee != 0 {
                return Err("invalid baseline Huffman selector");
            }
            let index = usize::from((id >> 3) | (id & 1));
            let table = Table::parse(&data[pos + 1..end], size_at, pos + 1, index < 2)?;
            pos += 17 + table.values.len();
            if self.tables[index].replace(table).is_some() {
                return Err("repeated JPEG Huffman table");
            }
        }
        Ok(())
    }

    fn table(&self, id: usize) -> Result<&Table> {
        self.tables[id].as_ref().ok_or("missing JPEG table")
    }

    fn scan(&self, data: &[u8], visitor: &mut impl Visitor) -> Result<Scan> {
        let mut scan = Scan {
            intervals: Vec::new(),
            y_blocks: 0,
            low: i32::MAX,
            high: i32::MIN,
            first_ac: None,
        };
        let mut r = Bits::at(data, self.start);
        let mut left = self.mcus;
        while left != 0 {
            let mut prev = [0; 3];
            let count = left.min(self.interval);
            left -= count;
            let at = r.at;
            let mut first_dc = 0;
            let mut len = 0;
            for _ in 0..count {
                for (c, part) in self.parts.iter().enumerate() {
                    let dc = self.table(part.dc)?;
                    let ac = self.table(part.ac)?;
                    for _ in 0..part.blocks {
                        let category = dc.symbol(&mut r)?;
                        prev[c] += r.signed(category)?;
                        let value = prev[c];
                        if !(-1024..=1023).contains(&value) {
                            return Err("DC outside baseline range");
                        }
                        if len == 0 {
                            first_dc = value;
                            len = dc.codes[usize::from(category)].len + category;
                        }
                        if c == 0 {
                            scan.low = scan.low.min(value);
                            scan.high = scan.high.max(value);
                            scan.y_blocks += 1;
                        }
                        visitor.dc(c, part.dc, value)?;
                        let mut k = 1;
                        while k < 64 {
                            let sym = ac.symbol(&mut r)?;
                            scan.first_ac.get_or_insert(sym);
                            let n = sym & 15;
                            let amplitude = r.take(n)?;
                            visitor.ac(part.ac, sym, amplitude)?;
                            if sym == 0 {
                                break;
                            }
                            k += usize::from(sym >> 4) + 1;
                            if k > 64 {
                                return Err("JPEG AC run exceeds block");
                            }
                        }
                    }
                }
            }
            let restart = (scan.intervals.len() % 8) as u8;
            scan.intervals.push(Interval {
                at,
                end: r.at,
                len,
                pad: r.remaining,
                dc: first_dc,
            });
            r.marker(if left == 0 { 0xd9 } else { 0xd0 + restart })?;
        }
        if r.at != data.len() {
            return Err("trailing data after JPEG EOI");
        }
        Ok(scan)
    }
}

// Reuse the exact same bounded syntax walk during optional preparation.
trait Visitor {
    fn dc(&mut self, _component: usize, _table: usize, _value: i32) -> Result<()> {
        Ok(())
    }
    fn ac(&mut self, _table: usize, _symbol: u8, _amplitude: u32) -> Result<()> {
        Ok(())
    }
}
impl Visitor for () {}
