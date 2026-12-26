//! Bounded, exact COPY / LITERAL / FILL sequences for cuts and reorders.
//! Positions are absolute byte offsets in one immutable source, never in
//! previously generated output. No forward references or recursive copies.
use crate::{
    column::Column,
    entropy::{Prefix, MAX_BUFFER},
    prores::Run,
    recipe::{MAX_LITERAL, MAX_LOGICAL, MAX_PATH},
    reverse::Reverse,
    Hash,
};

pub const MAX_PIECES: usize = 65_536;
/// Whole-buffer inference is only for small and medium assets. Replay and
/// explicitly authored range lists have the full logical length limit.
pub const SEARCH_LIMIT: u64 = 64 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    Copy { at: u64, length: u64 },
    Literal(Vec<u8>),
    Fill { value: u8, length: u64 },
    ProRes(Run),
    Column(Column),
    Prefix(Prefix),
    Reverse(Reverse),
}

impl Piece {
    pub fn size(&self) -> u64 {
        match self {
            Self::Copy { length, .. } | Self::Fill { length, .. } => *length,
            Self::Literal(bytes) => bytes.len() as u64,
            Self::ProRes(run) => run.output_len(),
            Self::Column(field) => field.layout().length,
            Self::Prefix(p) => u64::from(p.output),
            Self::Reverse(r) => r.length(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assembly {
    pub manifest: Hash,
    pub path: String,
    pub source_size: u64,
    pub pieces: Vec<Piece>,
}

impl Assembly {
    /// Reverse one rectangular region of fixed-width data and retain
    /// both surrounding ranges at their original offsets.
    pub fn reverse(
        manifest: Hash,
        path: String,
        source_size: u64,
        op: Reverse,
    ) -> Result<Self, &'static str> {
        let (at, end) = (op.start(), op.start() + op.length());
        let mut pieces = Vec::with_capacity(3);
        if at > 0 {
            pieces.push(Piece::Copy { at: 0, length: at });
        }
        pieces.push(Piece::Reverse(op));
        if end < source_size {
            pieces.push(Piece::Copy {
                at: end,
                length: source_size - end,
            });
        }
        let plan = Self {
            manifest,
            path,
            source_size,
            pieces,
        };
        plan.output_size()?;
        Ok(plan)
    }

    /// The optional copies must be exactly the untouched prefix and suffix.
    pub fn reversal(&self) -> Option<Reverse> {
        let reverse = match self.pieces.as_slice() {
            [Piece::Reverse(r)] if r.start() == 0 && r.length() == self.source_size => r,
            [Piece::Copy { at: 0, length }, Piece::Reverse(r)]
                if *length == r.start() && r.start() + r.length() == self.source_size =>
            {
                r
            }
            [Piece::Reverse(r), Piece::Copy { at, length }]
                if r.start() == 0
                    && *at == r.length()
                    && at.checked_add(*length) == Some(self.source_size) =>
            {
                r
            }
            [Piece::Copy {
                at: 0,
                length: prefix,
            }, Piece::Reverse(r), Piece::Copy { at, length }]
                if *prefix == r.start()
                    && *at == r.start() + r.length()
                    && at.checked_add(*length) == Some(self.source_size) =>
            {
                r
            }
            _ => return None,
        };
        Some(*reverse)
    }

    /// A column operation keeps every byte outside the record area in
    /// place, including the size table itself.
    pub fn column(
        manifest: Hash,
        path: String,
        source_size: u64,
        column: Column,
    ) -> Result<Self, &'static str> {
        let layout = column.layout();
        layout.validate(source_size)?;
        let mut pieces = Vec::with_capacity(3);
        if layout.at > 0 {
            pieces.push(Piece::Copy {
                at: 0,
                length: layout.at,
            })
        }
        pieces.push(Piece::Column(column));
        let end = layout.at + layout.length;
        if end < source_size {
            pieces.push(Piece::Copy {
                at: end,
                length: source_size - end,
            })
        }
        let value = Self {
            manifest,
            path,
            source_size,
            pieces,
        };
        value.output_size()?;
        Ok(value)
    }

    /// Only validated identity layouts can be collapsed. The new
    /// assignments overwrite all prior fields. Table bytes are disjoint.
    pub fn column_layout(&self) -> Option<crate::column::Layout> {
        let layout = self.pieces.iter().find_map(|p| match p {
            Piece::Column(c) => Some(c.layout()),
            _ => None,
        })?;
        layout.validate(self.source_size).ok()?;
        let mut it = self.pieces.iter();
        if layout.at != 0
            && it.next()
                != Some(&Piece::Copy {
                    at: 0,
                    length: layout.at,
                })
        {
            return None;
        }
        if !matches!(it.next(), Some(Piece::Column(_))) {
            return None;
        }
        let end = layout.at + layout.length;
        if end != self.source_size
            && it.next()
                != Some(&Piece::Copy {
                    at: end,
                    length: self.source_size - end,
                })
        {
            return None;
        }
        it.next().is_none().then_some(layout)
    }

    pub fn output_size(&self) -> Result<u64, &'static str> {
        if self.path.is_empty()
            || self.path.len() > MAX_PATH
            || !(1..=MAX_LOGICAL).contains(&self.source_size)
        {
            return Err("invalid assembly source");
        }
        if !(1..=MAX_PIECES).contains(&self.pieces.len()) {
            return Err("invalid piece count");
        }
        let mut previous: Option<&Piece> = None;
        let mut total = 0u64;
        let mut copied = false;
        let mut video = false;
        let mut budget = MAX_LITERAL;
        let (mut left_in, mut left_out) = (MAX_BUFFER, MAX_BUFFER);
        for piece in &self.pieces {
            let length = piece.size();
            if length == 0 || length > MAX_LOGICAL - total {
                return Err("invalid piece length");
            }
            total += length;
            match (previous, piece) {
                (Some(Piece::Copy { at: a, length: n }), Piece::Copy { at, .. })
                    if a + n == *at =>
                {
                    return Err("unmerged copies")
                }
                (Some(Piece::Literal(_)), Piece::Literal(_)) => return Err("unmerged literals"),
                (Some(Piece::Fill { value: a, .. }), Piece::Fill { value: b, .. }) if a == b => {
                    return Err("unmerged fills")
                }
                _ => {}
            }
            match piece {
                Piece::Copy { at, length } => {
                    if at
                        .checked_add(*length)
                        .is_none_or(|end| end > self.source_size)
                    {
                        return Err("copy beyond source");
                    }
                    copied = true;
                }
                Piece::Literal(bytes) => {
                    budget = budget.checked_sub(bytes.len()).ok_or("too many literals")?
                }
                Piece::Fill { .. } => {}
                Piece::Reverse(_) => {
                    if self.reversal().is_none() {
                        return Err("invalid reversal or surrounding copies");
                    }
                    copied = true;
                }
                Piece::Prefix(p) => {
                    p.validate(self.source_size)?;
                    left_in = left_in.checked_sub(p.input).ok_or("escaped input limit")?;
                    left_out = left_out
                        .checked_sub(p.output)
                        .ok_or("escaped output limit")?;
                }
                Piece::Column(_) => {
                    if video || self.column_layout().is_none() {
                        return Err("invalid column assembly");
                    }
                    video = true;
                }
                Piece::ProRes(run) => {
                    if video {
                        return Err("duplicate DC stage");
                    }
                    run.validate(self.source_size)?;
                    video = true;
                }
            }
            previous = Some(piece);
        }
        if video && left_in != MAX_BUFFER {
            return Err("mixed table and escaped prefix operations");
        }
        if !copied {
            return Err("an assembly must reference at least one source range");
        }
        Ok(total)
    }
}

const MATCH: usize = 24;
const MAX_SLOTS: usize = 1 << 20;
const EMPTY: u32 = u32::MAX;

/// Candidate selection only. Every proposed match must compare equal in
/// full before it can become a copy. Collisions only affect compression.
fn slot(window: &[u8], mask: usize) -> usize {
    let a = u64::from_le_bytes(window[..8].try_into().unwrap());
    let b = u64::from_le_bytes(window[8..16].try_into().unwrap());
    let x = (a ^ b.rotate_left(17)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (x >> 32) as usize & mask
}

fn matched(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut done = 0;
    while n - done >= 1024 && a[done..done + 1024] == b[done..done + 1024] {
        done += 1024;
    }
    done + a[done..n]
        .iter()
        .zip(&b[done..n])
        .take_while(|(a, b)| a == b)
        .count()
}

#[derive(Default)]
struct Output {
    pieces: Vec<Piece>,
    literal: usize,
    copied: bool,
}

impl Output {
    fn literals(&mut self, data: &[u8]) -> Option<()> {
        if !data.is_empty() {
            self.literal += data.len();
            if self.literal > MAX_LITERAL {
                return None;
            }
            self.pieces.push(Piece::Literal(data.to_vec()));
        }
        Some(())
    }
    fn copy(&mut self, at: u64, length: u64) {
        self.copied = true;
        if let Some(Piece::Copy {
            at: prev,
            length: len,
        }) = self.pieces.last_mut()
        {
            if *prev + *len == at {
                *len += length;
                return;
            }
        }
        self.pieces.push(Piece::Copy { at, length });
    }
}

/// Index at most a million fixed source anchors. Look up every possible
/// target position, grow exact matches in both directions, and keep only
/// unmatched literals. Test two anchor locations per bucket so a repeated
/// prefix cannot evict all alternatives. The sender later replays and
/// compares the entire resulting file against its independent input hash.
pub fn infer(base: &[u8], target: &[u8]) -> Option<Vec<Piece>> {
    if base.len() < MATCH
        || target.len() < MATCH
        || base.len().max(target.len()) as u64 > SEARCH_LIMIT
    {
        return None;
    }
    let stride = base.len().div_ceil(MAX_SLOTS).max(16);
    let slots = (base.len() / stride * 2).next_power_of_two().min(MAX_SLOTS);
    let mut index = vec![[EMPTY; 2]; slots];
    for i in (0..=base.len() - MATCH).step_by(stride) {
        let row = &mut index[slot(&base[i..], slots - 1)];
        if row[0] == EMPTY {
            row[0] = i as u32;
        } else {
            row[1] = i as u32;
        }
    }
    let mut output = Output::default();
    let mut start = 0;
    let mut pos = 0;
    while pos + MATCH <= target.len() {
        if output.pieces.len() >= MAX_PIECES {
            return None;
        }
        let search = &target[pos..];
        let mut best = (0, 0);
        for candidate in index[slot(search, slots - 1)] {
            if candidate == EMPTY {
                break;
            }
            let offset = candidate as usize;
            let source = &base[offset..];
            if source[..MATCH] == search[..MATCH] {
                let length = matched(source, search);
                if length > best.1 {
                    best = (offset, length);
                }
                if length == search.len() {
                    break;
                }
            }
        }
        if best.1 >= MATCH {
            let mut offset = best.0;
            let mut left = pos;
            while left > start && offset > 0 && base[offset - 1] == target[left - 1] {
                left -= 1;
                offset -= 1;
            }
            output.literals(&target[start..left])?;
            output.copy(offset as u64, (pos + best.1 - left) as u64);
            pos += best.1;
            start = pos;
        } else if search[..MATCH].iter().all(|b| *b == search[0]) {
            let length = search.iter().take_while(|&&x| x == search[0]).count();
            output.literals(&target[start..pos])?;
            output.pieces.push(Piece::Fill {
                value: search[0],
                length: length as u64,
            });
            pos += length;
            start = pos;
        } else {
            pos += 1;
            if output.literal + pos - start > MAX_LITERAL + stride {
                return None;
            }
        }
    }
    output.literals(&target[start..])?;
    (output.copied && output.pieces.len() <= MAX_PIECES).then_some(output.pieces)
}
