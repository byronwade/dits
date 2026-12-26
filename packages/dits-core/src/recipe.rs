//! Exact byte recipes, version 1. A recipe describes how to reproduce bytes.
//! The containing manifest supplies their required length and BLAKE3 digest.
//! No external codec, floating point, filesystem or external process is part of replay.

use crate::{
    assemble::{Assembly, Piece, MAX_PIECES},
    column::{Column, Key as ColumnKey, Layout, MAX_WIDTH},
    combine::Reapply,
    entropy::Prefix,
    lighting::{Frame, Key, Lighting, MAX_KEYS},
    prores::{Policy, Run, MAX_DRIFT},
    residual::{Part, Residual, MAX_MODEL},
    reverse::Reverse,
    samples::{Field, Format, Samples},
    sites::{Sites, MAX_PATTERN},
    strided::Strided,
    Hash,
};

const MAGIC: &[u8] = b"DITSRCP\x01";
pub const MAX_LOGICAL: u64 = 16 << 40;
pub const MAX_RECIPE: usize = 48 << 20;
pub const MAX_BLOCKS: usize = 1 << 20;
pub const MAX_BLOCK_SIZE: u32 = 16 << 20;
pub const MAX_PATCHES: usize = 1 << 18;
pub const MAX_LITERAL: usize = 8 << 20;
pub const MAX_DEPTH: usize = 12;
/// An aligned run can be fused into one range-reader layer. These
/// additional limits apply to the complete path to a single source.
pub const MAX_LINKS: usize = 1024;
pub const MAX_FUSED_BYTES: usize = 64 << 20;
pub const MAX_FUSED_ITEMS: usize = 1 << 20;
pub(crate) const MAX_PATH: usize = 4096;

type Result<T> = std::result::Result<T, &'static str>;

/// Adjacent equal full blocks occupy a single record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub hash: Hash,
    pub size: u32,
    pub count: u32,
}

/// A transformation applied before any literal corrections. The period and
/// active interval are in bytes, starting at zero in the selected range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transform {
    Identity,
    Add {
        delta: i16,
        period: u64,
        active: u64,
    },
    /// Apply the offset only within this byte range, keeping the rest
    /// of the movie intact. The period starts at the start of the range.
    Region {
        delta: i16,
        begin: u64,
        length: u64,
        period: u64,
        active: u64,
    },
    Tables(Vec<[u8; 256]>),
    Sites(Sites),
    Samples(Samples),
    Lighting(Lighting),
    Strided(Strided),
    /// Signed 16-bit little-endian samples. Q16 gain, round half up, saturate.
    Gain(i32),
    /// Native, right-aligned unsigned 16-bit little-endian samples. All
    /// coordinates are in bytes and refer to complete samples.
    Words {
        bits: u8,
        delta: i32,
        begin: u64,
        length: u64,
        period: u64,
        active: u64,
    },
}

