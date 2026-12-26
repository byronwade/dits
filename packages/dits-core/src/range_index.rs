//! A disposable outboard tree for the **ordinary** file BLAKE3 digest.
//! All hashing, input offsets and merges use the official library. A proof
//! consists of the unchanged siblings of a set of aligned 4 MiB subtrees.
//! The last subtree can be shorter. Never use a proof until it has been
//! checked against the *old* recorded root and the old affected bytes.
//!
//! See ADR 0008. This is neither a new content ID nor a media representation.
use std::collections::BTreeSet;

use blake3::hazmat::{
    merge_subtrees_non_root, merge_subtrees_root, ChainingValue, HasherExt, Mode,
};

use crate::{
    recipe::{Edit, Transform, MAX_LOGICAL},
    Hash,
};

pub const WIDTH: u64 = 4 << 20;
pub const MAX_TOUCHED: usize = 4096;
pub type Value = ChainingValue;
type Result<T> = std::result::Result<T, &'static str>;

pub fn leaf_count(size: u64) -> Result<u32> {
    if !(WIDTH + 1..=MAX_LOGICAL).contains(&size) {
        return Err("range verification requires more than 4 MiB and at most 16 TiB");
    }
    Ok(size.div_ceil(WIDTH) as u32)
}

/// Slot zero is the root, which is already in the manifest. The remaining
/// slots are the non-root nodes in pre-order, numbered from one. A subtree
/// of k leaves always occupies 2k-1 consecutive slots.
#[derive(Clone, Copy)]
struct Span {
    slot: u32,
    first: u32,
    count: u32,
}

impl Span {
    fn root(count: u32) -> Self {
        Self {
            slot: 0,
            first: 0,
            count,
        }
    }

    fn split(self) -> (Self, Self) {
        debug_assert!(self.count >= 2);
        let left = self.count.next_power_of_two() / 2;
        let a = Self {
            slot: self.slot + 1,
            first: self.first,
            count: left,
        };
        let b = Self {
            slot: self.slot + 2 * left,
            first: self.first + left,
            count: self.count - left,
        };
        (a, b)
    }

    fn full(self, leaves: &[Value], out: &mut [Value]) -> Value {
        let value = if self.count == 1 {
            leaves[self.first as usize]
        } else {
            let (a, b) = self.split();
            merge_subtrees_non_root(&a.full(leaves, out), &b.full(leaves, out), Mode::Hash)
        };
        out[self.slot as usize - 1] = value;
        value
    }
}

fn root(left: &Value, right: &Value) -> Hash {
    Hash::from_bytes(*merge_subtrees_root(left, right, Mode::Hash).as_bytes())
}

/// Checked one-pass construction. No input buffer must be retained. Compare
/// the resulting root with the separately verified content ID before use.
pub struct Builder {
    size: u64,
    position: u64,
    leaves: Vec<Value>,
    current: blake3::Hasher,
}

pub struct Index {
    pub hash: Hash,
    pub values: Vec<Value>,
}

impl Builder {
    pub fn new(size: u64) -> Result<Self> {
        leaf_count(size)?;
        Ok(Self {
            size,
            position: 0,
            leaves: Vec::new(),
            current: blake3::Hasher::new(),
        })
    }

