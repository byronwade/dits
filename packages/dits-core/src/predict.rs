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

    // Estimate PCM gain from independently aligned windows. A WAV
    // header or footer can skew the combined least-squares estimate by
    // many Q16 steps even if every actual sample fits exactly. Use both
    // the median window and the whole sample and pay for all exceptions.
    if logical_size.is_multiple_of(2) && base.len().is_multiple_of(2) {
        let mut values = Vec::new();
        let estimate = |xy: i128, xx: i128| {
            ((65536 * xy + xx / 2).div_euclid(xx)).clamp(-16 * 65536, 16 * 65536) as i32
        };
        let mut total = (0, 0);
        let span = base.len().div_ceil(14).max(64) * 2;
        for (left, right) in base.chunks(span).zip(target.chunks(span)) {
            let (mut xy, mut xx) = (0i128, 0i128);
            for (a, b) in left.as_chunks::<2>().0.iter().zip(right.as_chunks::<2>().0) {
                let x = i128::from(i16::from_le_bytes(*a));
                let y = i128::from(i16::from_le_bytes(*b));
                if (-32767..32767).contains(&y) {
                    xy += x * y;
                    xx += x * x;
                }
            }
            if xx > 0 {
                total.0 += xy;
                total.1 += xx;
                values.push(estimate(xy, xx));
            }
        }
        if !values.is_empty() {
            values.sort_unstable();
            let median = values[values.len() / 2];
            let whole = estimate(total.0, total.1);
            for q in [median, whole]
                .into_iter()
                .take(1 + usize::from(median != whole))
            {
                for value in [q, q - 1, q + 1] {
                    consider(Transform::Gain(value), 4);
                }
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

/// Extend a sampled lookup table with codes seen only later in a movie.
/// For each such input the first observed output is final. It is safe to
/// fill a slot exactly once, before the first pixel that depends on it.
/// Never revise an earlier prediction after residuals have been emitted.
pub struct TableCompletion {
    known: Vec<[bool; 256]>,
    left: usize,
}

impl TableCompletion {
    pub fn new(model: &Transform, sample: &[u8]) -> Option<Self> {
        let Transform::Tables(tables) = model else {
            return None;
        };
        if !(1..=4).contains(&tables.len()) {
            return None;
        }
        let mut known = vec![[false; 256]; tables.len()];
        for (i, &x) in sample.iter().enumerate() {
            known[i % tables.len()][x as usize] = true;
        }
        let left = known.iter().flatten().filter(|&&v| !v).count();
        (left > 0).then_some(Self { known, left })
    }

    pub fn observe(&mut self, model: &mut Transform, pos: u64, old: &[u8], new: &[u8]) {
        let Transform::Tables(tables) = model else {
            return;
        };
        if self.left == 0 || tables.len() != self.known.len() || old.len() != new.len() {
            return;
        }
        let mut lane = (pos % tables.len() as u64) as usize;
        for (&x, &y) in old.iter().zip(new) {
            let slot = &mut self.known[lane][x as usize];
            if !*slot {
                *slot = true;
                tables[lane][x as usize] = y;
                self.left -= 1;
                if self.left == 0 {
                    break;
                }
            }
            lane += 1;
            if lane == tables.len() {
                lane = 0
            }
        }
    }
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
    low: i32,
    high: i32,
    maximum: i32,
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
            maximum: 255,
            periodic: None,
        }
    }

    fn observe(&mut self, x: i32, y: i32) -> bool {
        if x > self.maximum || y > self.maximum {
            return false;
        }
        let delta = y - x;
        if y != 0 {
            self.low = self.low.max(delta);
        }
        if y != self.maximum {
            self.high = self.high.min(delta);
        }
        self.low <= self.high
    }

    /// Also try right-aligned little-endian words. The observed peak picks
    /// a plausible precision. Full replay remains the acceptance test.
    pub fn words(base: &[u8], target: &[u8], size: u64) -> Option<Self> {
        if base.len() != target.len()
            || !size.is_multiple_of(2)
            || !base.len().is_multiple_of(2)
            || base == target
        {
            return None;
        }
        let left = base.as_chunks::<2>().0;
        let right = target.as_chunks::<2>().0;
        let peak = left
            .iter()
            .chain(right)
            .map(|pair| u16::from_le_bytes(*pair))
            .max()?;
        let bits = (16 - peak.leading_zeros()).max(9);
        let maximum = (1_i32 << bits) - 1;
        let mut fit = Self {
            maximum,
            low: -maximum,
            high: maximum,
            ..Self::new(size / 2)
        };
        for (a, b) in left.iter().zip(right) {
            if a != b
                && !fit.observe(
                    i32::from(u16::from_le_bytes(*a)),
                    i32::from(u16::from_le_bytes(*b)),
                )
            {
                return None;
            }
        }
        Some(fit)
    }

    /// Reject unrelated samples before starting an exhaustive search.
    /// Samples may be disjoint, so this only constrains the offset.
    pub fn plausible(base: &[u8], target: &[u8]) -> bool {
        let mut test = Self::new(0);
        base.len() == target.len()
            && base
                .iter()
                .zip(target)
                .all(|(&a, &b)| a == b || test.observe(i32::from(a), i32::from(b)))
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
        if base.len() != target.len() {
            return false;
        }
        if self.maximum != 255 {
            if !base.len().is_multiple_of(2) {
                return false;
            }
            let words = |pair: &[u8; 2]| i32::from(u16::from_le_bytes(*pair));
            let pairs = base
                .as_chunks::<2>()
                .0
                .iter()
                .map(words)
                .zip(target.as_chunks::<2>().0.iter().map(words));
            return self.samples(pairs);
        }
        let at = self.cursor;
        if base.len() as u64 > self.size - at {
            return false;
        }
        if self.periodic.is_none() && base == target {
            self.cursor += base.len() as u64;
            if self.begin.is_some() && self.gap.is_none() {
                let clipped = if self.low > 0 { 255 } else { 0 };
                if let Some(n) = base.iter().position(|&x| x != clipped) {
                    self.gap = Some(at + n as u64);
                }
            }
            return true;
        }
        self.samples(
            base.iter()
                .zip(target)
                .map(|(&a, &b)| (i32::from(a), i32::from(b))),
        )
    }

    fn samples(&mut self, pairs: impl ExactSizeIterator<Item = (i32, i32)>) -> bool {
        let at = self.cursor;
        if pairs.len() as u64 > self.size - at {
            return false;
        }
        self.cursor += pairs.len() as u64;
        for (i, (x, y)) in pairs.enumerate() {
            if x > self.maximum || y > self.maximum {
                return false;
            }
            let pos = at + i as u64;
            if x == y {
                if self.begin.is_none()
                    || (x == self.maximum && self.low > 0)
                    || (x == 0 && self.high < 0)
                {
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
        if self.maximum != 255 {
            let (begin, length, period, active) = match self.periodic {
                Some(choices) => {
                    let &(p, a) = choices.first()?;
                    (0, self.size, p, a)
                }
                None => (begin, self.end - begin, 1, 1),
            };
            return Some(Transform::Words {
                bits: self.maximum.count_ones() as u8,
                delta,
                begin: begin * 2,
                length: length * 2,
                period: period * 2,
                active: active * 2,
            });
        }
        let delta = delta as i16;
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
