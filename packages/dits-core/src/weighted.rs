//! Authoring checks for the prepared HEVC experiment.
//!
//! The compressed source has even picture order counts. A disposable
//! P picture at each odd count displays the preceding source, using the
//! existing HEVC weighted-prediction syntax. Only this profile is accepted.
//! This checks placement, not CABAC semantics. Use a trusted prepared file.
//! Replay stores the literal controls, so it never invokes a codec.

pub mod author;
pub mod color;

type Result<T> = std::result::Result<T, &'static str>;

pub const IDENTITY: [u8; 3] = [0x10, 0x27, 0xfc];
pub const GOP: u32 = 12;
pub const WITHIN: u32 = 9;

#[derive(Default)]
struct Bits {
    length: u32,
    bits: u64,
}

impl Bits {
    fn push(&mut self, n: u32, value: u64) {
        self.length += n;
        self.bits = (self.bits << n) | value;
    }
    fn unsigned(&mut self, x: u32) {
        let n = x + 1;
        self.push(2 * n.ilog2() + 1, u64::from(n))
    }
    fn signed(&mut self, x: i32) {
        self.unsigned(x.unsigned_abs() * 2 - u32::from(x > 0))
    }
}

/// Minimize bytes changed from neutral, then the unsigned bit pattern.
/// Both chroma weights are unity. When explicitly present the four
/// signed zero coefficients add four bits to the description.
pub fn control(lift: i8) -> [u8; 3] {
    let mut best = None;
    for d in 0..8 {
        for c in 0..8 {
            for flag in [false, true] {
                let mut b = Bits::default();
                b.unsigned(d);
                b.signed(c - d as i32);
                b.push(2, 2 + u64::from(flag));
                b.signed(0);
                b.signed(i32::from(lift));
                if flag {
                    b.push(4, 15)
                }
                if b.length == 22 {
                    // Append two leading zero bits of ue(3), which is
                    // the next field in every supported P slice.
                    let [_, x, y, z] = ((b.bits as u32) << 2).to_be_bytes();
                    let word = [x, y, z];
                    let cost = word.iter().zip(IDENTITY).filter(|(a, b)| **a != *b).count();
                    let pair = (cost, word);
                    if best.is_none_or(|old| pair < old) {
                        best = Some(pair)
                    }
                }
            }
        }
    }
    best.expect("every signed byte has a 22-bit representation")
        .1
}

pub fn palette() -> [[u8; 3]; 256] {
    std::array::from_fn(|i| control((i as i16 - 128) as i8))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile {
    pub depth: u8,
    pub bypass: bool,
    /// Research profile with four independent IDR slices and row offsets.
    pub wavefront: bool,
}

pub const BYPASS_PPS: [u8; 6] = [0x44, 0x01, 0xd1, 0x71, 0xa9, 0x12];

/// One configuration record with a single set of parameter NALs,
/// four-byte sample lengths, and the prepared x265 PPS.
pub fn configuration(mut data: &[u8]) -> Result<Profile> {
    let header = data.first_chunk::<23>().ok_or("short hvcC")?;
    let depth = match (header[1], header[16], header[17], header[18]) {
        (1, 0xfd, 0xf8, 0xf8) => 8,
        (2, 0xfd, 0xfa, 0xfa) => 10,
        _ => return Err("expected prepared Main or Main 10 4:2:0"),
    };
    if header[0] != 1 || header[21] != 15 || header[22] != 3 {
        return Err("unsupported HEVC configuration");
    }
    let mut bypass = false;
    let mut wavefront = false;
    data = &data[23..];
    for kind in 32u8..=34 {
        let &[tag, hi, lo, a, b] = data.first_chunk::<5>().ok_or("short parameter array")?;
        if tag != 128 + kind || [hi, lo] != [0, 1] {
            return Err("unexpected parameter array");
        }
        let n = u16::from_be_bytes([a, b]) as usize;
        let nal = data[5..].get(..n).ok_or("truncated parameter set")?;
        if nal.get(..2) != Some(&[2 * kind, 1]) {
            return Err("invalid HEVC parameter header");
        }
        if kind == 34 {
            wavefront = depth == 8 && nal == b"\x44\x01\xd1\x71\xaa\x12";
            bypass = nal == BYPASS_PPS || wavefront;
            if !bypass && nal != b"\x44\x01\xd1\x71\xa1\x12" {
                return Err("expected the prepared x265 parameter sets");
            }
        }
        data = &data[5 + n..];
    }
    if !data.is_empty() {
        return Err("trailing HEVC configuration");
    }
    Ok(Profile {
        depth,
        bypass,
        wavefront,
    })
}

fn nal(data: &[u8], size: u32) -> Result<()> {
    if size < 14 || data.len() < 14 || data[..4] != (size - 4).to_be_bytes() {
        return Err("unexpected HEVC sample length");
    }
    Ok(())
}

/// Validate the hidden-picture header and the 12-picture GOP cadence.
pub fn hidden(data: &[u8], size: u32, frame: u32) -> Result<()> {
    nal(data, size)?;
    let t = (frame % GOP) as u8;
    let valid = if t == 0 {
        data[4..7] == [0x28, 0x01, 0xac]
    } else {
        data[4..9] == [2, 1, 0xd0, 4 * t, 0x55]
    };
    if !valid {
        return Err("unexpected source picture");
    }
    Ok(())
}

/// The low bit belongs to num_ref_idx_l0_active_minus1.
pub fn has_color(data: &[u8]) -> Result<bool> {
    match data.get(8) {
        Some(0x5e) => Ok(true),
        Some(0x5f) => Ok(false),
        _ => Err("unexpected prediction list header"),
    }
}

/// Verify the entire display template, except the picture index and
/// control, against the first disposable picture. Return the old word.
pub fn display<'a>(
    profile: Profile,
    color: bool,
    data: &'a [u8],
    frame: u32,
    template: Option<&[u8]>,
) -> Result<&'a [u8]> {
    nal(
        data,
        u32::try_from(data.len()).map_err(|_| "display sample too large")?,
    )?;
    let t = (frame % GOP) as u8;
    let suffix = if profile.bypass {
        [0x80, 0xb7]
    } else {
        [0x81, 0x1c]
    };
    let end = WITHIN as usize + if color { color::WIDTH } else { 3 };
    if color != has_color(data)?
        || (color && !profile.bypass)
        || data[4..8] != [0, 1, 0xd4, 4 * t + 2]
        || data.len() <= end + 2
        || if profile.wavefront {
            // No loop-filter-across-slices flag. Followed by the
            // Exp-Golomb row count, then fixed WPP entry offsets.
            color || frame != 0 || data[end] != 0x80 || data[end + 1] & 0xfc != 0xb4
        } else {
            data[end..end + 2] != suffix
        }
    {
        return Err("unexpected display picture");
    }
    if let Some(first) = template {
        if first.len() != data.len() || first[end + 2..] != data[end + 2..] {
            return Err("display entropy bytes differ from prepared template");
        }
    }
    Ok(&data[WITHIN as usize..end])
}
