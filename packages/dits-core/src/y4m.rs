//! Constant-time position mapping for a seekable, synthetic YUV4MPEG2
//! envelope over planar frames. No payload is copied into the repository.
//! The underlying raw frame bytes remain exactly as recorded.

use std::ops::Range;

const MARK: &[u8] = b"FRAME\n";
const M: u64 = MARK.len() as u64;
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Debug, Clone)]
pub struct Y4m {
    header: Vec<u8>,
    frame: u64,
    size: u64,
}

impl Y4m {
    /// Tightly packed, progressive planar data. Chroma planes round up
    /// at odd widths and heights. A high-bit-depth word is little-endian.
    pub fn new(
        layout: &str,
        width: u32,
        height: u32,
        fps: (u32, u32),
        raw_size: u64,
    ) -> Result<Self> {
        let invalid = |n| !(1..=65535).contains(&n);
        if invalid(width) || invalid(height) || invalid(fps.0) || invalid(fps.1) {
            return Err("Y4M dimensions and frame-rate terms must be in 1..=65535");
        }
        let (h, v, unit, code) = match layout {
            "gray8" => (0, 0, 1, "mono"),
            "gray16le" => (0, 0, 2, "mono16"),
            "yuv420p" => (2, 2, 1, "420jpeg"),
            "yuv422p" => (2, 1, 1, "422"),
            "yuv444p" => (1, 1, 1, "444"),
            "yuv420p10le" => (2, 2, 2, "420p10"),
            "yuv422p10le" => (2, 1, 2, "422p10"),
            "yuv444p10le" => (1, 1, 2, "444p10"),
            "yuv420p12le" => (2, 2, 2, "420p12"),
            "yuv422p12le" => (2, 1, 2, "422p12"),
            "yuv444p12le" => (1, 1, 2, "444p12"),
            "yuv420p16le" => (2, 2, 2, "420p16"),
            "yuv422p16le" => (2, 1, 2, "422p16"),
            "yuv444p16le" => (1, 1, 2, "444p16"),
            _ => return Err("Y4M requires a supported planar YUV or gray layout"),
        };
        let chroma = if h == 0 {
            0
        } else {
            2 * u64::from(width.div_ceil(h)) * u64::from(height.div_ceil(v))
        };
        let frame = (u64::from(width) * u64::from(height) + chroma) * unit;
        if frame + M > i32::MAX as u64 || raw_size == 0 || !raw_size.is_multiple_of(frame) {
            return Err("Y4M requires complete frames smaller than 2 GiB");
        }
        let header = format!(
            "YUV4MPEG2 W{width} H{height} F{}:{} Ip A1:1 C{code}\n",
            fps.0, fps.1
        )
        .into_bytes();
        let size = (raw_size / frame)
            .checked_mul(frame + M)
            .and_then(|body| body.checked_add(header.len() as u64))
            .filter(|&n| n <= i64::MAX as u64)
            .ok_or("Y4M output length overflow")?;
        Ok(Self {
            header,
            frame,
            size,
        })
    }

    pub fn size(&self) -> u64 {
        self.size
    }
    pub fn header(&self) -> &[u8] {
        &self.header
    }

    fn position(&self, position: u64) -> u64 {
        let n = position.saturating_sub(self.header.len() as u64);
        n / (self.frame + M) * self.frame + (n % (self.frame + M)).saturating_sub(M)
    }

    /// Even a read crossing many frame headers needs just one contiguous
    /// underlying source interval. A marker-only request needs zero bytes.
    pub fn input(&self, offset: u64, length: usize) -> Result<Range<u64>> {
        let end = offset
            .checked_add(length as u64)
            .filter(|&n| n <= self.size)
            .ok_or("Y4M read past end")?;
        Ok(self.position(offset)..self.position(end))
    }

    /// Populate the requested view from exactly the bytes given by input().
    pub fn fill(&self, offset: u64, mut raw: &[u8], mut out: &mut [u8]) -> Result<()> {
        let range = self.input(offset, out.len())?;
        if raw.len() as u64 != range.end - range.start {
            return Err("wrong Y4M source range length");
        }
        if offset < self.header.len() as u64 {
            let slice = &self.header[offset as usize..];
            let count = slice.len().min(out.len());
            out[..count].copy_from_slice(&slice[..count]);
            out = &mut out[count..];
        }
        let stride = (self.frame + M) as usize;
        let mut local =
            (offset.saturating_sub(self.header.len() as u64) % (self.frame + M)) as usize;
        while !out.is_empty() {
            if local < MARK.len() {
                let count = (MARK.len() - local).min(out.len());
                out[..count].copy_from_slice(&MARK[local..local + count]);
                out = &mut out[count..];
                local += count;
            }
            let count = (stride - local).min(out.len());
            out[..count].copy_from_slice(&raw[..count]);
            raw = &raw[count..];
            out = &mut out[count..];
            local = 0;
        }
        Ok(())
    }
}
