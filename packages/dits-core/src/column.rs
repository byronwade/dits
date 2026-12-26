//! Set a small field in selected variable-size records. A BE32 size
//! table in the pinned input determines the positions. The recipe need
//! not carry a copy of the table or a per-frame list of offsets.
//!
//! This is a byte operation. A codec adapter checks the meaning of the
//! field separately, before authoring. Readers need no codec library.

use crate::{
    lighting::MAX_KEYS,
    recipe::{MAX_BLOCKS, MAX_LOGICAL},
};

type Result<T> = std::result::Result<T, &'static str>;

pub const MAX_WIDTH: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub at: u64,
    pub length: u64,
    pub table: u64,
    pub records: u32,
    pub stride: u32,
    pub phase: u32,
    pub within: u32,
    pub width: u16,
}

impl Layout {
    pub fn validate(&self, size: u64) -> Result<()> {
        if !(1..=MAX_BLOCKS).contains(&(self.records as usize))
            || !(1..=self.records).contains(&self.stride)
            || self.phase >= self.stride
            || !(1..=MAX_WIDTH).contains(&(self.width as usize))
            || self.within.checked_add(u32::from(self.width)).is_none()
        {
            return Err("invalid record layout");
        }
        let end = self
            .at
            .checked_add(self.length)
            .ok_or("record length overflow")?;
        let limit = self
            .table
            .checked_add(self.table_bytes() as u64)
            .ok_or("size table overflow")?;
        if size > MAX_LOGICAL || end > size || limit > size || (self.table < end && self.at < limit)
        {
            return Err("record data and size table must be separate source ranges");
        }
        let minimum = u64::from(self.records)
            + u64::from(self.count()) * (u64::from(self.width) + u64::from(self.within) - 1);
        if self.length < minimum || self.length > u64::from(self.records) * u64::from(u32::MAX) {
            return Err("record area has an impossible length");
        }
        Ok(())
    }

    pub fn table_bytes(self) -> usize {
        self.records as usize * 4
    }

    fn count(self) -> u32 {
        (self.records - self.phase).div_ceil(self.stride)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub item: u32,
    pub value: u8,
}

/// Without keys the pattern is one literal. With keys there are 256
/// entries of exactly the field width, addressed by a linear envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    layout: Layout,
    patterns: Vec<u8>,
    keys: Vec<Key>,
}

impl Column {
    pub fn new(layout: Layout, patterns: Vec<u8>, keys: Vec<Key>) -> Result<Self> {
        layout.validate(MAX_LOGICAL)?;
        if patterns.len() != layout.width as usize * if keys.is_empty() { 1 } else { 256 } {
            return Err("incorrect column pattern size");
        }
        if !keys.is_empty()
            && (!(2..=MAX_KEYS).contains(&keys.len())
                || keys.last().unwrap().item >= layout.count()
                || keys.windows(2).any(|s| s[0].item >= s[1].item)
                || keys.iter().all(|k| k.value == keys[0].value))
        {
            return Err("invalid or constant column keys");
        }
        Ok(Self {
            layout,
            patterns,
            keys,
        })
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }
    pub fn patterns(&self) -> &[u8] {
        &self.patterns
    }
    pub fn keys(&self) -> &[Key] {
        &self.keys
    }

    pub fn value(&self, item: u32) -> Option<&[u8]> {
        if item >= self.layout.count() {
            return None;
        }
        Some(self.pattern(select(&self.keys, item)))
    }

    fn pattern(&self, index: u8) -> &[u8] {
        let n = self.layout.width as usize;
        let start = usize::from(index) * n;
        &self.patterns[start..start + n]
    }

    pub fn index(self, table: &[u8]) -> Result<Index> {
        let layout = self.layout;
        if table.len() != layout.table_bytes() {
            return Err("wrong column size table length");
        }
        let mut offsets = Vec::with_capacity(layout.count() as usize);
        let mut slots = Vec::with_capacity(offsets.capacity());
        let mut total = 0u64;
        for (i, &word) in table.as_chunks::<4>().0.iter().enumerate() {
            let size = u32::from_be_bytes(word);
            if size == 0 {
                return Err("empty record");
            }
            if i as u32 % layout.stride == layout.phase {
                if size < layout.within + u32::from(layout.width) {
                    return Err("record shorter than its field");
                }
                offsets.push(total + u64::from(layout.within));
                slots.push(select(&self.keys, slots.len() as u32));
            }
            total += u64::from(size);
        }
        if total != layout.length {
            return Err("size table does not cover the record area");
        }
        Ok(Index {
            column: self,
            offsets,
            slots,
        })
    }
}

// Interpolate in unsigned integer space. Hold end values, round to
// nearest and break exact half-way ties toward the even table index.
fn select(keys: &[Key], item: u32) -> u8 {
    let j = keys.partition_point(|k| k.item <= item);
    if j == 0 {
        return keys.first().map_or(0, |k| k.value);
    }
    let a = keys[j - 1];
    let Some(b) = keys.get(j) else { return a.value };
    let div = u64::from(b.item - a.item);
    let n = u64::from(a.value) * u64::from(b.item - item)
        + u64::from(b.value) * u64::from(item - a.item);
    let q = n / div;
    let twice = 2 * (n % div);
    (q + u64::from(twice > div || (twice == div && q % 2 == 1))) as u8
}

#[derive(Debug)]
pub struct Index {
    column: Column,
    offsets: Vec<u64>,
    slots: Vec<u8>,
}

impl Index {
    pub fn source_start(&self) -> u64 {
        self.column.layout.at
    }

    /// Absolute source positions, in order. Avoid scanning the gaps
    /// when checking a scattered update against an authenticated cache.
    pub fn fields(&self) -> impl ExactSizeIterator<Item = (u64, &[u8])> {
        self.offsets
            .iter()
            .zip(&self.slots)
            .map(|(&offset, &slot)| (self.source_start() + offset, self.column.pattern(slot)))
    }

    /// Patch only the overlap with this window of the record area.
    /// Windows may start or end in the middle of any field.
    pub fn apply(&self, offset: u64, bytes: &mut [u8]) {
        let width = u64::from(self.column.layout.width);
        let end = offset.saturating_add(bytes.len() as u64);
        let first = self.offsets.partition_point(|at| at + width <= offset);
        for (&at, &slot) in self.offsets[first..].iter().zip(&self.slots[first..]) {
            if at >= end {
                break;
            }
            let a = offset.max(at);
            let b = end.min(at + width);
            bytes[(a - offset) as usize..(b - offset) as usize]
                .copy_from_slice(&self.column.pattern(slot)[(a - at) as usize..(b - at) as usize]);
        }
    }
}