impl Transform {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Samples(s) => s.validate(),
            Self::Add {
                delta,
                period,
                active,
            } if *delta == 0
                || !(-255..=255).contains(delta)
                || *active == 0
                || active > period
                || *period > MAX_LOGICAL
                || (period == active && *period != 1) =>
            {
                Err("invalid brightness interval or offset")
            }
            Self::Region {
                delta,
                begin,
                length,
                period,
                active,
            } => {
                Self::Add {
                    delta: *delta,
                    period: *period,
                    active: *active,
                }
                .validate()?;
                if *length == 0
                    || !length.is_multiple_of(*period)
                    || begin
                        .checked_add(*length)
                        .is_none_or(|end| end > MAX_LOGICAL)
                {
                    return Err("invalid brightness region");
                }
                Ok(())
            }
            Self::Words {
                bits,
                delta,
                begin,
                length,
                period,
                active,
            } => {
                if !(9..=16).contains(bits)
                    || *delta == 0
                    || delta.unsigned_abs() >= 1u32 << bits
                    || *active == 0
                    || active > period
                    || *period > MAX_LOGICAL
                    || (active == period && *period != 2)
                    || (begin | length | period | active) & 1 != 0
                    || *length == 0
                    || !length.is_multiple_of(*period)
                    || begin
                        .checked_add(*length)
                        .is_none_or(|end| end > MAX_LOGICAL)
                {
                    return Err("invalid unsigned word brightness range");
                }
                Ok(())
            }
            Self::Tables(tables) if !(1..=4).contains(&tables.len()) => Err("invalid table count"),
            Self::Gain(q) if !(-16 * 65536..=16 * 65536).contains(q) => Err("gain out of range"),
            _ => Ok(()),
        }
    }

    /// True for transforms that need complete little-endian samples.
    pub fn needs_pairs(&self) -> bool {
        matches!(self, Self::Gain(_) | Self::Words { .. })
            || matches!(self, Self::Lighting(light) if light.frame().bits()>8)
    }

    /// Transform a contiguous range. Sample-based transforms require alignment.
    pub fn apply(&self, offset: u64, bytes: &mut [u8]) -> Result<()> {
        self.validate()?;
        match self {
            Self::Identity => {}
            Self::Sites(sites) => sites.apply(offset, bytes),
            Self::Samples(s) => s.apply(offset, bytes)?,
            Self::Lighting(light) => light.apply(offset, bytes)?,
            Self::Strided(light) => light.apply(offset, bytes)?,
            Self::Add {
                delta,
                period,
                active,
            } => {
                let adjust = |slice: &mut [u8]| {
                    if *delta >= 0 {
                        for b in slice {
                            *b = b.saturating_add(*delta as u8);
                        }
                    } else {
                        for b in slice {
                            *b = b.saturating_sub((-delta) as u8);
                        }
                    }
                };
                if period == active {
                    adjust(bytes);
                } else if *period == 4 && *active == 3 {
                    for (i, b) in bytes.iter_mut().enumerate() {
                        if ((offset as usize & 3) + i) & 3 != 3 {
                            *b = (i16::from(*b) + delta).clamp(0, 255) as u8;
                        }
                    }
                } else {
                    let mut pos = offset % period;
                    let mut remaining = bytes;
                    while !remaining.is_empty() {
                        let n = (period - pos).min(remaining.len() as u64) as usize;
                        let (frame, tail) = remaining.split_at_mut(n);
                        adjust(&mut frame[..active.saturating_sub(pos).min(n as u64) as usize]);
                        remaining = tail;
                        pos = 0;
                    }
                }
            }
            Self::Region {
                delta,
                begin,
                length,
                period,
                active,
            } => {
                let start = offset.max(*begin);
                let end = offset
                    .saturating_add(bytes.len() as u64)
                    .min(begin + length);
                if start < end {
                    Self::Add {
                        delta: *delta,
                        period: *period,
                        active: *active,
                    }
                    .apply(
                        start - begin,
                        &mut bytes[(start - offset) as usize..(end - offset) as usize],
                    )?;
                }
            }
            Self::Tables(tables) => {
                let mut lane = (offset % tables.len() as u64) as usize;
                for b in bytes {
                    *b = tables[lane][*b as usize];
                    lane += 1;
                    if lane == tables.len() {
                        lane = 0;
                    }
                }
            }
            Self::Words {
                bits,
                delta,
                begin,
                length,
                period,
                active,
            } => {
                if offset & 1 != 0 || bytes.len() & 1 != 0 {
                    return Err("unaligned word range");
                }
                let start = offset.max(*begin);
                let end = offset
                    .saturating_add(bytes.len() as u64)
                    .min(begin + length);
                if start < end {
                    let limit = (1_i32 << bits) - 1;
                    let mut rest = &mut bytes[(start - offset) as usize..(end - offset) as usize];
                    let mut pos = (start - begin) % period;
                    while !rest.is_empty() {
                        let n = if active == period {
                            rest.len()
                        } else {
                            (period - pos).min(rest.len() as u64) as usize
                        };
                        let (span, tail) = rest.split_at_mut(n);
                        let used = if active == period {
                            n
                        } else {
                            active.saturating_sub(pos).min(n as u64) as usize
                        };
                        for sample in span[..used].as_chunks_mut::<2>().0 {
                            let x = i32::from(u16::from_le_bytes(*sample));
                            *sample = ((x + delta).clamp(0, limit) as u16).to_le_bytes();
                        }
                        pos = 0;
                        rest = tail;
                    }
                }
            }
            Self::Gain(q) => {
                if offset & 1 != 0 || bytes.len() & 1 != 0 {
                    return Err("unaligned PCM range");
                }
                for pair in bytes.as_chunks_mut::<2>().0 {
                    let sample = i16::from_le_bytes(*pair);
                    let value = (i64::from(sample) * i64::from(*q) + 32768) >> 16;
                    pair.copy_from_slice(&(value.clamp(-32768, 32767) as i16).to_le_bytes());
                }
            }
        }
        Ok(())
    }
}

