//! A local verification index for many tiny, scattered field changes.
//!
//! Keep the aligned BLAKE3 chunks containing the selected fields and
//! a covering set of complete subtrees for the gaps. All operations use
//! the official library in ordinary, unkeyed file-hashing mode. Reproduce
//! the committed source ID before using any cached data (including the
//! record size table). See ADR 0008 for the trust boundary.
use blake3::hazmat::{
    merge_subtrees_non_root, merge_subtrees_root, ChainingValue, HasherExt, Mode,
};

use crate::{column::Column, recipe::MAX_LOGICAL, Hash};

type Result<T> = std::result::Result<T, &'static str>;
pub type Value = ChainingValue;

pub const CHUNK: u64 = blake3::CHUNK_LEN as u64;
pub const MAX_WINDOWS: usize = 1 << 20;
pub const MAX_RETAINED: usize = 1 << 30;
pub const MAX_SIBLINGS: usize = 1 << 24;

#[derive(Clone, Debug)]
struct Window {
    start: u64,
    end: u64,
    position: usize,
}

#[derive(Clone, Debug)]
pub struct Plan {
    size: u64,
    windows: Vec<Window>,
    retained: usize,
}

impl Plan {
    pub fn new(size: u64) -> Result<Self> {
        if !(CHUNK + 1..=MAX_LOGICAL).contains(&size) {
            return Err("field verification requires more than 1 KiB and at most 16 TiB");
        }
        Ok(Self {
            size,
            windows: Vec::new(),
            retained: 0,
        })
    }

    /// Supply spans in file order. Keep their enclosing input chunks.
    /// Merge adjacent and overlapping chunks to obtain one canonical list.
    pub fn include(&mut self, offset: u64, length: u64) -> Result<()> {
        if length == 0 || offset >= self.size || length > self.size - offset {
            return Err("invalid field verification span");
        }
        let start = offset / CHUNK * CHUNK;
        let end = (offset + length).next_multiple_of(CHUNK).min(self.size);
        if let Some(previous) = self.windows.last_mut() {
            if start < previous.start {
                return Err("unordered field verification spans");
            }
            if start <= previous.end {
                let extra = end.saturating_sub(previous.end);
                if extra > (MAX_RETAINED - self.retained) as u64 {
                    return Err("field index data exceeds 1 GiB");
                }
                self.retained += extra as usize;
                previous.end = previous.end.max(end);
                return Ok(());
            }
        }
        if self.windows.len() >= MAX_WINDOWS || end - start > (MAX_RETAINED - self.retained) as u64
        {
            return Err("too many field verification spans or data exceeds 1 GiB");
        }
        self.windows.push(Window {
            start,
            end,
            position: self.retained,
        });
        self.retained += (end - start) as usize;
        Ok(())
    }

    pub fn size(&self) -> u64 {
        self.size
    }
    pub fn retained(&self) -> usize {
        self.retained
    }
    pub fn windows(&self) -> impl ExactSizeIterator<Item = (u64, u64)> + '_ {
        self.windows.iter().map(|w| (w.start, w.end - w.start))
    }
    fn locate(&self, offset: u64) -> Result<(usize, usize)> {
        let i = self.windows.partition_point(|w| w.end <= offset);
        let w = self
            .windows
            .get(i)
            .filter(|w| w.start <= offset)
            .ok_or("field is outside retained chunks")?;
        Ok((
            w.position + (offset - w.start) as usize,
            (w.end - offset) as usize,
        ))
    }

    fn range(&self, offset: u64, length: usize) -> Result<std::ops::Range<usize>> {
        let (at, available) = self.locate(offset)?;
        if length > available {
            return Err("field exceeds a retained span");
        }
        Ok(at..at + length)
    }
}

/// Stream construction of the cached ranges and the siblings between
/// them. The gaps are partitioned into maximal aligned subtrees. Only
/// the final subtree on the right edge can have an incomplete last level.
pub struct Builder {
    plan: Plan,
    data: Vec<u8>,
    siblings: Vec<Value>,
    window: usize,
    position: u64,
    gap_end: u64,
    current: blake3::Hasher,
}

impl Builder {
    pub fn new(plan: Plan) -> Result<Self> {
        if plan.windows.is_empty() {
            return Err("empty field index");
        }
        let mut data = Vec::new();
        data.try_reserve_exact(plan.retained)
            .map_err(|_| "insufficient memory for field data")?;
        Ok(Self {
            plan,
            data,
            siblings: Vec::new(),
            window: 0,
            position: 0,
            gap_end: 0,
            current: blake3::Hasher::new(),
        })
    }

