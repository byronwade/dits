//! Replace a short prefix of MSB-first, FF/00 escaped bits. Every
//! following bit is an exact copy, even if the new bytes align differently.
//! This is a bounded bit operation. Replay needs no media parser.

pub const MAX_BUFFER: u32 = 64 << 20;
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prefix {
    pub at: u64,
    pub input: u32,
    pub output: u32,
    /// Prefix to discard, excluding escape bytes.
    pub skip: u8,
    /// Trailing one bits to discard before re-padding.
    pub pad: u8,
    /// New prefix in the low 'width' bits of 'value'.
    pub width: u8,
    pub value: u32,
}

impl Prefix {
    pub fn validate(&self, size: u64) -> Result<()> {
        if !(1..=MAX_BUFFER).contains(&self.input)
            || !(1..=MAX_BUFFER).contains(&self.output)
            || self
                .at
                .checked_add(u64::from(self.input))
                .is_none_or(|end| end > size)
            || !(1..=32).contains(&self.skip)
            || !(1..=32).contains(&self.width)
            || self.pad > 7
            || u32::from(self.skip) + u32::from(self.pad) > self.input * 8
            || (u64::from(self.value) >> self.width) != 0
        {
            return Err("invalid escaped prefix");
        }
        Ok(())
    }

    /// Plan against a specific run. The decoder also verifies its length
    /// so a different input cannot silently move the following bytes.
    pub fn plan(
        at: u64,
        bytes: &[u8],
        skip: u8,
        pad: u8,
        width: u8,
        value: u32,
    ) -> Result<(Self, Vec<u8>)> {
        let mut spec = Self {
            at,
            input: u32::try_from(bytes.len()).map_err(|_| "oversized escaped input")?,
            output: MAX_BUFFER,
            skip,
            pad,
            width,
            value,
        };
        let data = spec.render(bytes)?;
        spec.output = data.len() as u32;
        Ok((spec, data))
    }

    pub fn replay(&self, bytes: &[u8]) -> Result<Vec<u8>> {
        let data = self.render(bytes)?;
        if data.len() != self.output as usize {
            return Err("escaped output length mismatch");
        }
        Ok(data)
    }

    fn render(&self, bytes: &[u8]) -> Result<Vec<u8>> {
        self.validate(crate::recipe::MAX_LOGICAL)?;
        if bytes.len() != self.input as usize {
            return Err("escaped input length mismatch");
        }
        let limit = self.output as usize;
        let mut data = Vec::with_capacity(limit.min(bytes.len()));
        let mut emit = |byte: u8| -> Result<()> {
            if data.len() + 1 + usize::from(byte == 0xff) > limit {
                return Err("escaped output limit exceeded");
            }
            data.push(byte);
            if byte == 0xff {
                data.push(0);
            }
            Ok(())
        };
        let mut pending = u64::from(self.value);
        let mut used = self.width;
        let mut skip = self.skip;
        let mut at = 0;
        while at < bytes.len() {
            let b = bytes[at];
            at += 1;
            if b == 0xff {
                if bytes.get(at) != Some(&0) {
                    return Err("missing FF escape");
                }
                at += 1;
            }
            let pad = if at == bytes.len() { self.pad } else { 0 };
            let mask = (1u8 << pad) - 1;
            if b & mask != mask {
                return Err("invalid trailing one bits");
            }
            let n = (8 - pad).saturating_sub(skip);
            skip = skip.saturating_sub(8 - pad);
            pending = (pending << n) | (u64::from(b >> pad) & ((1 << n) - 1));
            used += n;
            while used >= 8 {
                used -= 8;
                emit((pending >> used) as u8)?;
            }
        }
        if skip != 0 {
            return Err("escaped input too short");
        }
        if used != 0 {
            let fill = 8 - used;
            emit(((pending << fill) as u8) | ((1u8 << fill) - 1))?;
        }
        Ok(data)
    }
}
