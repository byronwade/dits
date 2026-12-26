//! Set the mandatory output gain of the first Ogg Opus logical stream.
//! RFC 7845 §§5.1 and 6, RFC 3533 §6. This explicitly checks a single
//! identification page. It is not a packet or audio-stream validator.

use crate::recipe::Patch;

type Result<T> = std::result::Result<T, &'static str>;

const PACKET: usize = 28;
const GAIN: usize = PACKET + 16;
pub const MAX_HEADER: usize = PACKET + 21 + 8;

#[derive(Debug, Clone)]
pub struct Gain {
    pub page_bytes: usize,
    pub serial: u32,
    pub channels: u8,
    pub before: i16,
    pub after: i16,
    pub patches: Vec<Patch>,
    pub changed: usize,
}

/// Decimal dB, in signed units of 1/256 dB. No floating-point conversion.
/// Round halves away from zero. Reject requests outside the field range
/// rather than silently saturating them.
pub fn parse_db(value: &str) -> Result<i16> {
    const BAD: &str = "expected a signed decimal dB value with at most eight decimal places";
    let sign = if value.starts_with('-') { -1 } else { 1 };
    let digits = value.strip_prefix(['-', '+']).unwrap_or(value);
    let (whole, fraction) = match digits.split_once('.') {
        Some((a, b)) if !b.is_empty() => (a, b),
        Some(_) => return Err(BAD),
        None => (digits, ""),
    };
    if whole.is_empty()
        || whole.len() > 3
        || fraction.len() > 8
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err(BAD);
    }
    let den = 10i64.pow(fraction.len() as u32);
    let value = whole.parse::<i64>().map_err(|_| BAD)? * den + fraction.parse::<i64>().unwrap_or(0);
    let signed = sign * value * 256;
    if signed < i64::from(i16::MIN) * den || signed > i64::from(i16::MAX) * den {
        return Err("Opus output gain outside -128 to +127.99609375 dB");
    }
    Ok((sign * ((value * 256 + den / 2) / den)) as i16)
}

fn crc(page: &[u8]) -> [u8; 4] {
    // Ogg's direct, non-reflected CRC-32 with both initial and final
    // XOR zero and the checksum field cleared.
    let mut r = 0u32;
    for (i, &b) in page.iter().enumerate() {
        if !(22..26).contains(&i) {
            r ^= u32::from(b) << 24;
        }
        for _ in 0..8 {
            r = if r & 0x8000_0000 != 0 {
                (r << 1) ^ 0x04c1_1db7
            } else {
                r << 1
            };
        }
    }
    r.to_le_bytes()
}

fn mapping(packet: &[u8]) -> Result<()> {
    match (packet[18], packet[9]) {
        (0, 1 | 2) if packet.len() == 19 => Ok(()),
        (1, channels @ 1..=8) if packet.len() == 21 + usize::from(channels) => {
            // RFC 7845 §5.1.1.2, Vorbis channel order.
            let expected: &[u8] = match channels {
                1 => &[1, 0, 0],
                2 => &[1, 1, 0, 1],
                3 => &[2, 1, 0, 2, 1],
                4 => &[2, 2, 0, 1, 2, 3],
                5 => &[3, 2, 0, 4, 1, 2, 3],
                6 => &[4, 2, 0, 4, 1, 2, 3, 5],
                7 => &[4, 3, 0, 4, 1, 2, 3, 5, 6],
                _ => &[5, 3, 0, 6, 1, 2, 3, 4, 5, 7],
            };
            if packet[19..] != *expected {
                return Err("unsupported Opus channel map");
            }
            Ok(())
        }
        _ => Err("expected Opus channel mapping family 0 or standard family 1"),
    }
}

