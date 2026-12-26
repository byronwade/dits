//! Repeated small operations at irregular offsets. One pattern or LUT is
//! shared by all sites, e.g. quantization tables in variable-length frames.
//! Validate the ordered list once. An arbitrary read only visits overlaps.

use crate::recipe::{MAX_BLOCKS, MAX_BLOCK_SIZE, MAX_LOGICAL};

type Result<T> = std::result::Result<T, &'static str>;
pub const MAX_PATTERN: usize = 65536;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sites {
    width: u32,
    offsets: Vec<u64>,
    pattern: Vec<u8>,
    lookup: bool,
}

impl Sites {
    /// Overwrite at each offset with the same bytes.
    pub fn replace(offsets: Vec<u64>, pattern: Vec<u8>) -> Result<Self> {
        if pattern.len() > MAX_PATTERN {
            return Err("site pattern too long");
        }
        Self::new(pattern.len() as u32, offsets, pattern, false)
    }

    /// Substitute each byte independently within the designated ranges.
    pub fn map(width: u32, offsets: Vec<u64>, lut: [u8; 256]) -> Result<Self> {
        Self::new(width, offsets, lut.to_vec(), true)
    }

    fn new(width: u32, offsets: Vec<u64>, pattern: Vec<u8>, lookup: bool) -> Result<Self> {
        if !(1..=MAX_BLOCK_SIZE).contains(&width) || !(1..=MAX_BLOCKS).contains(&offsets.len()) {
            return Err("invalid site count or width");
        }
        let mut end = 0;
        for &at in &offsets {
            if at < end || at > MAX_LOGICAL - u64::from(width) {
                return Err("overlapping or out-of-bounds sites");
            }
            end = at + u64::from(width);
        }
        Ok(Self {
            width,
            offsets,
            pattern,
            lookup,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn offsets(&self) -> &[u64] {
        &self.offsets
    }

    pub fn is_lookup(&self) -> bool {
        self.lookup
    }

    pub fn pattern(&self) -> &[u8] {
        &self.pattern
    }

    pub fn end(&self) -> u64 {
        self.offsets[self.offsets.len() - 1] + u64::from(self.width)
    }

    fn first(&self, offset: u64) -> usize {
        self.offsets
            .partition_point(|at| *at + u64::from(self.width) <= offset)
    }

    pub fn overlaps(&self, begin: u64, end: u64) -> bool {
        begin < end
            && self
                .offsets
                .get(self.first(begin))
                .is_some_and(|at| *at < end)
    }

    pub(crate) fn apply(&self, offset: u64, bytes: &mut [u8]) {
        let end = offset.saturating_add(bytes.len() as u64);
        for &at in &self.offsets[self.first(offset)..] {
            if at >= end {
                break;
            }
            let start = at.max(offset);
            let stop = (at + u64::from(self.width)).min(end);
            let target = &mut bytes[(start - offset) as usize..(stop - offset) as usize];
            if self.lookup {
                for sample in target {
                    *sample = self.pattern[usize::from(*sample)];
                }
            } else {
                target.copy_from_slice(&self.pattern[(start - at) as usize..(stop - at) as usize]);
            }
        }
    }

    pub(crate) fn then(&self, next: &Self) -> Option<Self> {
        if self.width != next.width || self.offsets != next.offsets {
            return None;
        }
        if !next.lookup {
            return Some(next.clone());
        }
        let mut combined = self.clone();
        for x in &mut combined.pattern {
            *x = next.pattern[*x as usize];
        }
        Some(combined)
    }
}