    pub fn extend(&mut self, mut input: &[u8]) -> Result<()> {
        if input.len() as u64 > self.plan.size - self.position {
            return Err("field index input too long");
        }
        while !input.is_empty() {
            let next = self.plan.windows.get(self.window);
            if let Some(span) = next.filter(|s| s.start <= self.position) {
                let n = (span.end - self.position).min(input.len() as u64) as usize;
                self.data.extend_from_slice(&input[..n]);
                input = &input[n..];
                self.position += n as u64;
                if self.position == span.end {
                    self.window += 1;
                }
                continue;
            }
            if self.gap_end <= self.position {
                let end = next.map_or(self.plan.size, |s| s.start);
                let remaining = end - self.position;
                let aligned = if self.position == 0 {
                    u64::MAX
                } else {
                    1 << self.position.trailing_zeros()
                };
                let width = if end == self.plan.size {
                    aligned.min(remaining)
                } else {
                    aligned.min(1u64 << remaining.ilog2())
                };
                self.gap_end = self.position + width;
                self.current = blake3::Hasher::new();
                self.current.set_input_offset(self.position);
            }
            let n = (self.gap_end - self.position).min(input.len() as u64) as usize;
            self.current.update(&input[..n]);
            self.position += n as u64;
            input = &input[n..];
            if self.position == self.gap_end {
                if self.siblings.len() >= MAX_SIBLINGS {
                    return Err("too many field index siblings");
                }
                self.siblings.push(self.current.finalize_non_root());
            }
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Index> {
        if self.position != self.plan.size {
            return Err("incomplete field index input");
        }
        Index::from_parts(self.plan, self.data, self.siblings)
    }
}

pub struct Index {
    plan: Plan,
    data: Vec<u8>,
    siblings: Vec<Value>,
}

/// Traverse strictly in source order. Cost depends on the retained
/// bytes and the number of intervening aligned subtrees.
struct Walker<'a> {
    windows: &'a [Window],
    data: &'a [u8],
    siblings: &'a [Value],
}

impl Walker<'_> {
    fn node(&mut self, start: u64, end: u64) -> Result<Value> {
        while self.windows.first().is_some_and(|w| w.end <= start) {
            self.windows = &self.windows[1..];
        }
        let Some(w) = self.windows.first().filter(|w| w.start < end) else {
            let (value, rest) = self
                .siblings
                .split_first()
                .ok_or("missing field index sibling")?;
            self.siblings = rest;
            return Ok(*value);
        };
        if w.start <= start && w.end >= end {
            let a = w.position + (start - w.start) as usize;
            let b = w.position + (end - w.start) as usize;
            return Ok(blake3::Hasher::new()
                .set_input_offset(start)
                .update(&self.data[a..b])
                .finalize_non_root());
        }
        if end - start <= CHUNK {
            return Err("unaligned field verification data");
        }
        let middle = start + (end - start).next_power_of_two() / 2;
        let left = self.node(start, middle)?;
        let right = self.node(middle, end)?;
        Ok(merge_subtrees_non_root(&left, &right, Mode::Hash))
    }
}

impl Index {
    pub fn from_parts(plan: Plan, data: Vec<u8>, siblings: Vec<Value>) -> Result<Self> {
        if plan.windows.is_empty() || plan.retained != data.len() || siblings.len() > MAX_SIBLINGS {
            return Err("invalid field index lengths");
        }
        Ok(Self {
            plan,
            data,
            siblings,
        })
    }
    pub fn plan(&self) -> &Plan {
        &self.plan
    }
    pub fn parts(&self) -> (&[u8], &[Value]) {
        (&self.data, &self.siblings)
    }
    pub fn hash(&self) -> Result<Hash> {
        let mut walk = Walker {
            windows: &self.plan.windows,
            data: &self.data,
            siblings: &self.siblings,
        };
        let half = self.plan.size.next_power_of_two() / 2;
        let a = walk.node(0, half)?;
        let b = walk.node(half, self.plan.size)?;
        if !walk.siblings.is_empty() {
            return Err("extra field index sibling");
        }
        Ok(Hash::from_bytes(
            *merge_subtrees_root(&a, &b, Mode::Hash).as_bytes(),
        ))
    }
    pub fn authenticate(self, expected: Hash) -> Result<Checked> {
        if self.hash()? != expected {
            return Err("field index does not match the recorded content ID");
        }
        Ok(Checked(self))
    }
}

/// Source-authenticated retained data. Gaps are unavailable, never
/// implicitly zero. A column assignment must fit entirely in this cache.
pub struct Checked(Index);

impl Checked {
    pub fn index(&self) -> &Index {
        &self.0
    }
    pub fn size(&self) -> u64 {
        self.0.plan.size
    }
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if offset >= self.size() || buf.is_empty() {
            return Ok(0);
        }
        let (at, avail) = self.0.plan.locate(offset)?;
        let n = avail.min(buf.len());
        buf[..n].copy_from_slice(&self.0.data[at..at + n]);
        Ok(n)
    }

    /// The enclosing assembly must separately be checked for identity
    /// copies everywhere outside this column. The authenticated table
    /// fixes both the number of assignments and their exact positions.
    pub fn assign(&mut self, column: Column) -> Result<Hash> {
        let layout = column.layout();
        layout.validate(self.size())?;
        let table = self.0.plan.range(layout.table, layout.table_bytes())?;
        let index = column.index(&self.0.data[table])?;
        let mut windows = self.0.plan.windows.iter();
        let mut current = windows.next();
        // Authenticate the entire footprint before changing any bytes.
        for (at, value) in index.fields() {
            while current.is_some_and(|w| w.end <= at) {
                current = windows.next();
            }
            if !current.is_some_and(|w| w.start <= at && at + value.len() as u64 <= w.end) {
                return Err("column exceeds field index coverage");
            }
        }
        for span in &self.0.plan.windows {
            let start = span.start.max(layout.at);
            let end = span.end.min(layout.at + layout.length);
            if start < end {
                let a = span.position + (start - span.start) as usize;
                let b = span.position + (end - span.start) as usize;
                index.apply(start - layout.at, &mut self.0.data[a..b]);
            }
        }
        self.0.hash()
    }
}
