//! Bounded header readers for a few uncompressed pixel formats. Recognition
//! is optional. Replay only needs the explicit record or row coordinates.

use crate::{
    lighting::{Frame, Key, Lighting},
    recipe::{Transform, MAX_LOGICAL},
    samples::{Field, Format, Samples},
    strided::Strided,
};

type Result<T> = std::result::Result<T, &'static str>;
pub const LIMIT: usize = 16 * 1024;
pub const MARKER: &[u8; 6] = b"FRAME\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Y4m,
    Bmp,
    Ppm,
    Pgm,
}

impl Container {
    pub fn guess(prefix: &[u8]) -> Option<Self> {
        if prefix.starts_with(b"YUV4MPEG2 ") {
            Some(Self::Y4m)
        } else if prefix.starts_with(b"BM") {
            Some(Self::Bmp)
        } else if prefix.starts_with(b"P6") {
            Some(Self::Ppm)
        } else if prefix.starts_with(b"P5") {
            Some(Self::Pgm)
        } else {
            None
        }
    }

    /// Only fixed-size Y4M frame markers are supported. Applications
    /// authoring a new grade must also check each affected marker.
    pub fn parse(self, prefix: &[u8], size: u64) -> Result<Layout> {
        let header = &prefix[..prefix.len().min(LIMIT)];
        if size > MAX_LOGICAL || size < header.len() as u64 || Self::guess(header) != Some(self) {
            return Err("invalid pixel container or length");
        }
        match self {
            Self::Y4m => y4m(header, size),
            Self::Bmp => bmp(header, size),
            Self::Ppm | Self::Pgm => pnm(header, size, self == Self::Ppm),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Layout {
    frame: Frame,
    start: u64,
    row: u32,
    stride: u64,
    count: u64,
    inverted: bool,
    markers: bool,
}

impl Layout {
    pub(crate) fn stored_rows(self) -> (u64, u64) {
        (self.start, u64::from(self.row))
    }

    pub fn frame(self) -> Frame {
        self.frame
    }
    pub fn count(self) -> u64 {
        self.count
    }
    pub fn marker(self, index: u64) -> Option<u64> {
        (self.markers && index < self.count)
            .then(|| self.start - MARKER.len() as u64 + index * self.stride)
    }

    /// A full-frame constant 8-bit change is also expressible as a
    /// contiguous byte field. Use the smaller program where possible.
    pub fn byte_field(self) -> Option<Field> {
        if self.frame.bits() != 8 {
            return None;
        }
        let [w, h] = self.frame.dimensions();
        let (stride, active, count) = if self.frame.code() == 2 {
            // BGRA. Preserve the fourth byte, even when it is reserved.
            (4, 3, u64::from(w) * u64::from(h))
        } else if self.count == 1 {
            (
                self.row,
                u32::try_from(self.frame.row_bytes()).ok()?,
                u64::from(h),
            )
        } else {
            (
                u32::try_from(self.stride).ok()?,
                u32::try_from(self.frame.row_bytes() * u64::from(h)).ok()?,
                self.count,
            )
        };
        Some(Field {
            format: Format::Byte,
            start: self.start,
            count,
            stride,
            active,
        })
    }

    pub fn grade(self, rect: [u32; 4], keys: Vec<Key>) -> Result<Transform> {
        let mut light = Lighting::new(self.frame, rect, keys)?;
        if light.keys().last().is_none_or(|k| k.frame >= self.count) {
            return Err("key beyond the final frame");
        }
        let [w, h] = self.frame.dimensions();
        if let Some(field) = self.byte_field() {
            let keys = light.keys();
            let amount = keys[0].corners[0];
            if keys[0].frame == 0
                && keys[keys.len() - 1].frame == self.count - 1
                && rect == [0, 0, w, h]
                && keys.iter().all(|key| key.corners == [amount; 4])
            {
                return Ok(Transform::Samples(Samples { field, amount }));
            }
        }
        if self.inverted {
            let keys = light
                .keys()
                .iter()
                .copied()
                .map(|mut key| {
                    key.corners.rotate_left(2);
                    key
                })
                .collect();
            let [x, y, width, height] = rect;
            light = Lighting::new(self.frame, [x, h - y - height, width, height], keys)?;
        }
        Ok(Transform::Strided(Strided::new(
            light,
            self.start,
            self.row,
            self.stride,
        )?))
    }
}

fn number(bytes: &[u8]) -> Result<u32> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return Err("expected decimal dimension");
    }
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or("invalid pixel dimension")
}

fn y4m(prefix: &[u8], size: u64) -> Result<Layout> {
    let end = prefix
        .iter()
        .position(|&v| v == b'\n')
        .ok_or("missing Y4M header")?;
    let line = &prefix[..end];
    if !line.iter().all(|v| matches!(*v, 32..=126)) {
        return Err("non-ASCII Y4M token");
    }
    let (mut w, mut h, mut color) = (None, None, None);
    for part in line.split(|&v| v == b' ').skip(1).filter(|s| !s.is_empty()) {
        match part[0] {
            b'W' if w.is_none() => w = Some(number(&part[1..])?),
            b'H' if h.is_none() => h = Some(number(&part[1..])?),
            b'C' if color.is_none() => color = Some(&part[1..]),
            b'I' if matches!(part, b"Ip" | b"I?") => (),
            b'A' | b'F' | b'X' => (),
            _ => return Err("unsupported, duplicate or interlaced Y4M header"),
        }
    }
    let name = match color.unwrap_or(b"420jpeg") {
        b"mono" => "gray8",
        b"mono16" => "gray16le",
        b"420" | b"420jpeg" | b"420mpeg2" | b"420paldv" => "yuv420p",
        b"422" => "yuv422p",
        b"444" => "yuv444p",
        b"420p10" => "yuv420p10le",
        b"422p10" => "yuv422p10le",
        b"444p10" => "yuv444p10le",
        b"420p12" => "yuv420p12le",
        b"422p12" => "yuv422p12le",
        b"444p12" => "yuv444p12le",
        b"420p16" => "yuv420p16le",
        b"422p16" => "yuv422p16le",
        b"444p16" => "yuv444p16le",
        _ => return Err("unsupported Y4M colorspace"),
    };
    let frame = Frame::new(
        name,
        w.ok_or("missing Y4M width")?,
        h.ok_or("missing Y4M height")?,
    )?;
    let head = end + 1;
    let start = head + MARKER.len();
    let stride = frame.bytes() + MARKER.len() as u64;
    let body = size - head as u64;
    if prefix.get(head..start) != Some(MARKER.as_slice())
        || body == 0
        || !body.is_multiple_of(stride)
    {
        return Err("expected complete Y4M frames, no frame tags");
    }
    Ok(Layout {
        frame,
        start: start as u64,
        row: frame.row_bytes() as u32,
        stride,
        count: body / stride,
        inverted: false,
        markers: true,
    })
}

fn bmp(prefix: &[u8], size: u64) -> Result<Layout> {
    if prefix.len() < 54 {
        return Err("short bitmap header");
    }
    let read =
        |i: usize| u32::from_le_bytes([prefix[i], prefix[i + 1], prefix[i + 2], prefix[i + 3]]);
    let first = u64::from(read(10));
    let dib = read(14);
    if u64::from(read(2)) != size
        || !matches!(dib, 40 | 52 | 56 | 108 | 124)
        || first < 14 + u64::from(dib)
        || prefix[26..28] != [1, 0]
        || read(30) != 0
    {
        return Err("expected uncompressed Windows BMP");
    }
    let bits = u16::from_le_bytes([prefix[28], prefix[29]]);
    let name = match bits {
        24 => "rgb24",
        32 => "rgba",
        _ => return Err("expected 24 or 32-bit bitmap"),
    };
    let signed_h = read(22) as i32;
    let frame = Frame::new(name, read(18), signed_h.unsigned_abs())?;
    let row = frame.row_bytes().next_multiple_of(4);
    let stride = row * u64::from(signed_h.unsigned_abs());
    if first + stride > size || (read(34) != 0 && u64::from(read(34)) != stride) {
        return Err("incorrect bitmap pixel length");
    }
    Ok(Layout {
        frame,
        start: first,
        row: row as u32,
        stride,
        count: 1,
        inverted: signed_h > 0,
        markers: false,
    })
}

fn pnm(prefix: &[u8], size: u64, rgb: bool) -> Result<Layout> {
    // Do not skip whitespace after the single required separator. Any
    // subsequent byte, including '#', can already be a sample.
    let mut pos = 2;
    let mut token = || {
        if !prefix.get(pos).is_some_and(u8::is_ascii_whitespace) {
            return Err("missing PNM separator");
        }
        loop {
            while prefix.get(pos).is_some_and(u8::is_ascii_whitespace) {
                pos += 1
            }
            if prefix.get(pos) != Some(&b'#') {
                break;
            }
            pos += prefix[pos..]
                .iter()
                .position(|&b| b == b'\n')
                .ok_or("unfinished PNM comment")?;
        }
        let start = pos;
        while prefix.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1
        }
        number(&prefix[start..pos])
    };
    let frame = Frame::new(if rgb { "rgb24" } else { "gray8" }, token()?, token()?)?;
    if token()? != 255 || !prefix.get(pos).is_some_and(u8::is_ascii_whitespace) {
        return Err("expected 8-bit binary PGM or PPM");
    }
    let start = pos as u64 + 1;
    if start + frame.bytes() != size {
        return Err("PNM length mismatch or multiple images");
    }
    Ok(Layout {
        frame,
        start,
        row: frame.row_bytes() as u32,
        stride: frame.bytes(),
        count: 1,
        inverted: false,
        markers: false,
    })
}
