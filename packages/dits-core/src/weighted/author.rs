//! One controlled x265 lossless configuration. Validate the input syntax
//! and rewrite picture headers, keeping every entropy-coded byte intact.
//! Never called during playback, checkout, import, sync, or ordinary add.

use super::{color::Channels, Result, BYPASS_PPS, GOP};

/// Enable pic_output_flag. PPS 0, transquant bypass, one active
/// reference, no slice segments, no SAO or entropy synchronization.
pub fn output_flags(pps: &[u8]) -> Result<[u8; 6]> {
    if pps != b"\x44\x01\xc1\x71\xa9\x12" {
        return Err("unsupported x265 PPS");
    }
    Ok(BYPASS_PPS)
}

/// A flat, unchanged second picture supplies the all-skip payload.
/// Only the fixed profile's exact P-slice header is accepted. An external
/// decoder must also verify neutral and shifted frames before publication.
pub struct Display<'a> {
    payload: &'a [u8],
}

impl<'a> Display<'a> {
    pub fn from_blank(nal: &'a [u8]) -> Result<Self> {
        let payload = nal
            .strip_prefix(b"\x02\x01\xd0\x04\xb8\x43\x08\x0b\x70")
            .ok_or("unexpected x265 skip template")?;
        if payload.is_empty() || payload.len() > 65522 {
            return Err("unsupported skip payload size");
        }
        Ok(Self { payload })
    }

    /// A second entry in L0 balances variable-length codes. Every skip
    /// uses the first entry. The source stream is unchanged by this choice.
    pub fn color_frame(&self, index: u32, channels: Channels) -> Result<Vec<u8>> {
        if self.payload.len() > 65509 {
            return Err("color skip payload too large");
        }
        let mut data = Vec::with_capacity(23 + self.payload.len());
        data.extend([0, 1, 0xd4, 4 * (index % GOP) as u8 + 2, 0x5e]);
        data.extend(channels.encode());
        data.extend([0x80, 0xb7]);
        data.extend(self.payload);
        Ok(data)
    }

    pub fn frame(&self, index: u32, word: [u8; 3]) -> Result<Vec<u8>> {
        // TRAIL_N, P, output, POC 2t+1, one negative reference at
        // distance one, no temporal MVP, override with one active ref.
        // The last two word bits belong to ue(3). The remaining bits
        // encode QP delta -22, loop filter flag and byte alignment.
        if word[2] & 3 != 0 || word[..2] == [0, 0] || word[1..] == [0, 0] {
            return Err("unsafe HEVC control word");
        }
        let mut data = Vec::with_capacity(10 + self.payload.len());
        data.extend([0, 1, 0xd4, 4 * (index % GOP) as u8 + 2, 0x5f]);
        data.extend(word);
        data.extend([0x80, 0xb7]);
        data.extend(self.payload);
        Ok(data)
    }
}

/// A small reader for header fields only. Reject a prefix that would
/// require removing emulation-prevention bytes.
struct Header<'a> {
    data: &'a [u8],
    at: usize,
}

impl Header<'_> {
    fn read(&mut self, n: usize) -> Result<u32> {
        if n > 24 || self.at + n > 1024 || (self.at + n).div_ceil(8) > self.data.len() {
            return Err("truncated or oversized HEVC header");
        }
        let mut value = 0;
        for i in self.at..self.at + n {
            value = (value << 1) | u32::from((self.data[i / 8] >> (7 - i % 8)) & 1)
        }
        self.at += n;
        Ok(value)
    }
    fn require(&mut self, n: usize, expected: u32) -> Result<()> {
        if self.read(n)? != expected {
            return Err("unexpected HEVC header field");
        }
        Ok(())
    }
    fn unsigned(&mut self) -> Result<u32> {
        let mut zeros = 0;
        while self.read(1)? == 0 {
            zeros += 1;
            if zeros > 15 {
                return Err("unsupported exp-Golomb field");
            }
        }
        Ok((1 << zeros) - 1 + self.read(zeros)?)
    }
    fn finish(mut self) -> Result<usize> {
        self.require(1, 1)?;
        self.require((8 - self.at % 8) % 8, 0)?;
        let n = self.at / 8;
        if n >= self.data.len() || self.data[..n].windows(2).any(|p| p == [0, 0]) {
            return Err("absent payload or escaped HEVC header");
        }
        Ok(n)
    }
}

fn bits(v: u32, n: usize) -> impl Iterator<Item = u8> {
    (0..n).rev().map(move |j| ((v >> j) & 1) as u8)
}

/// Return the new header and the position at which the original
/// entropy-coded data begins. The payload can be streamed to any sink.
pub fn hidden_header(nal: &[u8], frame: u32) -> Result<(Vec<u8>, usize)> {
    let index = frame % GOP;
    let mut old = Header { data: nal, at: 0 };
    let mut prefix = Vec::with_capacity(128);
    if index == 0 {
        // IDR_N_LP. The output bit follows slice_type.
        old.require(22, 0b0010100000000001101011)?;
        prefix.extend(bits(0b0010100000000001101011, 22));
        prefix.push(0);
    } else {
        // TRAIL_R, original 9-bit POC. Only the nearest reference
        // participates in prediction. Drop extra inactive RPS entries.
        old.require(21, 0b000000100000000111010)?;
        old.require(9, index)?;
        old.require(1, 0)?;
        let count = old.unsigned()?;
        if !matches!(count, 1 | 2) {
            return Err("unexpected HEVC reference count");
        }
        old.require(1, 1)?;
        for _ in 0..count {
            old.require(2, 3)?
        }
        old.require(1, 0)?;
        prefix.extend(bits(0b000000100000000111010, 21));
        prefix.push(0);
        prefix.extend(bits(2 * index, 9));
        // Explicit RPS. One previous picture at distance two, one
        // default active list entry. The display picture is disposable.
        prefix.extend([0, 0, 1, 0, 1, 0, 1, 0, 1, 0]);
    }
    let begin = old.at;
    if index != 0 {
        let d = old.unsigned()?;
        let chroma_delta = old.unsigned()?;
        if d > 7 || chroma_delta > 14 {
            return Err("invalid prediction denominator");
        }
        let y = old.read(1)?;
        let c = old.read(1)?;
        for _ in 0..2 * y + 4 * c {
            old.unsigned()?;
        }
        if old.unsigned()? != 3 {
            return Err("unexpected merge candidate count");
        }
    }
    if old.unsigned()? != 44 {
        return Err("expected the lossless x265 QP");
    }
    old.read(1)?;
    for i in begin..old.at {
        prefix.push((nal[i / 8] >> (7 - i % 8)) & 1)
    }
    let skip = old.finish()?;
    prefix.push(1);
    prefix.resize(prefix.len().next_multiple_of(8), 0);
    let bytes = prefix
        .as_chunks::<8>()
        .0
        .iter()
        .map(|word| word.iter().fold(0u8, |a, b| (a << 1) | *b))
        .collect::<Vec<_>>();
    if bytes.windows(2).any(|p| p == [0, 0]) {
        return Err("header would need emulation prevention");
    }
    Ok((bytes, skip))
}
