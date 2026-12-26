//! Conservative, bounded recognition of a few byte-addressable sample
//! layouts. Only the selected field goes into a recipe. Decoders and
//! container recognition are never needed for replay.

use crate::samples::{Field, Format};

type Result<T> = std::result::Result<T, &'static str>;
pub const LIMIT: usize = 256 << 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    Wave,
    Aiff,
    Stl,
    Ply,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub primary: Field,
    pub red: Option<Field>,
    /// All channels of one PCM sample instant, when present.
    pub audio_frame_bytes: Option<u64>,
}

impl Container {
    /// This is only a hint for inference. A headerless binary whose
    /// length matches a binary STL must still pass the full byte replay.
    pub fn guess(prefix: &[u8], size: u64) -> Option<Self> {
        if prefix.starts_with(b"RIFF") {
            Some(Self::Wave)
        } else if prefix.starts_with(b"FORM") {
            Some(Self::Aiff)
        } else if prefix.starts_with(b"ply\n") || prefix.starts_with(b"ply\r\n") {
            Some(Self::Ply)
        } else if size >= 134 && (size - 84).is_multiple_of(50) && stl(prefix, size).is_ok() {
            Some(Self::Stl)
        } else {
            None
        }
    }

    pub fn layout(self, prefix: &[u8], size: u64) -> Result<Layout> {
        let bytes = &prefix[..prefix.len().min(LIMIT)];
        let layout = match self {
            Self::Stl => stl(bytes, size)?,
            Self::Wave => sound(bytes, size, false)?,
            Self::Aiff => sound(bytes, size, true)?,
            Self::Ply => ply(bytes, size)?,
        };
        for field in [Some(layout.primary), layout.red].into_iter().flatten() {
            if field.end()? > size {
                return Err("sample field exceeds file");
            }
        }
        Ok(layout)
    }
}

fn get<const N: usize>(data: &[u8], at: usize) -> Result<[u8; N]> {
    data.get(at..)
        .and_then(|s| s.first_chunk())
        .copied()
        .ok_or("truncated or oversized header")
}

fn stl(prefix: &[u8], size: u64) -> Result<Layout> {
    let count = u64::from(u32::from_le_bytes(get(prefix, 80)?));
    if count == 0 || size != 84 + 50 * count {
        return Err("expected a binary STL triangle array");
    }
    // Normal and attribute bytes are left intact. Only vertex coordinates
    // participate in the scale.
    Ok(Layout {
        audio_frame_bytes: None,
        primary: Field {
            format: Format::F32Le,
            start: 96,
            count,
            stride: 50,
            active: 36,
        },
        red: None,
    })
}

fn linear(bits: u16, big: bool, float: bool) -> Result<Format> {
    Ok(match (bits, big, float) {
        (16, false, false) => Format::S16Le,
        (16, true, false) => Format::S16Be,
        (24, false, false) => Format::S24Le,
        (24, true, false) => Format::S24Be,
        (32, false, false) => Format::S32Le,
        (32, true, false) => Format::S32Be,
        (32, false, true) => Format::F32Le,
        _ => return Err("unsupported sample encoding"),
    })
}

fn wav_format(bytes: &[u8]) -> Result<(Format, u64, u64)> {
    let word = |at| get(bytes, at).map(u16::from_le_bytes);
    let tag = word(0)?;
    let channels = u64::from(word(2)?);
    let bits = word(14)?;
    let codec = match (tag, bytes.len()) {
        (1 | 3, 16) => tag,
        (1 | 3, 18) if word(16)? == 0 => tag,
        (0xfffe, 40)
            if word(16)? == 22
                && word(18)? == bits
                && bytes[26..] == [0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113] =>
        {
            word(24)?
        }
        _ => return Err("unsupported WAVE format"),
    };
    if !matches!(codec, 1 | 3) {
        return Err("expected linear WAVE samples");
    }
    let fmt = linear(bits, false, codec == 3)?;
    let width = channels * u64::from(fmt.width());
    let rate = u64::from(u32::from_le_bytes(get(bytes, 4)?));
    if rate == 0
        || width == 0
        || u64::from(word(12)?) != width
        || u64::from(u32::from_le_bytes(get(bytes, 8)?)) != rate * width
    {
        return Err("invalid WAV sample rate or block alignment");
    }
    Ok((fmt, width, 0))
}

fn aiff_format(bytes: &[u8]) -> Result<(Format, u64, u64)> {
    if bytes.len() != 18 {
        return Err("expected uncompressed AIFF COMM chunk");
    }
    let channels = u64::from(u16::from_be_bytes(get(bytes, 0)?));
    let frames = u64::from(u32::from_be_bytes(get(bytes, 2)?));
    let fmt = linear(u16::from_be_bytes(get(bytes, 6)?), true, false)?;
    if frames == 0 || channels == 0 {
        return Err("empty AIFF");
    }
    Ok((fmt, channels * u64::from(fmt.width()), frames))
}

