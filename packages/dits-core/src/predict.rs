//! A shortlist of exact replay candidates. Sampling only chooses a predictor.
//! Every differing byte must subsequently be recorded and replay verified.

use crate::recipe::{Patch, Transform, MAX_LITERAL, MAX_PATCHES};

/// Samples start at offsets divisible by 12 (aligns 1/2/3/4 byte lanes).
/// Score a candidate by an estimate of its representation plus residual runs.
pub fn choose(base: &[u8], target: &[u8], logical_size: u64) -> Option<Transform> {
    if base.len() != target.len() || base.is_empty() || base.len() > 256 * 1024 {
        return None;
    }
    let mut candidate = Transform::Identity;
    let mut cost = estimate(base, target);
    if cost == 0 {
        return Some(candidate);
    }
    let mut trial = Vec::with_capacity(base.len());
    let mut consider = |model: Transform, overhead: usize| {
        trial.clear();
        trial.extend_from_slice(base);
        if model.apply(0, &mut trial).is_err() {
            return;
        }
        let extra = (overhead as u64 * base.len() as u64).div_ceil(logical_size.max(1)) as usize;
        let score = estimate(&trial, target) + extra;
        if score < cost {
            cost = score;
            candidate = model;
        }
    };

    // Estimate the most frequent signed offset from unsaturated samples.
    let mut counts = [0u32; 511];
    for (&a, &b) in base.iter().zip(target) {
        if b != 0 && b != 255 {
            counts[255 + b as usize - a as usize] += 1;
        }
    }
    let delta = counts
        .iter()
        .enumerate()
        .max_by_key(|(_, n)| *n)
        .map_or(0, |(i, _)| i as i16 - 255);
    if delta != 0 {
        consider(
            Transform::Add {
                delta,
                period: 1,
                active: 1,
            },
            18,
        );
        consider(
            Transform::Add {
                delta,
                period: 4,
                active: 3,
            },
            18,
        );
    }

    // Estimate a PCM gain with integer least squares. Ignore clipped
    // observations and test the adjacent Q16 values to absorb rounding.
    if logical_size.is_multiple_of(2) && base.len().is_multiple_of(2) {
        let (mut xy, mut xx) = (0i128, 0i128);
        for (a, b) in base
            .as_chunks::<2>()
            .0
            .iter()
            .zip(target.as_chunks::<2>().0)
        {
            let x = i128::from(i16::from_le_bytes(*a));
            let y = i128::from(i16::from_le_bytes(*b));
            if (-32767..32767).contains(&y) {
                xy += x * y;
                xx += x * x;
            }
        }
        if xx > 0 {
            let q = ((65536 * xy + xx / 2).div_euclid(xx)).clamp(-16 * 65536, 16 * 65536) as i32;
            for value in [q, q - 1, q + 1] {
                consider(Transform::Gain(value), 4);
            }
        }
    }

    // For a fixed lane and input value, the modal output independently
    // minimizes the number of literal exceptions on the sample.
    for lanes in 1..=4 {
        let mut tables = Vec::new();
        for lane in 0..lanes {
            let mut histogram = vec![0u32; 65536];
            let mut table = std::array::from_fn(|i| i as u8);
            for i in (lane..base.len()).step_by(lanes) {
                let row = &mut histogram[base[i] as usize * 256..];
                let value = target[i] as usize;
                row[value] += 1;
                let best = &mut table[base[i] as usize];
                if row[value] > row[*best as usize] {
                    *best = target[i];
                }
            }
            tables.push(table);
        }
        consider(Transform::Tables(tables), 1 + lanes * 256);
    }
    // Incompressible or poorly related exports should take the normal CDC
    // path without a second full pass. This is a space heuristic only.
    (cost < base.len() / 2).then_some(candidate)
}

fn estimate(a: &[u8], b: &[u8]) -> usize {
    let mut cost = 0;
    let mut different = false;
    for (left, right) in a.iter().zip(b) {
        if left != right {
            cost += if different { 1 } else { 4 };
        }
        different = left != right;
    }
    cost
}

/// Streaming, bounded run encoder. If the budget is exceeded the caller
/// abandons the candidate without having published any of its bytes.
#[derive(Default)]
pub struct Corrections {
    patches: Vec<Patch>,
    cursor: u64,
    literal: usize,
}

impl Corrections {
    pub fn extend(&mut self, predicted: &[u8], target: &[u8], budget: usize) -> bool {
        if predicted.len() != target.len() {
            return false;
        }
        let Some(next) = self.cursor.checked_add(target.len() as u64) else {
            return false;
        };
        let start = self.cursor;
        self.cursor = next;
        if predicted == target {
            return true;
        }
        let mut i = 0;
        while i < target.len() {
            if predicted[i] == target[i] {
                i += 1;
                continue;
            }
            let at = start + i as u64;
            let begin = i;
            // An equal gap of three bytes is no more expensive than opening
            // another run within this window.
            while i < target.len() && predicted[i] != target[i] {
                i += 1;
            }
            let gap = self.patches.last().map(|p| at - p.at - p.remove);
            let merge = gap.is_some_and(|n| n <= 3 && n <= begin as u64);
            let left = if merge {
                begin - gap.unwrap() as usize
            } else {
                begin
            };
            self.literal += i - left;
            if self.literal > MAX_LITERAL || self.literal + 3 * self.patches.len() > budget {
                return false;
            }
            if merge {
                let last = self.patches.last_mut().unwrap();
                last.data.extend_from_slice(&target[left..i]);
                last.remove += (i - left) as u64;
            } else {
                if self.patches.len() >= MAX_PATCHES {
                    return false;
                }
                self.patches.push(Patch {
                    at,
                    remove: (i - begin) as u64,
                    data: target[begin..i].to_vec(),
                });
            }
        }
        true
    }