pub fn gain(prefix: &[u8], db: i16, relative: bool) -> Result<Gain> {
    if prefix.len() < PACKET + 19
        || &prefix[..4] != b"OggS"
        || prefix[4..6] != [0, 2]
        || prefix[6..14] != [0; 8]
        || prefix[18..22] != [0; 4]
        || prefix[26] != 1
    {
        return Err("expected the first Opus identification page");
    }
    let page_bytes = PACKET + usize::from(prefix[27]);
    if !(PACKET + 19..=MAX_HEADER).contains(&page_bytes) || prefix.len() < page_bytes {
        return Err("incomplete or unsupported Opus identification page");
    }
    let original = &prefix[..page_bytes];
    let packet = &original[PACKET..];
    if !packet.starts_with(b"OpusHead\x01") || original[22..26] != crc(original) {
        return Err("missing version 1 OpusHead or incorrect Ogg page checksum");
    }
    mapping(packet)?;
    let before = i16::from_le_bytes([original[GAIN], original[GAIN + 1]]);
    let after = if relative {
        before
            .checked_add(db)
            .ok_or("relative Opus gain overflows its Q8 field")?
    } else {
        db
    };
    if before == after {
        return Err("output gain is unchanged");
    }
    let mut edited = original.to_vec();
    edited[GAIN..GAIN + 2].copy_from_slice(&after.to_le_bytes());
    let sum = crc(&edited);
    edited[22..26].copy_from_slice(&sum);
    let changed = original.iter().zip(&edited).filter(|(a, b)| a != b).count();
    let patches = [22..26, GAIN..GAIN + 2]
        .into_iter()
        .filter(|r| original[r.clone()] != edited[r.clone()])
        .map(|r| Patch {
            at: r.start as u64,
            remove: r.len() as u64,
            data: edited[r].to_vec(),
        })
        .collect();
    Ok(Gain {
        page_bytes,
        serial: u32::from_le_bytes(original[14..18].try_into().unwrap()),
        channels: packet[9],
        before,
        after,
        patches,
        changed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_ffmpeg_vectors_and_signed_output_gain() {
        let original = hex::decode("4f6767530002000000000000000000000000000000001cd5c5f701134f707573486561640102380180bb0000000000").unwrap();
        let plus3 = hex::decode("4f676753000200000000000000000000000000000000cf8a2e8501134f707573486561640102380180bb0000000300").unwrap();
        for (source, want, delta) in [(&original, &plus3, 768), (&plus3, &original, -768)] {
            let edit = gain(source, delta, true).unwrap();
            assert_eq!(edit.changed, 5);
            assert_eq!(edit.page_bytes, 47);
            let mut actual = source.clone();
            for patch in edit.patches {
                let i = patch.at as usize;
                actual[i..i + patch.data.len()].copy_from_slice(&patch.data);
            }
            assert_eq!(&actual, want);
        }
        for i in 0..original.len() {
            assert!(gain(&original[..i], -1, false).is_err());
            let mut changed = original.clone();
            changed[i] ^= 1;
            assert!(gain(&changed, 1, true).is_err());
        }
        assert!(gain(&original, 0, false).is_err());
        assert!(gain(&plus3, i16::MAX, true).is_err());
        assert_eq!(gain(&plus3, i16::MIN, false).unwrap().after, i16::MIN);
        assert_eq!(gain(&plus3, i16::MAX, false).unwrap().after, i16::MAX);
        for (i, b) in [(37, 3), (46, 1), (36, 2), (5, 3), (6, 1), (26, 2), (27, 18)] {
            let mut bad = original.clone();
            bad[i] = b;
            let sum = crc(&bad);
            bad[22..26].copy_from_slice(&sum);
            assert!(gain(&bad, 2, false).is_err());
        }
    }

    #[test]
    fn every_gain_decodes_from_exact_decimal_and_rejects_overflow() {
        for n in i16::MIN..=i16::MAX {
            let exact = format!("{:.8}", f64::from(n) / 256.);
            assert_eq!(parse_db(&exact).unwrap(), n);
        }
        for (s, n) in [
            ("+3", 768),
            ("-1.5", -384),
            ("-0.00195313", -1),
            ("0.00195312", 0),
            ("0.1", 26),
        ] {
            assert_eq!(parse_db(s).unwrap(), n);
        }
        for text in [
            "",
            "127.99609376",
            "-128.00000001",
            "128",
            "1.",
            "+",
            "-.1",
            "--1",
            "1e3",
            "0.000000000",
            "inf",
            "3.1.0",
        ] {
            assert!(parse_db(text).is_err());
        }
    }
}