/// Coordinates refer to the predicted sequence before replacement. Ordinary
/// corrections keep their size. A single splice can insert or remove bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patch {
    pub at: u64,
    pub remove: u64,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub manifest: Hash,
    pub path: String,
    pub start: u64,
    pub length: u64,
    pub repeat: u64,
    pub transform: Transform,
    pub patches: Vec<Patch>,
}

impl Edit {
    pub fn source(manifest: Hash, path: String, length: u64) -> Self {
        Self {
            manifest,
            path,
            start: 0,
            length,
            repeat: 1,
            transform: Transform::Identity,
            patches: Vec::new(),
        }
    }

    pub fn output_size(&self) -> Result<u64> {
        if self.path.is_empty() || self.path.len() > MAX_PATH {
            return Err("invalid base path length");
        }
        self.transform.validate()?;
        let valid = |size: &u64| *size <= MAX_LOGICAL;
        self.start
            .checked_add(self.length)
            .filter(valid)
            .ok_or("invalid source range")?;
        if self.length == 0 || self.repeat == 0 {
            return Err("empty or zero-repeat source");
        }
        let predicted = self
            .length
            .checked_mul(self.repeat)
            .filter(valid)
            .ok_or("invalid repeat length")?;
        if matches!(&self.transform, Transform::Sites(sites) if sites.end() > predicted) {
            return Err("site past end of input");
        }
        if let Transform::Lighting(light) = &self.transform {
            if light.span().1 > predicted || !predicted.is_multiple_of(light.frame().bytes()) {
                return Err("lighting requires complete frames and in-range keyframes");
            }
        }
        if matches!(&self.transform, Transform::Strided(light) if light.span().1 > predicted) {
            return Err("strided lighting past end of input");
        }
        if let Transform::Samples(samples) = &self.transform {
            if samples.field.end()? > predicted {
                return Err("sample field past end of input");
            }
        }
        if self.transform.needs_pairs() && (self.start | self.length) & 1 != 0 {
            return Err("unaligned sample source");
        }
        if let Transform::Words { begin, length, .. } = &self.transform {
            if begin + length > predicted {
                return Err("word brightness range past end of source");
            }
        }
        if let Transform::Region { begin, length, .. } = &self.transform {
            if begin + length > predicted || *length == predicted {
                return Err("brightness region must be a proper subrange of the source");
            }
        }
        if self.patches.len() > MAX_PATCHES {
            return Err("too many corrections");
        }
        let mut pos = 0;
        let mut literals = 0;
        let mut size = predicted;
        for (i, p) in self.patches.iter().enumerate() {
            if p.at < pos || (i > 0 && p.at == pos) || (p.remove == 0 && p.data.is_empty()) {
                return Err("invalid or overlapping corrections");
            }
            pos =
                p.at.checked_add(p.remove)
                    .filter(|end| *end <= predicted)
                    .ok_or("correction outside source")?;
            literals += p.data.len();
            if literals > MAX_LITERAL {
                return Err("too many literal bytes");
            }
            if p.remove != p.data.len() as u64 {
                if self.patches.len() != 1 {
                    return Err("multiple length-changing splices");
                }
                size = predicted - p.remove + p.data.len() as u64;
            }
        }
        if size > MAX_LOGICAL {
            return Err("output is too large");
        }
        Ok(size)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recipe {
    Blocks(Vec<Block>),
    Edit(Edit),
    Assembly(Assembly),
    Reapply(Reapply),
    Residual(Residual),
}

impl Recipe {
    pub fn output_size(&self) -> Result<u64> {
        match self {
            Self::Edit(edit) => edit.output_size(),
            Self::Assembly(plan) => plan.output_size(),
            Self::Reapply(reference) => reference.output_size(),
            Self::Residual(r) => r.output_size(),
            Self::Blocks(blocks) => {
                if blocks.is_empty() || blocks.len() > MAX_BLOCKS {
                    return Err("invalid block count");
                }
                let mut size = 0u64;
                let mut previous = None;
                for block in blocks {
                    if block.count == 0
                        || block.size == 0
                        || block.size > MAX_BLOCK_SIZE
                        || previous == Some((block.hash, block.size))
                    {
                        return Err("invalid or unmerged block run");
                    }
                    previous = Some((block.hash, block.size));
                    size = size
                        .checked_add(u64::from(block.count) * u64::from(block.size))
                        .filter(|size| *size <= MAX_LOGICAL)
                        .ok_or("block list too large")?;
                }
                Ok(size)
            }
        }
    }

    /// Integers are little endian except for the unsigned, shortest-form
    /// LEB128 correction triples. No implicit padding or optional trailing data.
    pub fn encode(&self) -> Result<Vec<u8>> {
        self.output_size()?;
        let mut out = MAGIC.to_vec();
        match self {
            Self::Blocks(blocks) => {
                out.push(1);
                out.extend((blocks.len() as u32).to_le_bytes());
                for b in blocks {
                    out.extend(b.hash.as_bytes());
                    out.extend(b.size.to_le_bytes());
                    out.extend(b.count.to_le_bytes());
                }
            }
            Self::Residual(r) => {
                out.push(5);
                let program = Self::Edit(r.predictor.clone()).encode()?;
                if program.len() > MAX_MODEL {
                    return Err("oversized residual predictor");
                }
                out.extend((program.len() as u32).to_le_bytes());
                out.extend(program);
                out.extend((r.parts.len() as u32).to_le_bytes());
                for p in &r.parts {
                    out.extend(p.index.to_le_bytes());
                    out.extend(p.bytes.to_le_bytes());
                    out.extend(p.hash.as_bytes());
                }
            }
            Self::Reapply(e) => {
                out.push(4);
                out.extend(e.manifest.as_bytes());
                out.extend((e.path.len() as u16).to_le_bytes());
                out.extend(e.path.as_bytes());
                out.extend(e.size.to_le_bytes());
                out.extend(e.operation.as_bytes());
                out.extend(e.encoded_size.to_le_bytes());
            }
            Self::Assembly(e) => {
                out.push(3);
                out.extend(e.manifest.as_bytes());
                out.extend((e.path.len() as u16).to_le_bytes());
                out.extend(e.path.as_bytes());
                out.extend(e.source_size.to_le_bytes());
                out.extend((e.pieces.len() as u32).to_le_bytes());
                for piece in &e.pieces {
                    match piece {
                        Piece::Copy { at, length } => {
                            out.push(0);
                            put_integer(&mut out, *at);
                            put_integer(&mut out, *length);
                        }
                        Piece::Literal(data) => {
                            out.push(1);
                            put_integer(&mut out, data.len() as u64);
                            out.extend(data);
                        }
                        Piece::Fill { value, length } => {
                            out.extend([2, *value]);
                            put_integer(&mut out, *length);
                        }
                        Piece::Reverse(r) => {
                            out.push(6);
                            for value in r.parameters() {
                                put_integer(&mut out, value);
                            }
                        }
                        Piece::Prefix(p) => {
                            out.push(5);
                            put_integer(&mut out, p.at);
                            put_integer(&mut out, u64::from(p.input));
                            put_integer(&mut out, u64::from(p.output));
                            out.extend([p.skip, p.pad, p.width]);
                            put_integer(&mut out, u64::from(p.value));
                        }
                        Piece::Column(column) => {
                            out.push(4);
                            let s = column.layout();
                            for n in [
                                s.at,
                                s.length,
                                s.table,
                                u64::from(s.records),
                                u64::from(s.stride),
                                u64::from(s.phase),
                                u64::from(s.within),
                                u64::from(s.width),
                                column.keys().len() as u64,
                            ] {
                                put_integer(&mut out, n);
                            }
                            out.extend(column.patterns());
                            for k in column.keys() {
                                put_integer(&mut out, u64::from(k.item));
                                out.push(k.value);
                            }
                        }
                        Piece::ProRes(seq) => {
                            out.extend([3, seq.policy as u8]);
                            out.extend(seq.delta.to_le_bytes());
                            for n in [seq.at, seq.length, seq.sizes_at, u64::from(seq.frames)] {
                                put_integer(&mut out, n);
                            }
                            for &d in &seq.changes {
                                put_integer(&mut out, ((d << 1) ^ (d >> 31)) as u64);
                            }
                        }
                    }
                }
            }
            Self::Edit(e) => {
                out.push(2);
                out.extend(e.manifest.as_bytes());
                out.extend((e.path.len() as u16).to_le_bytes());
                out.extend(e.path.as_bytes());
                for n in [e.start, e.length, e.repeat] {
                    out.extend(n.to_le_bytes());
                }
                match &e.transform {
                    Transform::Identity => out.push(0),
                    Transform::Add {
                        delta,
                        period,
                        active,
                    } => {
                        out.push(1);
                        out.extend(delta.to_le_bytes());
                        out.extend(period.to_le_bytes());
                        out.extend(active.to_le_bytes());
                    }
                    Transform::Region {
                        delta,
                        begin,
                        length,
                        period,
                        active,
                    } => {
                        out.push(4);
                        out.extend(delta.to_le_bytes());
                        for n in [begin, length, period, active] {
                            out.extend(n.to_le_bytes());
                        }
                    }
                    Transform::Tables(tables) => {
                        out.extend([2, tables.len() as u8]);
                        for table in tables {
                            out.extend(table);
                        }
                    }
                    Transform::Words {
                        bits,
                        delta,
                        begin,
                        length,
                        period,
                        active,
                    } => {
                        out.extend([5, *bits]);
                        out.extend(delta.to_le_bytes());
                        for n in [begin, length, period, active] {
                            out.extend(n.to_le_bytes());
                        }
                    }
                    Transform::Sites(sites) => {
                        out.extend([6, u8::from(sites.is_lookup())]);
                        out.extend(sites.width().to_le_bytes());
                        out.extend((sites.offsets().len() as u32).to_le_bytes());
                        out.extend(sites.pattern());
                        let mut previous = 0;
                        for &at in sites.offsets() {
                            put_integer(&mut out, at - previous);
                            previous = at + u64::from(sites.width());
                        }
                    }
                    Transform::Lighting(_) | Transform::Strided(_) => {
                        let light = match &e.transform {
                            Transform::Lighting(light) => {
                                out.push(8);
                                light
                            }
                            Transform::Strided(map) => {
                                out.push(9);
                                let (offset, row, stride) = map.addressing();
                                out.extend(offset.to_le_bytes());
                                out.extend(row.to_le_bytes());
                                out.extend(stride.to_le_bytes());
                                map.light()
                            }
                            _ => unreachable!(),
                        };
                        let frame = light.frame();
                        out.push(frame.code());
                        for v in frame.dimensions().into_iter().chain(light.rect()) {
                            out.extend(v.to_le_bytes());
                        }
                        out.extend((light.keys().len() as u16).to_le_bytes());
                        for k in light.keys() {
                            out.extend(k.frame.to_le_bytes());
                            for value in k.corners {
                                out.extend(value.to_le_bytes());
                            }
                        }
                    }
                    Transform::Samples(samples) => {
                        let field = samples.field;
                        out.extend([7, field.format as u8]);
                        out.extend(samples.amount.to_le_bytes());
                        out.extend(field.start.to_le_bytes());
                        out.extend(field.count.to_le_bytes());
                        out.extend(field.stride.to_le_bytes());
                        out.extend(field.active.to_le_bytes());
                    }
                    Transform::Gain(q) => {
                        out.push(3);
                        out.extend(q.to_le_bytes());
                    }
                }
                out.extend((e.patches.len() as u32).to_le_bytes());
                let mut pos = 0;
                for p in &e.patches {
                    for n in [p.at - pos, p.remove, p.data.len() as u64] {
                        put_integer(&mut out, n);
                    }
                    out.extend(&p.data);
                    pos = p.at + p.remove;
                }
            }
        }
        Ok(out)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        if data.len() > MAX_RECIPE {
            return Err("oversized recipe");
        }
        let mut input = Input(data.strip_prefix(MAGIC).ok_or("unknown recipe version")?);
        let recipe = match input.byte()? {
            1 => {
                let count = input.u32()? as usize;
                if count > MAX_BLOCKS || input.0.len() != count * 40 {
                    return Err("invalid block array");
                }
                let mut blocks = Vec::with_capacity(count);
                for _ in 0..count {
                    blocks.push(Block {
                        hash: Hash::from_bytes(input.array()?),
                        size: input.u32()?,
                        count: input.u32()?,
                    });
                }
                Self::Blocks(blocks)
            }
            5 => {
                let n = input.u32()? as usize;
                if n > MAX_MODEL {
                    return Err("oversized residual predictor");
                }
                let program = input.take(n)?;
                // Check the inner kind BEFORE invoking the decoder. This
                // restricts nesting to one level for hostile input too.
                if program.get(MAGIC.len()) != Some(&2) {
                    return Err("expected a direct predictor");
                }
                let Self::Edit(predictor) = Self::decode(program)? else {
                    return Err("invalid predictor");
                };
                let count = input.u32()? as usize;
                if count > MAX_BLOCKS || input.0.len() != count * 40 {
                    return Err("invalid residual directory");
                }
                let mut parts = Vec::with_capacity(count);
                for _ in 0..count {
                    parts.push(Part {
                        index: input.u32()?,
                        bytes: input.u32()?,
                        hash: Hash::from_bytes(input.array()?),
                    });
                }
                Self::Residual(Residual { predictor, parts })
            }
            4 => {
                let manifest = Hash::from_bytes(input.array()?);
                let n = u16::from_le_bytes(input.array()?) as usize;
                if n > MAX_PATH {
                    return Err("oversized source path");
                }
                let path = std::str::from_utf8(input.take(n)?)
                    .map_err(|_| "invalid source path")?
                    .to_owned();
                Self::Reapply(Reapply {
                    manifest,
                    path,
                    size: input.u64()?,
                    operation: Hash::from_bytes(input.array()?),
                    encoded_size: input.u32()?,
                })
            }
            3 => {
                let manifest = Hash::from_bytes(input.array()?);
                let len = u16::from_le_bytes(input.array()?) as usize;
                if len > MAX_PATH {
                    return Err("oversized source path");
                }
                let path = std::str::from_utf8(input.take(len)?)
                    .map_err(|_| "invalid source path")?
                    .to_owned();
                let source_size = input.u64()?;
                let count = input.u32()? as usize;
                if count > MAX_PIECES || count > input.0.len() / 3 {
                    return Err("invalid piece count");
                }
                let mut pieces = Vec::with_capacity(count);
                let mut table_seen = false;
                let mut budget = MAX_LITERAL as u64;
                for _ in 0..count {
                    pieces.push(match input.byte()? {
                        0 => Piece::Copy {
                            at: input.integer()?,
                            length: input.integer()?,
                        },
                        1 => {
                            let len = input.integer()?;
                            budget = budget
                                .checked_sub(len)
                                .ok_or("too many assembly literals")?;
                            Piece::Literal(input.take(len as usize)?.to_vec())
                        }
                        2 => Piece::Fill {
                            value: input.byte()?,
                            length: input.integer()?,
                        },
                        6 => Piece::Reverse(Reverse::new(
                            input.integer()?,
                            input.integer()?,
                            input.integer()?,
                            input.integer()?,
                            input.integer()?,
                        )?),
                        5 => {
                            let small =
                                |n: u64| u32::try_from(n).map_err(|_| "escaped field too large");
                            Piece::Prefix(Prefix {
                                at: input.integer()?,
                                input: small(input.integer()?)?,
                                output: small(input.integer()?)?,
                                skip: input.byte()?,
                                pad: input.byte()?,
                                width: input.byte()?,
                                value: small(input.integer()?)?,
                            })
                        }
                        4 if !table_seen => {
                            table_seen = true;
                            let small =
                                |n: u64| u32::try_from(n).map_err(|_| "column value too large");
                            let layout = Layout {
                                at: input.integer()?,
                                length: input.integer()?,
                                table: input.integer()?,
                                records: small(input.integer()?)?,
                                stride: small(input.integer()?)?,
                                phase: small(input.integer()?)?,
                                within: small(input.integer()?)?,
                                width: u16::try_from(input.integer()?)
                                    .map_err(|_| "column width too large")?,
                            };
                            layout.validate(source_size)?;
                            let count = input.integer()?;
                            if count > MAX_KEYS as u64 || usize::from(layout.width) > MAX_WIDTH {
                                return Err("column resource limit");
                            }
                            let size = usize::from(layout.width) * if count == 0 { 1 } else { 256 };
                            let patterns = input.take(size)?.to_vec();
                            let mut keys = Vec::with_capacity(count as usize);
                            for _ in 0..count {
                                keys.push(ColumnKey {
                                    item: small(input.integer()?)?,
                                    value: input.byte()?,
                                })
                            }
                            Piece::Column(Column::new(layout, patterns, keys)?)
                        }
                        3 if !table_seen => {
                            table_seen = true;
                            let policy = Policy::try_from(input.byte()?)?;
                            let delta = i16::from_le_bytes(input.array()?);
                            let at = input.integer()?;
                            let length = input.integer()?;
                            let sizes_at = input.integer()?;
                            let frames = input.integer()?;
                            if frames > MAX_BLOCKS as u64 {
                                return Err("too many ProRes samples");
                            }
                            let mut changes = Vec::new();
                            if policy == Policy::Nearest {
                                if frames > input.0.len() as u64 {
                                    return Err("truncated ProRes sizes");
                                }
                                changes.reserve(frames as usize);
                                for _ in 0..frames {
                                    let code = input.integer()?;
                                    if code > 2 * MAX_DRIFT as u64 {
                                        return Err("excessive frame drift");
                                    }
                                    changes.push((code as i32 >> 1) ^ -(code as i32 & 1));
                                }
                            }
                            Piece::ProRes(Run::new(
                                at,
                                length,
                                sizes_at,
                                frames as u32,
                                delta,
                                policy,
                                changes,
                            )?)
                        }
                        _ => return Err("unknown or duplicate assembly instruction"),
                    });
                }
                Self::Assembly(Assembly {
                    manifest,
                    path,
                    source_size,
                    pieces,
                })
            }
            2 => {
                let manifest = Hash::from_bytes(input.array()?);
                let path_len = u16::from_le_bytes(input.array()?) as usize;
                if path_len > MAX_PATH {
                    return Err("oversized source path");
                }
                let path = std::str::from_utf8(input.take(path_len)?)
                    .map_err(|_| "invalid source path")?
                    .to_string();
                let (start, length, repeat) = (input.u64()?, input.u64()?, input.u64()?);
                let transform = match input.byte()? {
                    0 => Transform::Identity,
                    1 => Transform::Add {
                        delta: i16::from_le_bytes(input.array()?),
                        period: input.u64()?,
                        active: input.u64()?,
                    },
                    2 => {
                        let lanes = input.byte()?;
                        if !(1..=4).contains(&lanes) {
                            return Err("invalid table count");
                        }
                        Transform::Tables((0..lanes).map(|_| input.array()).collect::<Result<_>>()?)
                    }
                    3 => Transform::Gain(i32::from_le_bytes(input.array()?)),
                    4 => Transform::Region {
                        delta: i16::from_le_bytes(input.array()?),
                        begin: input.u64()?,
                        length: input.u64()?,
                        period: input.u64()?,
                        active: input.u64()?,
                    },
                    5 => Transform::Words {
                        bits: input.byte()?,
                        delta: i32::from_le_bytes(input.array()?),
                        begin: input.u64()?,
                        length: input.u64()?,
                        period: input.u64()?,
                        active: input.u64()?,
                    },
                    6 => {
                        let mode = input.byte()?;
                        let width = input.u32()?;
                        let count = input.u32()? as usize;
                        if !(1..=MAX_BLOCK_SIZE).contains(&width)
                            || !(1..=MAX_BLOCKS).contains(&count)
                        {
                            return Err("invalid site dimensions");
                        }
                        let bytes = match mode {
                            0 if width as usize <= MAX_PATTERN => input.take(width as usize)?,
                            1 => input.take(256)?,
                            _ => return Err("unknown site mode or invalid pattern length"),
                        };
                        if input.0.len() < count {
                            return Err("truncated site list");
                        }
                        let mut previous = 0u64;
                        let mut offsets = Vec::with_capacity(count);
                        for _ in 0..count {
                            let at = previous + input.integer()?;
                            previous = at + u64::from(width);
                            if previous > MAX_LOGICAL {
                                return Err("oversized site offset");
                            }
                            offsets.push(at);
                        }
                        Transform::Sites(if mode == 1 {
                            Sites::map(
                                width,
                                offsets,
                                bytes.try_into().map_err(|_| "invalid LUT")?,
                            )?
                        } else {
                            Sites::replace(offsets, bytes.to_vec())?
                        })
                    }
                    7 => {
                        let format = Format::try_from(input.byte()?)?;
                        let amount = i32::from_le_bytes(input.array()?);
                        Transform::Samples(Samples {
                            field: Field {
                                format,
                                start: input.u64()?,
                                count: input.u64()?,
                                stride: input.u32()?,
                                active: input.u32()?,
                            },
                            amount,
                        })
                    }
                    kind @ (8 | 9) => {
                        let addressing = if kind == 9 {
                            Some((input.u64()?, input.u32()?, input.u64()?))
                        } else {
                            None
                        };
                        let frame = Frame::decode(input.byte()?, input.u32()?, input.u32()?)?;
                        let rect = [input.u32()?, input.u32()?, input.u32()?, input.u32()?];
                        let count = u16::from_le_bytes(input.array()?) as usize;
                        if count > MAX_KEYS || input.0.len() < 24 * count {
                            return Err("invalid lighting keys");
                        }
                        let mut keys = Vec::with_capacity(count);
                        for _ in 0..count {
                            let frame = input.u64()?;
                            let mut corners = [0; 4];
                            for q in &mut corners {
                                *q = i32::from_le_bytes(input.array()?);
                            }
                            keys.push(Key { frame, corners });
                        }
                        let light = Lighting::new(frame, rect, keys)?;
                        if let Some((start, row, stride)) = addressing {
                            Transform::Strided(Strided::new(light, start, row, stride)?)
                        } else {
                            Transform::Lighting(light)
                        }
                    }
                    _ => return Err("unknown transformation"),
                };
                let count = input.u32()? as usize;
                if count > MAX_PATCHES || count > input.0.len() / 3 {
                    return Err("invalid correction count");
                }
                let mut patches = Vec::with_capacity(count);
                let mut pos = 0u64;
                let mut budget = MAX_LITERAL as u64;
                for _ in 0..count {
                    let at = pos.checked_add(input.integer()?).ok_or("offset overflow")?;
                    let remove = input.integer()?;
                    let len = input.integer()?;
                    budget = budget.checked_sub(len).ok_or("too many literal bytes")?;
                    let data = input.take(len as usize)?.to_vec();
                    patches.push(Patch { at, remove, data });
                    pos = at.checked_add(remove).ok_or("range overflow")?;
                }
                Self::Edit(Edit {
                    manifest,
                    path,
                    start,
                    length,
                    repeat,
                    transform,
                    patches,
                })
            }
            _ => return Err("unknown recipe kind"),
        };
        if !input.0.is_empty() {
            return Err("trailing recipe bytes");
        }
        recipe.output_size()?;
        Ok(recipe)
    }
}

fn put_integer(out: &mut Vec<u8>, mut n: u64) {
    while n >= 128 {
        out.push((n as u8 & 127) | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

struct Input<'a>(&'a [u8]);
impl<'a> Input<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n).ok_or("truncated recipe")?;
        self.0 = rest;
        Ok(head)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| "truncated field")
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    fn integer(&mut self) -> Result<u64> {
        let mut value = 0u64;
        // No field can exceed MAX_LOGICAL (2^44).
        for shift in (0..=42).step_by(7) {
            let byte = self.byte()?;
            value |= u64::from(byte & 127) << shift;
            if byte < 128 {
                if (shift != 0 && byte == 0) || value > MAX_LOGICAL {
                    return Err("non-canonical or oversized integer");
                }
                return Ok(value);
            }
        }
        Err("unterminated integer")
    }
}