fn sound(bytes: &[u8], size: u64, big: bool) -> Result<Layout> {
    let val = |at| {
        get(bytes, at).map(|b| {
            u64::from(if big {
                u32::from_be_bytes(b)
            } else {
                u32::from_le_bytes(b)
            })
        })
    };
    let (magic, form, fmt, body) = if big {
        (b"FORM", b"AIFF", b"COMM", b"SSND")
    } else {
        (b"RIFF", b"WAVE", b"fmt ", b"data")
    };
    if &get::<4>(bytes, 0)? != magic || &get::<4>(bytes, 8)? != form || val(4)? + 8 != size {
        return Err("inconsistent audio container");
    }
    let mut at = 12usize;
    let mut header = None;
    while at < bytes.len() {
        let id = &get::<4>(bytes, at)?;
        let len = val(at + 4)?;
        at += 8;
        let next = at as u64 + len + (len & 1);
        if next > size {
            return Err("audio chunk past EOF");
        }
        if id == body {
            let (format, width, frames) = header.ok_or("missing audio format")?;
            if next != size {
                return Err("expected one final audio payload");
            }
            let skip = if big {
                if len < 8 || val(at + 4)? != 0 {
                    return Err("unsupported AIFF alignment");
                }
                8 + val(at)?
            } else {
                0
            };
            let n = len.checked_sub(skip).ok_or("invalid audio offset")?;
            if !n.is_multiple_of(width) || (big && n / width != frames) {
                return Err("incomplete audio frames");
            }
            return Ok(Layout {
                audio_frame_bytes: Some(width),
                primary: Field::packed(format, at as u64 + skip, n)?,
                red: None,
            });
        }
        if next > bytes.len() as u64 {
            return Err("audio header exceeds prefix");
        }
        if id == fmt {
            if header.is_some() {
                return Err("duplicate audio format");
            }
            let part = &bytes[at..at + len as usize];
            header = Some(if big {
                aiff_format(part)?
            } else {
                wav_format(part)?
            });
        }
        at = next as usize;
    }
    Err("missing audio data")
}

fn ply(prefix: &[u8], size: u64) -> Result<Layout> {
    let mut at = 0;
    let mut start = None;
    let mut fmt = None;
    let mut count = None;
    let mut stride = 0u32;
    let mut red = None;
    let mut after = false;
    let mut coords = 0;
    let mut names = std::collections::BTreeSet::new();
    for (i, raw) in prefix.split_inclusive(|&b| b == b'\n').enumerate() {
        at += raw.len();
        if i > 4096 || raw.len() > 4096 || !raw.ends_with(b"\n") || !raw.is_ascii() {
            return Err("invalid binary PLY header");
        }
        let line = std::str::from_utf8(raw).map_err(|_| "invalid PLY text")?;
        let words = line.split_ascii_whitespace().collect::<Vec<_>>();
        match words.as_slice() {
            ["ply"] if i == 0 => {}
            ["format", endian, "1.0"] if i == 1 => {
                fmt = Some(match *endian {
                    "binary_little_endian" => Format::F32Le,
                    "binary_big_endian" => Format::F32Be,
                    _ => return Err("expected binary PLY"),
                });
            }
            _ if i < 2 => return Err("invalid PLY signature"),
            ["comment" | "obj_info", ..] => {}
            ["element", "vertex", n] if count.is_none() => {
                count = Some(n.parse::<u64>().map_err(|_| "invalid vertex count")?);
            }
            ["element", other, _] if count.is_some() && *other != "vertex" => after = true,
            ["property", ..] if after => {}
            ["property", ty, name] if count.is_some() => {
                if !names.insert(*name) {
                    return Err("duplicate PLY property");
                }
                if coords < 3 {
                    if !matches!(*ty, "float" | "float32") || *name != ["x", "y", "z"][coords] {
                        return Err("expected float x y z first");
                    }
                    coords += 1;
                }
                if *name == "red" && matches!(*ty, "uchar" | "uint8") {
                    red = Some(stride);
                }
                stride += match *ty {
                    "char" | "uchar" | "int8" | "uint8" => 1,
                    "short" | "ushort" | "int16" | "uint16" => 2,
                    "int" | "uint" | "int32" | "uint32" | "float" | "float32" => 4,
                    "double" | "float64" => 8,
                    _ => return Err("unsupported vertex property"),
                };
            }
            ["end_header"] => {
                start = Some(at as u64);
                break;
            }
            _ => return Err("unsupported PLY layout"),
        }
    }
    let start = start.ok_or("missing PLY header terminator")?;
    let count = count.ok_or("missing PLY vertices")?;
    let format = fmt.ok_or("missing PLY format")?;
    if coords != 3 || start > size || count > (size - start) / u64::from(stride) {
        return Err("invalid PLY vertex area");
    }
    Ok(Layout {
        audio_frame_bytes: None,
        primary: Field {
            format,
            start,
            count,
            stride,
            active: 12,
        },
        red: red.map(|i| Field {
            format: Format::Byte,
            start: start + u64::from(i),
            count,
            stride,
            active: 1,
        }),
    })
}
