//! Transform selected fields in fixed-width records. All replay arithmetic
//! is integer, including the rounding of finite IEEE binary32 samples.

use crate::recipe::MAX_LOGICAL;
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Format {
    Byte = 0,
    S16Le = 1,
    S16Be = 2,
    S24Le = 3,
    S24Be = 4,
    S32Le = 5,
    S32Be = 6,
    F32Le = 7,
    F32Be = 8,
}

impl TryFrom<u8> for Format {
    type Error = &'static str;
    fn try_from(code: u8) -> Result<Self> {
        Ok(match code {
            0 => Self::Byte,
            1 => Self::S16Le,
            2 => Self::S16Be,
            3 => Self::S24Le,
            4 => Self::S24Be,
            5 => Self::S32Le,
            6 => Self::S32Be,
            7 => Self::F32Le,
            8 => Self::F32Be,
            _ => return Err("unknown sample type"),
        })
    }
}

impl Format {
    pub fn width(self) -> u32 {
        match self {
            Self::Byte => 1,
            Self::S16Le | Self::S16Be => 2,
            Self::S24Le | Self::S24Be => 3,
            _ => 4,
        }
    }
    pub fn is_float(self) -> bool {
        matches!(self, Self::F32Le | Self::F32Be)
    }
    fn big(self) -> bool {
        matches!(self, Self::S16Be | Self::S24Be | Self::S32Be | Self::F32Be)
    }
    fn read(self, bytes: &[u8]) -> u32 {
        let mut buf = [0; 4];
        if self.big() {
            buf[4 - bytes.len()..].copy_from_slice(bytes);
            u32::from_be_bytes(buf)
        } else {
            buf[..bytes.len()].copy_from_slice(bytes);
            u32::from_le_bytes(buf)
        }
    }
    fn write(self, raw: u32, bytes: &mut [u8]) {
        if self.big() {
            bytes.copy_from_slice(&raw.to_be_bytes()[4 - bytes.len()..]);
        } else {
            bytes.copy_from_slice(&raw.to_le_bytes()[..bytes.len()]);
        }
    }
    fn signed(self, raw: u32) -> i64 {
        let shift = 32 - 8 * self.width();
        i64::from(((raw << shift) as i32) >> shift)
    }
}

/// The first active byte, record count, record width, and number of
/// consecutive active bytes per record. A record need not be word-aligned.
/// Only active bytes are required in the final record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Field {
    pub format: Format,
    pub start: u64,
    pub count: u64,
    pub stride: u32,
    pub active: u32,
}

impl Field {
    pub fn packed(format: Format, start: u64, length: u64) -> Result<Self> {
        let stride = format.width();
        if !length.is_multiple_of(u64::from(stride)) {
            return Err("incomplete packed sample");
        }
        let field = Self {
            format,
            start,
            count: length / u64::from(stride),
            stride,
            active: stride,
        };
        field.end()?;
        Ok(field)
    }

    pub fn end(self) -> Result<u64> {
        if self.count == 0
            || self.active == 0
            || self.active > self.stride
            || !self.active.is_multiple_of(self.format.width())
        {
            return Err("invalid sample layout");
        }
        (self.count - 1)
            .checked_mul(self.stride.into())
            .and_then(|n| n.checked_add(self.start))
            .and_then(|n| n.checked_add(self.active.into()))
            .filter(|&n| n <= MAX_LOGICAL)
            .ok_or("sample span exceeds size limit")
    }

    /// Return the byte within the current word, zero outside the field.
    fn remainder(self, pos: u64, end: u64) -> u64 {
        if pos < self.start || pos >= end {
            return 0;
        }
        let local = (pos - self.start) % u64::from(self.stride);
        if local < u64::from(self.active) {
            local % u64::from(self.format.width())
        } else {
            0
        }
    }

