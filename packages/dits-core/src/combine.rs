//! Compare both orders of two independently authored operations, and
//! compare their composition with a three-way merge of fixed-size units.
//! These are observations on the actual bytes, never a codec safety claim.

use crate::{
    recipe::{Edit, Recipe, MAX_LOGICAL, MAX_PATH, MAX_RECIPE},
    Hash, Hasher,
};

type Result<T> = std::result::Result<T, &'static str>;

/// A bounded immutable reference to one existing direct edit, interpreted
/// over a new input. A reference to another Reapply is not a direct edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reapply {
    pub manifest: Hash,
    pub path: String,
    pub size: u64,
    pub operation: Hash,
    pub encoded_size: u32,
}

impl Reapply {
    pub fn output_size(&self) -> Result<u64> {
        if self.path.is_empty()
            || self.path.len() > MAX_PATH
            || !(1..=MAX_LOGICAL).contains(&self.size)
            || !(1..=MAX_RECIPE).contains(&(self.encoded_size as usize))
        {
            return Err("invalid reapplied edit descriptor");
        }
        Ok(self.size)
    }

    /// Validate the operation body before replacing its original source.
    /// Only one direct kind-2 recipe can be referenced. Its path, original
    /// span and output length must exactly match the descriptor.
    pub fn bind(&self, bytes: &[u8]) -> Result<Edit> {
        self.output_size()?;
        if bytes.len() != self.encoded_size as usize || Hasher::hash(bytes) != self.operation {
            return Err("mismatched edit operation");
        }
        let Recipe::Edit(mut edit) = Recipe::decode(bytes)? else {
            return Err("expected one direct edit");
        };
        if edit.path != self.path {
            return Err("different operation path");
        }
        Aligned::new(&edit, self.size)?;
        edit.manifest = self.manifest;
        Ok(edit)
    }
}

/// Proof of position preservation. No implicit change of coordinates is
/// allowed. Complete sample boundaries are checked again on partial reads.
pub struct Aligned<'a>(&'a Edit);

impl<'a> Aligned<'a> {
    pub fn new(edit: &'a Edit, size: u64) -> Result<Self> {
        if edit.output_size()? != size
            || edit.start != 0
            || edit.length != size
            || edit.repeat != 1
            || edit.patches.iter().any(|p| p.remove != p.data.len() as u64)
        {
            return Err("the edit must preserve all byte positions");
        }
        Ok(Self(edit))
    }

    pub fn apply(&self, offset: u64, bytes: &mut [u8]) -> Result<()> {
        let end = offset
            .checked_add(bytes.len() as u64)
            .filter(|&n| n <= self.0.length)
            .ok_or("effect outside source")?;
        self.0.transform.apply(offset, bytes)?;
        let patches = &self.0.patches;
        let first = patches.partition_point(|p| p.at + p.remove <= offset);
        for p in patches[first..].iter().take_while(|p| p.at < end) {
            let lo = p.at.max(offset);
            let hi = (p.at + p.remove).min(end);
            bytes[(lo - offset) as usize..(hi - offset) as usize]
                .copy_from_slice(&p.data[(lo - p.at) as usize..(hi - p.at) as usize]);
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Comparison {
    pub examined_bytes: u64,
    pub left_units: u64,
    pub right_units: u64,
    pub shared_units: u64,
    pub order_conflicts: u64,
    pub three_way_conflicts: u64,
    pub first_order_conflict: Option<u64>,
    pub first_three_way_conflict: Option<u64>,
}

pub struct Window<'a> {
    pub base: &'a [u8],
    pub left: &'a [u8],
    pub right: &'a [u8],
    pub left_then_right: &'a [u8],
    pub right_then_left: &'a [u8],
}

impl Comparison {
    /// A safe three-way result must keep the only changed value (or the
    /// common value if both agree), and both operation orders must produce
    /// that exact result. Unit width is measured in bytes.
    pub fn observe<'a>(&mut self, offset: u64, unit: usize, data: Window<'a>) -> Result<()> {
        let Window {
            base,
            left,
            right,
            left_then_right: lr,
            right_then_left: rl,
        } = data;
        let n = base.len();
        if !matches!(unit, 1 | 2 | 4 | 8 | 16)
            || !offset.is_multiple_of(unit as u64)
            || !n.is_multiple_of(unit)
            || [left, right, lr, rl].iter().any(|s| s.len() != n)
            || offset
                .checked_add(n as u64)
                .is_none_or(|end| end > MAX_LOGICAL)
        {
            return Err("comparison needs complete aligned units");
        }
        self.examined_bytes = self
            .examined_bytes
            .checked_add(n as u64)
            .filter(|&v| v <= MAX_LOGICAL)
            .ok_or("comparison too large")?;
        if base == left && base == right && base == lr && base == rl {
            return Ok(());
        }
        for i in (0..n).step_by(unit) {
            let get = |s: &'a [u8]| &s[i..i + unit];
            let (b, l, r, lr, rl) = (get(base), get(left), get(right), get(lr), get(rl));
            self.left_units += u64::from(l != b);
            self.right_units += u64::from(r != b);
            self.shared_units += u64::from(l != b && r != b);
            let at = offset + i as u64;
            if lr != rl {
                self.order_conflicts += 1;
                self.first_order_conflict.get_or_insert(at);
            }
            let unique = if l == b {
                Some(r)
            } else if r == b || l == r {
                Some(l)
            } else {
                None
            };
            if lr != rl || unique != Some(lr) {
                self.three_way_conflicts += 1;
                self.first_three_way_conflict.get_or_insert(at);
            }
        }
        Ok(())
    }
}
