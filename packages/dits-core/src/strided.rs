//! Map lighting on packed frames onto the pixel rows of an arbitrary file.
//! The wire program stores all coordinates. No header parsing during replay.

use crate::{lighting::Lighting, recipe::MAX_LOGICAL};
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Strided {
    light: Lighting,
    start: u64,
    row: u32,
    stride: u64,
    extent: u64,
    line: u64,
}

impl Strided {
    pub fn new(light: Lighting, start: u64, row: u32, stride: u64) -> Result<Self> {
        let f = light.frame();
        let [_, height] = f.dimensions();
        let line = f.row_bytes();
        let extent = u64::from(row) * u64::from(height - 1) + line;
        let last = light.keys().last().ok_or("missing lighting keys")?.frame;
        if u64::from(row) < line
            || stride < extent
            || stride > MAX_LOGICAL
            || last
                .checked_mul(stride)
                .and_then(|v| v.checked_add(start))
                .and_then(|v| v.checked_add(extent))
                .is_none_or(|end| end > MAX_LOGICAL)
        {
            return Err("invalid row or frame addressing");
        }
        Ok(Self {
            light,
            start,
            row,
            stride,
            extent,
            line,
        })
    }
    pub fn light(&self) -> &Lighting {
        &self.light
    }
    pub fn addressing(&self) -> (u64, u32, u64) {
        (self.start, self.row, self.stride)
    }

    /// Half-open interval enclosing all potentially changed bytes.
    pub fn span(&self) -> (u64, u64) {
        let keys = self.light.keys();
        (
            self.start + self.stride * keys[0].frame,
            self.start + self.stride * keys[keys.len() - 1].frame + self.extent,
        )
    }

    fn split_word(&self, at: u64) -> bool {
        if self.light.frame().bits() == 8 {
            return false;
        }
        let (start, end) = self.span();
        if !(start..end).contains(&at) {
            return false;
        }
        let within = (at - self.start) % self.stride;
        let col = within % u64::from(self.row);
        within < self.extent && col < self.line && col % 2 != 0
    }

    /// Extend just enough to complete a split word. The first pixel can
    /// have a different parity in every row and every frame.
    pub fn cover(&self, start: u64, end: u64) -> Result<(u64, u64)> {
        if end < start || end > MAX_LOGICAL {
            return Err("invalid lighting byte range");
        }
        Ok((
            start - u64::from(self.split_word(start)),
            end + u64::from(self.split_word(end)),
        ))
    }

    /// Whether a multiple of two is always a safe point to split the
    /// operation. Used when combining two edits sample by sample.
    pub fn aligned(&self) -> bool {
        self.light.frame().bits() == 8 || (self.start | u64::from(self.row) | self.stride) & 1 == 0
    }

    pub fn apply(&self, offset: u64, data: &mut [u8]) -> Result<()> {
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or("lighting range overflow")?;
        if self.cover(offset, end)? != (offset, end) {
            return Err("partial strided lighting sample");
        }
        let (lo, hi) = self.span();
        let mut pos = offset.max(lo);
        let stop = end.min(hi);
        let row = u64::from(self.row);
        let packed_frame = self.light.frame().bytes();
        while pos < stop {
            let index = (pos - self.start) / self.stride;
            let base = self.start + index * self.stride;
            let step = stop.min(base + self.extent);
            while pos < step {
                let y = (pos - base) / row;
                let col = (pos - base) % row;
                if col >= self.line {
                    pos += row - col;
                    continue;
                }
                let n = if self.line == row {
                    step - pos
                } else {
                    (self.line - col).min(step - pos)
                };
                let i = (pos - offset) as usize;
                self.light.apply(
                    index * packed_frame + y * self.line + col,
                    &mut data[i..i + n as usize],
                )?;
                pos += n;
            }
            pos = base + self.stride;
        }
        Ok(())
    }
}
