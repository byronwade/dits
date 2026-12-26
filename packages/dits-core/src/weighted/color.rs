//! A fixed-width weighted prediction table for three independent affine maps.
//!
//! Both L0 entries refer to the preceding hidden picture. The all-skip
//! display picture uses merge candidate zero and therefore only entry zero.
//! Choose *valid* parameters for entry one to balance the variable-length
//! signed codes in entry zero. No reserved syntax, private data or decoder
//! changes. See ADR 0011 for the syntax, assumptions and limitations.

use super::Result;

/// Each plane produces clip(floor((sample * gain + 64) / 128)
/// + offset * 2^(depth-8)). Order is Y, Cb, Cr. Offsets act at zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Channels {
    pub gain: [u8; 3],
    pub offset: [i8; 3],
}

impl Default for Channels {
    fn default() -> Self {
        Self {
            gain: [128; 3],
            offset: [0; 3],
        }
    }
}

pub const WIDTH: usize = 16;
pub type Word = [u8; WIDTH];

// Two remaining bits of ue(1), ue(7), se(0), flags 11/11.
// For plain luma offsets use se(-1), flags 11/01 to omit the
// explicit unity chroma entry and align the varying pair of codes.
const THREE: u128 = 0b10000100011111;
const ONE: u128 = 0x843d;

struct Bits(u128);

impl Bits {
    // se(n) has odd length 2*floor(log2(codeNum(n)+1))+1.
    fn signed(&mut self, n: i32) -> u32 {
        let value = 2 * n.unsigned_abs() + u32::from(n <= 0);
        let width = 2 * value.ilog2() + 1;
        self.0 = (self.0 << width) | u128::from(value);
        width
    }

    fn pad(&mut self, width: u32) {
        let n = if width == 1 {
            0
        } else {
            -(1 << ((width - 3) / 2))
        };
        let bits = self.signed(n);
        debug_assert_eq!(width, bits);
    }

    // Parsing a small prefix is sufficient. Re-encode below to validate
    // every remaining bit, including the unused entry and field boundary.
    fn read(&mut self) -> Result<i32> {
        let zeros = self.0.leading_zeros();
        if zeros > 9 {
            return Err("invalid HEVC color coefficient");
        }
        let width = 2 * zeros + 1;
        let code = (self.0 >> (128 - width)) as i32 - 1;
        self.0 <<= width;
        Ok(if code & 1 == 1 {
            (code + 1) / 2
        } else {
            -(code / 2)
        })
    }

    fn finish(self) -> Word {
        debug_assert_eq!(self.0.leading_zeros(), 2);
        // The two leading zero bits of the following ue(3).
        (self.0 << 2).to_be_bytes()
    }
}

impl Channels {
    pub fn lift(offset: i8) -> Self {
        Self {
            offset: [offset, 0, 0],
            ..Self::default()
        }
    }

    pub fn encode(self) -> Word {
        let [gy, gu, gv] = self.gain;
        let [y, u, v] = self.offset;
        if self == Self::lift(y) {
            let mut b = Bits(ONE);
            b.signed(0);
            let width = b.signed(i32::from(y));
            // The variable portion is 18 bits starting at bit 17.
            // The other 91 bits are legal, constant unused parameters.
            b.pad(18 - width);
            for length in [17, 17, 21, 17, 19] {
                b.pad(length);
            }
            return b.finish();
        }
        let mut b = Bits(THREE);
        let [a, c, e] = [gy, gu, gv].map(|g| i32::from(g) - 128);
        // HEVC rebiases chroma offsets by 128 - ((128 * gain) >> 7).
        // Precompensate, yielding [-256,254], within the syntax bounds.
        let fields = [a, i32::from(y), c, c + i32::from(u), e, e + i32::from(v)];
        let widths = fields.map(|value| b.signed(value));
        for (capacity, used) in [18, 18, 18, 20, 18, 20].into_iter().zip(widths) {
            b.pad(capacity - used);
        }
        b.finish()
    }

    pub fn decode(word: Word) -> Result<Self> {
        let value = u128::from_be_bytes(word);
        let out = if value >> 112 == ONE {
            let mut b = Bits(value << 16);
            b.read()?;
            Self::lift(i8::try_from(b.read()?).map_err(|_| "invalid luma offset")?)
        } else if value >> 114 == THREE {
            let mut b = Bits(value << 14);
            let mut result = Self::default();
            for i in 0..3 {
                let delta = b.read()?;
                let offset = b.read()? - if i == 0 { 0 } else { delta };
                result.gain[i] = u8::try_from(128 + delta).map_err(|_| "invalid color gain")?;
                result.offset[i] = i8::try_from(offset).map_err(|_| "invalid color offset")?;
            }
            result
        } else {
            return Err("unexpected HEVC color prefix");
        };
        if out.encode() != word {
            return Err("noncanonical HEVC color table");
        }
        Ok(out)
    }
}