    pub fn extend(&mut self, mut data: &[u8]) -> Result<()> {
        if data.len() as u64 > self.size - self.position {
            return Err("index input too long");
        }
        while !data.is_empty() {
            let available = WIDTH - self.position % WIDTH;
            let n = available.min(data.len() as u64) as usize;
            self.current.update(&data[..n]);
            self.position += n as u64;
            data = &data[n..];
            if self.position.is_multiple_of(WIDTH) || self.position == self.size {
                self.leaves.push(self.current.finalize_non_root());
                self.current = blake3::Hasher::new();
                self.current.set_input_offset(self.position / WIDTH * WIDTH);
            }
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Index> {
        let count = leaf_count(self.size)?;
        if self.position != self.size || self.leaves.len() != count as usize {
            return Err("index input too short");
        }
        let (a, b) = Span::root(count).split();
        let mut values = vec![[0; 32]; 2 * (count as usize - 1)];
        let hash = root(
            &a.full(&self.leaves, &mut values),
            &b.full(&self.leaves, &mut values),
        );
        Ok(Index { hash, values })
    }
}

/// A read plan can be derived only from a program whose unchanged bytes
/// provably retain both their positions and their contents.
pub struct Plan {
    size: u64,
    tree: Span,
    changed: Vec<u32>,
}

pub struct Update {
    pub hash: Hash,
    /// New values in increasing slot order, excluding the root itself.
    pub replacements: Vec<(u32, Value)>,
}

#[derive(Clone, Copy, Debug)]
pub enum Need {
    /// Fetch the value in this non-root slot from the original proof.
    Sibling(u32),
    /// Supply the complete aligned byte range, then call hash_leaf.
    Bytes { offset: u64, length: usize },
}

impl Plan {
    pub fn new(size: u64, edit: &Edit) -> Result<Self> {
        let count = leaf_count(size)?;
        if edit.output_size()? != size || edit.length != size || edit.start != 0 || edit.repeat != 1
        {
            return Err("indexed edits require the complete unchanged-length source");
        }
        let mut changed = BTreeSet::new();
        let mut mark = |begin: u64, length: u64| -> Result<()> {
            let end = begin + length;
            for index in begin / WIDTH..end.div_ceil(WIDTH) {
                changed.insert(index as u32);
                if changed.len() > MAX_TOUCHED {
                    return Err("too many affected verification blocks");
                }
            }
            Ok(())
        };
        match &edit.transform {
            Transform::Identity => {}
            Transform::Strided(l) if l.span() != (0, size) => {
                let (begin, end) = l.span();
                mark(begin, end - begin)?;
            }
            Transform::Lighting(l) if l.span() != (0, size) => {
                let (begin, end) = l.span();
                mark(begin, end - begin)?;
            }
            Transform::Sites(sites) => {
                for at in sites.offsets() {
                    mark(*at, u64::from(sites.width()))?;
                }
            }
            Transform::Region { begin, length, .. } | Transform::Words { begin, length, .. }
                if *length < size =>
            {
                mark(*begin, *length)?
            }
            _ => {
                return Err(
                    "indexed edits need a local --within interval or equal-length corrections",
                )
            }
        }
        for patch in &edit.patches {
            if patch.remove != patch.data.len() as u64 {
                return Err("indexed edits cannot shift bytes");
            }
            mark(patch.at, patch.remove)?;
        }
        if changed.is_empty() {
            return Err("no affected verification blocks");
        }
        Ok(Self {
            size,
            tree: Span::root(count),
            changed: changed.into_iter().collect(),
        })
    }

    pub fn touched(&self) -> usize {
        self.changed.len()
    }

    /// Sorted, unique leaf numbers. All bytes outside those leaves are
    /// provably position-preserving identity operations.
    pub fn indices(&self) -> &[u32] {
        &self.changed
    }

    /// Sum the lengths of the touched leaves, counting the tail exactly.
    pub fn affected_bytes(&self) -> u64 {
        self.changed
            .iter()
            .map(|&i| WIDTH.min(self.size - u64::from(i) * WIDTH))
            .sum()
    }

    /// Request the minimal unchanged frontier, plus each changed leaf once.
    /// Use the same sibling values for the old and new proofs.
    pub fn evaluate<E>(
        &self,
        mut read: impl FnMut(Need) -> std::result::Result<Value, E>,
    ) -> std::result::Result<Update, E> {
        let (left, right) = self.tree.split();
        let mut replacements = Vec::new();
        let a = self.subtree(left, &mut read, &mut replacements)?;
        let b = self.subtree(right, &mut read, &mut replacements)?;
        Ok(Update {
            hash: root(&a, &b),
            replacements,
        })
    }

    fn subtree<E>(
        &self,
        node: Span,
        read: &mut impl FnMut(Need) -> std::result::Result<Value, E>,
        out: &mut Vec<(u32, Value)>,
    ) -> std::result::Result<Value, E> {
        let index = self.changed.partition_point(|&i| i < node.first);
        if self
            .changed
            .get(index)
            .is_none_or(|i| *i >= node.first + node.count)
        {
            return read(Need::Sibling(node.slot));
        }
        let pos = out.len();
        out.push((node.slot, [0; 32]));
        let value = if node.count == 1 {
            let offset = u64::from(node.first) * WIDTH;
            read(Need::Bytes {
                offset,
                length: (self.size - offset).min(WIDTH) as usize,
            })?
        } else {
            let (a, b) = node.split();
            merge_subtrees_non_root(
                &self.subtree(a, read, out)?,
                &self.subtree(b, read, out)?,
                Mode::Hash,
            )
        };
        out[pos].1 = value;
        Ok(value)
    }
}

/// Use the true byte offset even when a repeated frame is physically stored
/// once. Identical data at two offsets need not give the same internal value.
pub fn hash_leaf(size: u64, offset: u64, data: &[u8]) -> Result<Value> {
    leaf_count(size)?;
    if offset >= size
        || !offset.is_multiple_of(WIDTH)
        || data.len() as u64 != (size - offset).min(WIDTH)
    {
        return Err("incorrect verification range");
    }
    Ok(blake3::Hasher::new()
        .set_input_offset(offset)
        .update(data)
        .finalize_non_root())
}
