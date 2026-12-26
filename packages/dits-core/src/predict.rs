//! A shortlist of exact replay candidates. Sampling only chooses a predictor.
//! Every differing byte must subsequently be recorded and replay verified.

use crate::recipe::{Patch, Transform, MAX_LITERAL, MAX_LOGICAL, MAX_PATCHES};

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

/// The active width lies in [low, high]. An unchanged, non-clipped
/// value at phase i proves width <= i, but in a later frame it might
/// belong to the tail *outside* the shot. Defer that bound until we
/// see another change. No list of frame sizes or subsampling factors.
struct Plane {
    period: u64,
    low: u64,
    high: u64,
    pending: u64,
}

impl Plane {
    fn accepts(&mut self, pos: u64, changed: bool, last_change: u64) -> bool {
        let phase = pos % self.period;
        if changed {
            self.low = self.low.max(phase + 1);
            self.high = self.high.min(self.pending);
        } else if pos - phase > last_change {
            self.pending = self.pending.min(phase);
        } else {
            self.high = self.high.min(phase);
        }
        self.low <= self.high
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
    periodic: Option<Vec<Plane>>,
    // Unchanged clipped samples can mask either side of a frame boundary.
    // Remember the earliest compatible start for each possible sign, and
    // the last definite inactive position before plane two.
    positive_start: u64,
    negative_start: u64,
    inactive_end: u64,
    exception_bytes: usize,
    exceptions: Vec<Patch>,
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
            positive_start: 0,
            negative_start: 0,
            inactive_end: 0,
            exception_bytes: 0,
            exceptions: Vec::new(),
        }
    }

    fn observe(&mut self, x: i32, y: i32) -> bool {
        if x > self.maximum || y > self.maximum {
            return false;
        }
        let delta = y - x;
        let low = if y == 0 {
            self.low
        } else {
            self.low.max(delta)
        };
        let high = if y == self.maximum {
            self.high
        } else {
            self.high.min(delta)
        };
        if low > high {
            return false;
        }
        self.low = low;
        self.high = high;
        true
    }

    /// Select a candidate precision and screen for consistent offsets.
    /// These samples can be disjoint. Only extend() consumes real data.
    fn screened(
        base: &[u8],
        target: &[u8],
        size: u64,
        wide: bool,
        tolerance: usize,
    ) -> Option<Self> {
        if base.len() != target.len() {
            return None;
        }
        let maximum = if wide {
            if !size.is_multiple_of(2) || !base.len().is_multiple_of(2) {
                return None;
            }
            let peak = base
                .as_chunks::<2>()
                .0
                .iter()
                .chain(target.as_chunks::<2>().0)
                .map(|pair| u16::from_le_bytes(*pair))
                .max()?;
            (1_i32 << (16 - peak.leading_zeros()).max(9)) - 1
        } else {
            255
        };
        let mut fit = Self {
            maximum,
            low: -maximum,
            high: maximum,
            ..Self::new(size >> usize::from(wide))
        };
        let mut bad = 0;
        let mut good = 0;
        let mut check = |x: i32, y: i32| {
            if x != y {
                if fit.observe(x, y) {
                    good += 1;
                } else {
                    bad += 1;
                }
            }
            bad <= tolerance
        };
        let plausible = if wide {
            base.as_chunks::<2>()
                .0
                .iter()
                .zip(target.as_chunks::<2>().0)
                .all(|(&x, &y)| {
                    check(
                        i32::from(u16::from_le_bytes(x)),
                        i32::from(u16::from_le_bytes(y)),
                    )
                })
        } else {
            base.iter()
                .zip(target)
                .all(|(&x, &y)| check(i32::from(x), i32::from(y)))
        };
        if !plausible {
            return None;
        }
        if tolerance != 0 {
            // One isolated changed pixel in an otherwise unchanged sample
            // does not choose the offset for an entire unseen shot.
            if good < 32 {
                fit.low = -maximum;
                fit.high = maximum;
            }
            fit.exception_bytes = 8192;
        }
        Some(fit)
    }

    /// Try right-aligned little-endian words. Full replay remains the
    /// acceptance test.
    pub fn words(base: &[u8], target: &[u8], size: u64) -> Option<Self> {
        Self::screened(base, target, size, true, 0)
    }

    /// Ingest mode can preserve a limited number of exceptional samples
    /// as literal replacements. Always consume it with finish_edit().
    pub fn with_repairs(base: &[u8], target: &[u8], size: u64, words: bool) -> Option<Self> {
        Self::screened(base, target, size, words, 128)
    }

    fn repair(&mut self, pos: u64, y: i32) -> bool {
        let width = if self.maximum == 255 { 1 } else { 2 };
        if self.exception_bytes < width || self.size > MAX_LOGICAL {
            return false;
        }
        self.exception_bytes -= width;
        let at = pos * width as u64;
        let data = (y as u16).to_le_bytes();
        if let Some(p) = self.exceptions.last_mut().filter(|p| p.at + p.remove == at) {
            p.remove += width as u64;
            p.data.extend_from_slice(&data[..width]);
        } else {
            self.exceptions.push(Patch {
                at,
                remove: width as u64,
                data: data[..width].to_vec(),
            });
        }
        true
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

    /// Each plane repeats an integral number of times in a raw movie.
    /// Enumerating the divisor pairs of the length explores all such
    /// periods in at most sqrt(MAX_LOGICAL) iterations, once per fit.
    /// This also works when the shot starts after frame zero or hundreds
    /// of clipped pixels conceal the actual start of either plane.
    fn periods(&self, second: u64, gap: u64) -> Vec<Plane> {
        let mut choices = Vec::new();
        let Some(begin) = self.begin else {
            return choices;
        };
        if self.size > MAX_LOGICAL {
            return choices;
        }
        let earliest = if self.low > 0 {
            self.positive_start
        } else {
            self.negative_start
        };
        for d in 1..=self.size.isqrt() {
            if !self.size.is_multiple_of(d) {
                continue;
            }
            let q = self.size / d;
            for period in [d, q] {
                let start = begin - begin % period;
                let next = start + period;
                if start < earliest || next < self.inactive_end || next > second {
                    continue;
                }
                let low = (self.end - start).max(second - next + 1);
                let high = gap - start;
                if low <= high {
                    choices.push(Plane {
                        period,
                        low,
                        high,
                        pending: high,
                    });
                }
                if d == q {
                    break;
                }
            }
        }
        // A very long run of saturated samples can leave many periods
        // ambiguous. Limit per-sample work in that case.
        choices.sort_unstable_by_key(|p| {
            (p.high - p.low, p.period.abs_diff(second - begin), p.period)
        });
        choices.truncate(32);
        choices
    }

    fn unchanged(
        &mut self,
        mut values: impl ExactSizeIterator<Item = i32> + DoubleEndedIterator + Clone,
    ) {
        let pos = self.cursor;
        self.cursor += values.len() as u64;
        let last = |mut v: std::iter::Enumerate<_>, clipped| {
            v.rfind(|&(_, x)| x != clipped)
                .map(|(i, _)| pos + i as u64 + 1)
        };
        if self.begin.is_none() {
            if let Some(at) = last(values.clone().enumerate(), self.maximum) {
                self.positive_start = at;
            }
            if let Some(at) = last(values.enumerate(), 0) {
                self.negative_start = at;
            }
        } else {
            let clipped = if self.low > 0 { self.maximum } else { 0 };
            if let Some(end) = last(values.clone().enumerate(), clipped) {
                if self.gap.is_none() {
                    self.gap = values.position(|x| x != clipped).map(|i| pos + i as u64);
                }
                self.inactive_end = end;
            }
        }
    }

    /// Consume contiguous bytes. Once false is returned discard this fit.
    pub fn extend(&mut self, base: &[u8], target: &[u8]) -> bool {
        if base.len() != target.len() || self.cursor > self.size {
            return false;
        }
        let words = self.maximum != 255;
        if words && !base.len().is_multiple_of(2) {
            return false;
        }
        let count = (base.len() >> usize::from(words)) as u64;
        if count > self.size - self.cursor {
            return false;
        }
        let identical = self.periodic.is_none() && base == target;
        if words {
            let decode = |pair: &[u8; 2]| i32::from(u16::from_le_bytes(*pair));
            let left = base.as_chunks::<2>().0.iter().map(decode);
            if identical {
                self.unchanged(left);
                return true;
            }
            return self.samples(left.zip(target.as_chunks::<2>().0.iter().map(decode)));
        }
        if identical {
            self.unchanged(base.iter().copied().map(i32::from));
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
            let pos = at + i as u64;
            if x > self.maximum || y > self.maximum {
                if self.maximum == 255 || self.begin.is_some() {
                    return false;
                }
                // The sampled windows may all be black. Until the first
                // actual change there are no observations to invalidate.
                self.maximum = ((x.max(y) + 1) as u32).next_power_of_two() as i32 - 1;
                self.positive_start = pos;
                self.low = -self.maximum;
                self.high = self.maximum;
            }
            if x == y {
                if self.begin.is_none() {
                    if x != self.maximum {
                        self.positive_start = pos + 1;
                    }
                    if x != 0 {
                        self.negative_start = pos + 1;
                    }
                    continue;
                }
                if (x == self.maximum && self.low > 0) || (x == 0 && self.high < 0) {
                    continue;
                }
                self.gap.get_or_insert(pos);
                self.inactive_end = pos + 1;
            } else {
                if !self.observe(x, y) {
                    if self.repair(pos, y) {
                        continue;
                    }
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
                choices.retain_mut(|p| p.accepts(pos, x != y, self.end - 1));
                if choices.is_empty() {
                    return false;
                }
            }
        }
        true
    }

    pub fn finish_edit(mut self) -> Option<(Transform, Vec<Patch>)> {
        let patches = std::mem::take(&mut self.exceptions);
        self.finish().map(|model| (model, patches))
    }

    pub fn finish(self) -> Option<Transform> {
        if self.cursor != self.size || !self.exceptions.is_empty() {
            return None;
        }
        let begin = self.begin?;
        let delta = if self.low > 0 { self.low } else { self.high };
        let (begin, length, period, active) = match self.periodic {
            Some(choices) => {
                let &Plane {
                    period,
                    low: active,
                    ..
                } = choices.first()?;
                let start = begin - begin % period;
                let end = self.end.div_ceil(period) * period;
                (start, end - start, period, active)
            }
            None => (begin, self.end - begin, 1, 1),
        };
        if self.maximum != 255 {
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
        if length == self.size {
            Some(Transform::Add {
                delta,
                period,
                active,
            })
        } else {
            Some(Transform::Region {
                delta,
                begin,
                length,
                period,
                active,
            })
        }
    }
}
