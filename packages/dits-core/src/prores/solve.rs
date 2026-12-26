//! Minimize DC error within a byte budget. Only the cumulative byte
//! difference matters to later slices. Keep the cheapest path for each
//! feasible balance and a single predecessor per slice and balance.
use super::{bitstream::Slice, Policy, Result};

const BAND: i32 = 8;
const STATES: usize = 2 * BAND as usize + 1;
type Score = (u64, u64);
const INF: Score = (u64::MAX, u64::MAX);

#[derive(Default, Copy, Clone)]
struct Step {
    previous: u8,
    value: i16,
}

struct Candidate {
    value: i32,
    width: usize,
    shift: i32,
    loss: u64,
}

impl Candidate {
    fn charge(&self, s: &Slice<'_>, before: i32, after: i32) -> u64 {
        let luma = if before != 0 || self.width != s.width {
            (s.y as i32 + 6 + self.shift) as usize
        } else if self.value != s.first {
            self.width.div_ceil(8)
        } else {
            0
        };
        let chroma = if after == 0 {
            0
        } else {
            s.data.len() - s.y - 6
        };
        (luma + chroma + 2 * usize::from(self.shift != 0)) as u64
    }
}

fn choices(s: &Slice<'_>, delta: i16, policy: Policy, out: &mut Vec<Candidate>) {
    out.clear();
    let d = i32::from(delta) * 32;
    let goal = s.first + (d + s.scale / 2).div_euclid(s.scale);
    let bound = 24576 / s.scale;
    let lo = s.first - bound - s.min;
    let hi = s.first + bound - s.max;
    for p in 0..=10 {
        let width = 6 + 2 * p;
        if policy == Policy::Prefix && width != s.width {
            continue;
        }
        let shift = s.new_size(width) as i32 - s.y as i32;
        if policy == Policy::Plane && shift != 0 {
            continue;
        }
        if s.data.len() as i32 + shift > i32::from(u16::MAX) {
            continue;
        }
        // Zigzag codes of this width form two signed intervals. The
        // squared error is convex on either side, so one optimum per
        // interval suffices. Ties round towards positive infinity.
        let start = (16 << p) - 16;
        let stop = (32 << p) - 17;
        for (a, b) in [(-stop - 1, -start - 1), (start, stop)] {
            let (a, b) = (a.max(lo), b.min(hi));
            if a <= b {
                let value = goal.clamp(a, b);
                let error = ((value - s.first) * s.scale - d).unsigned_abs();
                let loss = u64::from(s.blocks) * u64::from(error).pow(2);
                out.push(Candidate {
                    value,
                    width,
                    shift,
                    loss,
                });
            }
        }
    }
}

pub(super) fn best(slices: &[Slice<'_>], delta: i16, policy: Policy) -> Result<Vec<i32>> {
    let mut options = Vec::with_capacity(22);
    if policy != Policy::Frame {
        return slices
            .iter()
            .map(|s| {
                choices(s, delta, policy, &mut options);
                options
                    .iter()
                    .min_by_key(|x| (x.loss, x.charge(s, 0, x.shift)))
                    .map(|x| x.value)
                    .ok_or("infeasible DC shift")
            })
            .collect();
    }
    let zero = BAND as usize;
    let mut last = [INF; STATES];
    last[zero] = (0, 0);
    let mut trail = Vec::with_capacity(slices.len());
    for s in slices {
        choices(s, delta, policy, &mut options);
        let mut next = [INF; STATES];
        let mut links = [Step::default(); STATES];
        for (i, &(loss, moved)) in last.iter().enumerate() {
            if loss == u64::MAX {
                continue;
            }
            let before = i as i32 - BAND;
            for x in &options {
                let after = before + x.shift;
                if !(-BAND..=BAND).contains(&after) {
                    continue;
                }
                let j = (after + BAND) as usize;
                if loss + x.loss > next[j].0 {
                    continue;
                }
                let score = (loss + x.loss, moved + x.charge(s, before, after));
                if score < next[j] {
                    next[j] = score;
                    links[j] = Step {
                        previous: i as u8,
                        value: x.value as i16,
                    };
                }
            }
        }
        trail.push(links);
        last = next;
    }
    if last[zero] == INF {
        return Err("cannot preserve frame size");
    }
    let mut state = zero;
    let mut values = vec![0; slices.len()];
    for (target, links) in values.iter_mut().zip(trail).rev() {
        let step = links[state];
        *target = i32::from(step.value);
        state = usize::from(step.previous);
    }
    Ok(values)
}