    pub fn finish(self) -> Vec<Patch> {
        self.patches
    }
}

/// Fit a clamped brightness adjustment without guessing a format. A change
/// to 255 gives a lower bound on the offset, a change to 0 an upper bound.
/// An interior observation fixes it. Unchanged saturated values can be in
/// either the active or the inactive part of a frame.
pub struct OffsetFit {
    size: u64,
    cursor: u64,
    begin: Option<u64>,
    end: u64,
    gap: Option<u64>,
    low: i16,
    high: i16,
    periodic: Option<Vec<(u64, u64)>>,
}

impl OffsetFit {
    pub fn new(size: u64) -> Self {
        Self {
            size,
            cursor: 0,
            begin: None,
            end: 0,
            gap: None,
            low: -255,
            high: 255,
            periodic: None,
        }
    }

    fn observe(&mut self, x: u8, y: u8) -> bool {
        let delta = i16::from(y) - i16::from(x);
        if y != 0 {
            self.low = self.low.max(delta);
        }
        if y != 255 {
            self.high = self.high.min(delta);
        }
        self.low <= self.high
    }

    /// Reject unrelated samples before starting an exhaustive search.
    /// Samples may be disjoint, so this only constrains the offset.
    pub fn plausible(base: &[u8], target: &[u8]) -> bool {
        let mut test = Self::new(0);
        base.len() == target.len()
            && base
                .iter()
                .zip(target)
                .all(|(&a, &b)| a == b || test.observe(a, b))
    }

    /// Infer common planar luma layouts by bounding the first active
    /// interval and the start of the second one. Limit the search near
    /// the observed edge. Rejecting a candidate just loses an optimization.
    fn periods(&self, second: u64, gap: u64) -> Vec<(u64, u64)> {
        let mut choices = Vec::new();
        if self.begin != Some(0) {
            return choices;
        }
        for period in (gap + 1).max(second.saturating_sub(64))..=second {
            if !self.size.is_multiple_of(period) {
                continue;
            }
            for (num, den) in [(2, 3), (1, 2), (1, 3), (3, 4)] {
                let ratio = period * num;
                let active = ratio / den;
                if ratio.is_multiple_of(den)
                    && (self.end..=gap).contains(&active)
                    && second - period < active
                {
                    choices.push((period, active));
                }
            }
        }
        choices
    }

    /// Consume contiguous bytes. Once false is returned discard this fit.
    pub fn extend(&mut self, base: &[u8], target: &[u8]) -> bool {
        let at = self.cursor;
        if base.len() != target.len() || base.len() as u64 > self.size - at {
            return false;
        }
        self.cursor += base.len() as u64;
        if self.periodic.is_none() && base == target {
            if self.begin.is_some() && self.gap.is_none() {
                let clipped = if self.low > 0 { 255 } else { 0 };
                if let Some(n) = base.iter().position(|&x| x != clipped) {
                    self.gap = Some(at + n as u64);
                }
            }
            return true;
        }
        for (i, (&x, &y)) in base.iter().zip(target).enumerate() {
            let pos = at + i as u64;
            if x == y {
                if self.begin.is_none() || (x == 255 && self.low > 0) || (x == 0 && self.high < 0) {
                    continue;
                }
                self.gap.get_or_insert(pos);
            } else {
                if !self.observe(x, y) {
                    return false;
                }
                self.begin.get_or_insert(pos);
                if self.periodic.is_none() {
                    if let Some(gap) = self.gap {
                        self.periodic = Some(self.periods(pos, gap));
                    }
                }
                self.end = pos + 1;
            }
            if let Some(choices) = &mut self.periodic {
                choices.retain(|&(period, active)| (pos % period < active) == (x != y));
                if choices.is_empty() {
                    return false;
                }
            }
        }
        true
    }

    pub fn finish(self) -> Option<Transform> {
        if self.cursor != self.size {
            return None;
        }
        let begin = self.begin?;
        let delta = if self.low > 0 { self.low } else { self.high };
        if let Some(choices) = self.periodic {
            let &(period, active) = choices.first()?;
            return Some(Transform::Add {
                delta,
                period,
                active,
            });
        }
        if begin == 0 && self.end == self.size {
            Some(Transform::Add {
                delta,
                period: 1,
                active: 1,
            })
        } else {
            Some(Transform::Region {
                delta,
                begin,
                length: self.end - begin,
                period: 1,
                active: 1,
            })
        }
    }
}
