//! Time-varying exposure offsets with an optional spatial gradient.
//! The operation acts on integer code values, not linear scene radiance.
//! Interpolate exactly in x, y and frame index, then round once. No cache,
//! frame decoding order, floating-point mode or wall clock affects a pixel.

use crate::recipe::{Transform, MAX_LOGICAL};
type Result<T> = std::result::Result<T, &'static str>;

/// Wire order. The first plane of planar YUV is luma. High-bit-depth
/// layouts use unsigned little-endian right-aligned 16-bit words.
pub const LAYOUTS: [&str; 18] = [
    "gray8",
    "rgb24",
    "rgba",
    "yuv420p",
    "yuv422p",
    "yuv444p",
    "gray16le",
    "rgb48le",
    "rgba64le",
    "yuv420p10le",
    "yuv422p10le",
    "yuv444p10le",
    "yuv420p12le",
    "yuv422p12le",
    "yuv444p12le",
    "yuv420p16le",
    "yuv422p16le",
    "yuv444p16le",
];
pub const MAX_KEYS: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    code: u8,
    width: u32,
    height: u32,
    bits: u8,
    channels: u64,
    bytes: u64,
}

impl Frame {
    pub fn new(layout: &str, width: u32, height: u32) -> Result<Self> {
        let code = LAYOUTS
            .iter()
            .position(|&s| s == layout)
            .ok_or("unknown pixel layout")? as u8;
        Self::decode(code, width, height)
    }
    pub fn decode(code: u8, width: u32, height: u32) -> Result<Self> {
        if !(1..=65535).contains(&width) || !(1..=65535).contains(&height) {
            return Err("lighting dimensions must be in 1..=65535");
        }
        let bits = match code {
            0..=5 => 8,
            6..=8 | 15..=17 => 16,
            9..=11 => 10,
            12..=14 => 12,
            _ => return Err("unknown pixel layout"),
        };
        let channels = match code {
            1 | 7 => 3,
            2 | 8 => 4,
            _ => 1,
        };
        let pixels = u64::from(width) * u64::from(height);
        let chroma = if matches!(code,3..=5|9..=17) {
            let (h, v) = match code % 3 {
                0 => (2, 2),
                1 => (2, 1),
                _ => (1, 1),
            };
            2 * u64::from(width.div_ceil(h)) * u64::from(height.div_ceil(v))
        } else {
            0
        };
        let bytes = (pixels * channels + chroma) * if bits > 8 { 2 } else { 1 };
        Ok(Self {
            code,
            width,
            height,
            bits,
            channels,
            bytes,
        })
    }
    pub fn dimensions(self) -> [u32; 2] {
        [self.width, self.height]
    }
    pub fn code(self) -> u8 {
        self.code
    }
    pub fn bits(self) -> u8 {
        self.bits
    }
    pub fn bytes(self) -> u64 {
        self.bytes
    }
    fn word(self) -> u64 {
        if self.bits > 8 {
            2
        } else {
            1
        }
    }
    fn pixel(self) -> u64 {
        self.word() * self.channels
    }
    /// Number of stored bytes in one packed RGB(A), gray or luma row.
    pub fn row_bytes(self) -> u64 {
        self.pixel() * u64::from(self.width)
    }
    fn active(self) -> u64 {
        self.pixel() * u64::from(self.width) * u64::from(self.height)
    }
    pub fn pattern(self) -> (u64, u64) {
        if self.active() != self.bytes {
            (self.bytes, self.active())
        } else if self.channels == 4 {
            (self.pixel(), self.word() * 3)
        } else {
            (self.word(), self.word())
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub frame: u64,
    /// Top left, top right, bottom left, bottom right.
    pub corners: [i32; 4],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lighting {
    frame: Frame,
    rect: [u32; 4],
    keys: Vec<Key>,
}

#[derive(Clone, Copy)]
struct Segment {
    left: Key,
    right: Key,
}

impl Segment {
    fn sample(self, frame: u64) -> ([i128; 4], i128) {
        let dt = i128::from((self.right.frame - self.left.frame).max(1));
        let pos = i128::from(frame - self.left.frame);
        let numerators = std::array::from_fn(|i| {
            i128::from(self.left.corners[i]) * (dt - pos) + i128::from(self.right.corners[i]) * pos
        });
        (numerators, dt)
    }
    fn uniform(self, frame: u64) -> Option<i32> {
        let (values, dt) = self.sample(frame);
        let q = values.map(|s| (s + dt / 2).div_euclid(dt) as i32);
        q.iter().all(|&v| v == q[0]).then_some(q[0])
    }
}

impl Lighting {
    pub fn new(frame: Frame, rect: [u32; 4], keys: Vec<Key>) -> Result<Self> {
        let [x, y, w, h] = rect;
        if w == 0
            || h == 0
            || x.checked_add(w).is_none_or(|end| end > frame.width)
            || y.checked_add(h).is_none_or(|end| end > frame.height)
        {
            return Err("lighting rectangle outside the frame");
        }
        if !(1..=MAX_KEYS).contains(&keys.len())
            || keys.windows(2).any(|p| p[0].frame >= p[1].frame)
            || keys
                .last()
                .is_none_or(|k| k.frame >= MAX_LOGICAL / frame.bytes)
        {
            return Err("expected 1..4096 increasing, in-range frame indices");
        }
        let bound = 1u32 << frame.bits;
        let mut changed = false;
        for key in &keys {
            let [a, b, c, d] = key.corners;
            if key.corners.iter().any(|q| q.unsigned_abs() >= bound)
                || (w == 1 && (a != b || c != d))
                || (h == 1 && (a != c || b != d))
            {
                return Err("invalid lighting corners for the selected pixels");
            }
            changed |= key.corners != [0; 4];
        }
        if !changed {
            return Err("empty lighting adjustment");
        }
        Ok(Self { frame, rect, keys })
    }
    pub fn frame(&self) -> Frame {
        self.frame
    }
    pub fn rect(&self) -> [u32; 4] {
        self.rect
    }
    pub fn keys(&self) -> &[Key] {
        &self.keys
    }
    /// Half-open frame-aligned range affected by this program.
    pub fn span(&self) -> (u64, u64) {
        (
            self.keys[0].frame * self.frame.bytes,
            (self.keys[self.keys.len() - 1].frame + 1) * self.frame.bytes,
        )
    }
    fn segment(&self, frame: u64) -> Segment {
        let i = self.keys.partition_point(|key| key.frame <= frame);
        Segment {
            left: self.keys[i - 1],
            right: self.keys[i.min(self.keys.len() - 1)],
        }
    }

    /// Sufficient condition for a stable effect over any whole cycles of
    /// a repeating input. A single temporal segment is affine in time.
    /// Every interpolant lies in the convex hull of its eight endpoints.
    /// Equal rounded endpoint values therefore prove a constant change.
    pub fn constant(&self, begin: u64, end: u64) -> Option<[i32; 4]> {
        let (lo, hi) = self.span();
        if end <= begin {
            return None;
        }
        if end <= lo || begin >= hi {
            return Some([0; 4]);
        }
        if begin < lo || end > hi {
            return None;
        }
        let first = begin / self.frame.bytes;
        let last = (end - 1) / self.frame.bytes;
        let segment = self.segment(first);
        if last > segment.right.frame {
            return None;
        }
        if segment.left.corners == segment.right.corners {
            return Some(segment.left.corners);
        }
        let q = segment.uniform(first)?;
        (segment.uniform(last)? == q).then_some([q; 4])
    }

    pub fn apply(&self, offset: u64, bytes: &mut [u8]) -> Result<()> {
        let f = self.frame;
        if f.word() == 2 && (offset | bytes.len() as u64) & 1 != 0 {
            return Err("partial lighting sample");
        }
        let end = offset
            .checked_add(bytes.len() as u64)
            .filter(|&v| v <= MAX_LOGICAL)
            .ok_or("invalid lighting window")?;
        let (first, last) = self.span();
        let begin = offset.max(first);
        let stop = end.min(last);
        if begin >= stop {
            return Ok(());
        }
        if self.rect == [0, 0, f.width, f.height] {
            if let Some([a, b, c, d]) = self.constant(begin, stop) {
                if a == b && b == c && c == d {
                    if a == 0 {
                        return Ok(());
                    }
                    let (period, active) = f.pattern();
                    let effect = if f.word() == 1 {
                        Transform::Add {
                            delta: a as i16,
                            period,
                            active,
                        }
                    } else {
                        Transform::Words {
                            bits: f.bits,
                            delta: a,
                            begin: 0,
                            length: last,
                            period,
                            active,
                        }
                    };
                    return effect.apply(
                        begin,
                        &mut bytes[(begin - offset) as usize..(stop - offset) as usize],
                    );
                }
            }
        }
        let [left, top, w, h] = self.rect.map(u64::from);
        let dx = i128::from((w - 1).max(1));
        let dy = i128::from((h - 1).max(1));
        let pixel = f.pixel();
        let pitch = u64::from(f.width) * pixel;
        for t in begin / f.bytes..stop.div_ceil(f.bytes) {
            let frame = t * f.bytes;
            let start_row = top.max(begin.saturating_sub(frame) / pitch);
            let end_row = (top + h).min((stop - frame).div_ceil(pitch));
            if start_row >= end_row {
                continue;
            }
            let (q, dt) = self.segment(t).sample(t);
            // At most 44 temporal bits and two 16-bit coordinates. All
            // products, even with signed 16-bit code offsets, fit in i128.
            let denominator = dx * dy * dt;
            for row in start_row..end_row {
                let x0 = frame + row * pitch + left * pixel;
                let lo = begin.max(x0);
                let hi = stop.min(x0 + w * pixel);
                if lo >= hi {
                    continue;
                }
                let y = i128::from(row - top);
                let l = q[0] * (dy - y) + q[2] * y;
                let r = q[1] * (dy - y) + q[3] * y;
                let slope = r - l;
                let bias = l * dx + denominator / 2;
                let mut x = (lo - x0) / pixel;
                let end_x = (hi - x0).div_ceil(pixel);
                // A row is affine. Jump directly to the next rounding
                // boundary instead of doing a division at every pixel.
                while x < end_x {
                    let value = bias + slope * i128::from(x);
                    let delta = value.div_euclid(denominator);
                    let run = if slope > 0 {
                        ((delta + 1) * denominator - value - 1) / slope + 1
                    } else if slope < 0 {
                        (value - delta * denominator) / (-slope) + 1
                    } else {
                        i128::from(end_x - x)
                    };
                    let next = x + run.min(i128::from(end_x - x)) as u64;
                    if delta != 0 {
                        let from = (x0 + x * pixel).max(lo);
                        let to = (x0 + next * pixel).min(hi);
                        self.shift(
                            delta as i32,
                            from - x0,
                            &mut bytes[(from - offset) as usize..(to - offset) as usize],
                        );
                    }
                    x = next;
                }
            }
        }
        Ok(())
    }

    fn shift(&self, delta: i32, offset: u64, data: &mut [u8]) {
        let f = self.frame;
        if f.bits == 8 {
            if f.channels == 4 {
                for (i, v) in data.iter_mut().enumerate() {
                    if (offset + i as u64) % 4 != 3 {
                        *v = (i32::from(*v) + delta).clamp(0, 255) as u8;
                    }
                }
            } else if delta > 0 {
                for v in data {
                    *v = v.saturating_add(delta as u8);
                }
            } else {
                for v in data {
                    *v = v.saturating_sub((-delta) as u8);
                }
            }
        } else {
            let max = (1i32 << f.bits) - 1;
            for (i, word) in data.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                if f.channels == 4 && (offset / 2 + i as u64) % 4 == 3 {
                    continue;
                }
                let y = (i32::from(u16::from_le_bytes(*word)) + delta).clamp(0, max);
                *word = (y as u16).to_le_bytes();
            }
        }
    }
}