    /// Extend a read just enough to include complete input samples.
    pub fn cover(self, start: u64, end: u64) -> Result<(u64, u64)> {
        if start > end || end > MAX_LOGICAL {
            return Err("invalid sample window");
        }
        let last = self.end()?;
        let tail = self.remainder(end, last);
        Ok((
            start - self.remainder(start, last),
            if tail == 0 {
                end
            } else {
                end + u64::from(self.format.width()) - tail
            },
        ))
    }

    pub fn aligned(self, boundary: u64) -> bool {
        let w = u64::from(self.format.width());
        self.start.is_multiple_of(w)
            && u64::from(self.stride).is_multiple_of(w)
            && boundary.is_multiple_of(w)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Samples {
    pub field: Field,
    /// Byte offset, Q16 signed PCM gain, or signed binary32 scale in ppm.
    pub amount: i32,
}

impl Samples {
    pub fn validate(self) -> Result<()> {
        self.field.end()?;
        let (one, max) = match self.field.format {
            Format::Byte => (0, 255),
            fmt if fmt.is_float() => (1_000_000, 16_000_000),
            _ => (65536, 16 * 65536),
        };
        if self.amount == one || !(-max..=max).contains(&self.amount) {
            return Err("invalid sample transform amount");
        }
        Ok(())
    }

    pub fn apply(self, offset: u64, bytes: &mut [u8]) -> Result<()> {
        self.validate()?;
        let end = offset
            .checked_add(bytes.len() as u64)
            .ok_or("sample offset overflow")?;
        let f = self.field;
        if f.cover(offset, end)? != (offset, end) {
            return Err("incomplete sample in window");
        }
        let mut at = offset.max(f.start);
        let stop = end.min(f.end()?);
        let stride = u64::from(f.stride);
        while at < stop {
            let local = (at - f.start) % stride;
            let width = if f.stride == f.active {
                stop - at
            } else {
                u64::from(f.active).saturating_sub(local).min(stop - at)
            };
            if width > 0 {
                let i = (at - offset) as usize;
                self.span(&mut bytes[i..i + width as usize]);
            }
            if f.stride == f.active {
                break;
            }
            at += stride - local;
        }
        Ok(())
    }

    fn span(self, bytes: &mut [u8]) {
        let fmt = self.field.format;
        if fmt == Format::Byte {
            for x in bytes {
                *x = (i32::from(*x) + self.amount).clamp(0, 255) as u8;
            }
            return;
        }
        let bound = 1_i64 << (8 * fmt.width() - 1);
        for sample in bytes.chunks_exact_mut(fmt.width() as usize) {
            let raw = fmt.read(sample);
            let output = if fmt.is_float() {
                float_product(raw, self.amount)
            } else {
                let y = (fmt.signed(raw) * i64::from(self.amount) + 32768) >> 16;
                y.clamp(-bound, bound - 1) as u32
            };
            fmt.write(output, sample);
        }
    }
}

// Normalize an exact integer quotient to 24 significant bits. Mantissa
// times 16,000,000 fits in 48 bits. At the minimum exponent the quotient
// may be subnormal. Round only once, nearest with ties to even, then
// renormalize a carry. Preserve NaN payloads and infinities verbatim.
fn float_product(raw: u32, ppm: i32) -> u32 {
    let mut exponent = (raw >> 23) & 255;
    if exponent == 255 {
        return raw;
    }
    let sign = (raw & 0x8000_0000) ^ ((ppm as u32) & 0x8000_0000);
    let hidden = if exponent == 0 { 0 } else { 1 << 23 };
    let mantissa = (raw & 0x7f_ffff) | hidden;
    let mut num = u64::from(mantissa) * u64::from(ppm.unsigned_abs());
    if num == 0 {
        return sign;
    }
    let mut den = 1_000_000u64;
    exponent = exponent.max(1);
    while num < den << 23 && exponent > 1 {
        num <<= 1;
        exponent -= 1;
    }
    while num >= den << 24 {
        den <<= 1;
        exponent += 1;
    }
    let mut q = num / den;
    let twice = 2 * (num % den);
    if twice > den || (twice == den && q & 1 == 1) {
        q += 1;
    }
    if q == 1 << 24 {
        q >>= 1;
        exponent += 1;
    }
    if exponent >= 255 {
        return sign | 0x7f80_0000;
    }
    if q < 1 << 23 {
        exponent = 0;
    }
    sign | (exponent << 23) | ((q as u32) & 0x7f_ffff)
}

/// Infer a scalar from a *prefix* of two arrays. Clipped integer values
/// constrain a gain without identifying it. Fit the median of the remaining
/// ratios, then score actual integer output around the fitted value. This
/// is a model-selection hint only. The caller must collect corrections and
/// independently verify the complete target.
pub fn infer(field: Field, base: &[u8], target: &[u8]) -> Option<(Samples, usize)> {
    if base.len() != target.len() || base.len() > crate::sample_layout::LIMIT {
        return None;
    }
    let end = field.end().ok()?.min(base.len() as u64);
    if end <= field.start {
        return None;
    }
    let end = field.cover(end, end).ok()?.0 as usize;
    let (base, target) = (&base[..end], &target[..end]);
    let width = field.format.width() as usize;
    let mut estimates = Vec::new();
    for at in (field.start as usize..end).step_by(field.stride as usize) {
        let stop = end.min(at + field.active as usize);
        for i in (at..stop).step_by(width) {
            let x = field.format.read(&base[i..i + width]);
            let y = field.format.read(&target[i..i + width]);
            if let Some(a) = ratio(field.format, x, y) {
                estimates.push(a);
            }
        }
    }
    if estimates.len() < 8 {
        return None;
    }
    let mid = estimates.len() / 2;
    let median = *estimates.select_nth_unstable(mid).1;
    let misses = |buf: &[u8]| buf.iter().zip(target).filter(|(a, b)| a != b).count();
    let before = misses(base);
    let mut best = None;
    let mut score = before;
    let mut scratch = base.to_vec();
    for amount in [median, median - 1, median + 1, median - 2, median + 2] {
        let candidate = Samples { field, amount };
        scratch.copy_from_slice(base);
        if candidate.apply(0, &mut scratch).is_err() {
            continue;
        }
        let after = misses(&scratch);
        if after < score && after * 5 <= before * 2 && before - after > 32 {
            best = Some((candidate, before - after));
            score = after;
            if after == 0 {
                break;
            }
        }
    }
    best
}

fn ratio(fmt: Format, x: u32, y: u32) -> Option<i32> {
    if fmt == Format::Byte {
        return (y > 0 && y < 255).then_some(y as i32 - x as i32);
    }
    if fmt.is_float() {
        // Normal numbers carry an implicit leading one. The largest
        // left shift here is 24 on a 24-bit denominator, or 5 on
        // a 44-bit numerator. Neither needs host float conversion.
        let (ex, ey) = ((x >> 23) & 255, (y >> 23) & 255);
        if !(1..255).contains(&ex) || ey == 255 {
            return None;
        }
        if y & 0x7fff_ffff == 0 {
            return Some(0);
        }
        let d = ey as i32 - ex as i32;
        if ey == 0 || !(-24..=5).contains(&d) {
            return None;
        }
        let numerator = (u64::from((y & 0x7f_ffff) | 0x80_0000) * 1_000_000) << d.max(0);
        let den = u64::from((x & 0x7f_ffff) | 0x80_0000) << (-d).max(0);
        let q = ((numerator + den / 2) / den) as i32;
        return Some(if (x ^ y) >> 31 == 0 { q } else { -q });
    }
    let bound = 1_i64 << (8 * fmt.width() - 1);
    let (a, b) = (fmt.signed(x), fmt.signed(y));
    if a == 0 || b == -bound || b == bound - 1 {
        return None;
    }
    let guess = (b * 65536 * a.signum() + a.abs() / 2).div_euclid(a.abs());
    Some(guess.clamp(-16 * 65536, 16 * 65536) as i32)
}
