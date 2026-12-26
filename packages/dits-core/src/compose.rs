//! Replace two compatible operations with one v1 program. The earlier
//! version remains in history. No arithmetic is approximated: unsupported
//! combinations retain their original layering. The caller must still
//! verify the new program against the intended whole-file identity.

use crate::recipe::{Edit, Patch, Transform, MAX_LITERAL, MAX_PATCHES};

fn lanes(t: &Transform) -> Option<usize> {
    match t {
        Transform::Add { period, .. } if *period <= 4 => Some(*period as usize),
        Transform::Tables(tables) => Some(tables.len()),
        _ => None,
    }
}

fn combine(first: &Transform, last: &Transform) -> Option<Transform> {
    use Transform::{Add, Identity, Region, Tables, Words};
    match (first, last) {
        (Transform::Sites(a), Transform::Sites(b)) => a.then(b).map(Transform::Sites),
        (_, Identity) => Some(first.clone()),
        (Identity, _) => Some(last.clone()),
        (
            Add {
                delta: a,
                period,
                active,
            },
            Add {
                delta: b,
                period: p,
                active: q,
            },
        ) if period == p && active == q && a.signum() == b.signum() => Some(Add {
            delta: (a + b).clamp(-255, 255),
            period: *p,
            active: *q,
        }),
        (
            Region {
                delta: a,
                begin,
                length,
                period,
                active,
            },
            Region {
                delta: b,
                begin: l,
                length: n,
                period: p,
                active: q,
            },
        ) if (begin, length, period, active) == (l, n, p, q) && a.signum() == b.signum() => {
            Some(Region {
                delta: (a + b).clamp(-255, 255),
                begin: *begin,
                length: *length,
                period: *period,
                active: *active,
            })
        }
        (
            Words {
                bits,
                delta: a,
                begin,
                length,
                period,
                active,
            },
            Words {
                bits: k,
                delta: b,
                begin: l,
                length: n,
                period: p,
                active: q,
            },
        ) if (bits, begin, length, period, active) == (k, l, n, p, q)
            && a.signum() == b.signum()
            && (*bits == 16 || *a > 0) =>
        {
            // A 10-bit sample is stored in a 16-bit word. Arbitrary high
            // padding bits invalidate this equivalence for negative deltas.
            let max = (1i32 << bits) - 1;
            Some(Words {
                bits: *bits,
                delta: (a + b).clamp(-max, max),
                begin: *begin,
                length: *length,
                period: *period,
                active: *active,
            })
        }
        _ => {
            let a = lanes(first)?;
            let b = lanes(last)?;
            let count = (1usize..=4).find(|n| n.is_multiple_of(a) && n.is_multiple_of(b))?;
            let mut tables = Vec::with_capacity(count);
            for lane in 0..count {
                let mut row = std::array::from_fn(|i| i as u8);
                for value in &mut row {
                    first.apply(lane as u64, std::slice::from_mut(value)).ok()?;
                    last.apply(lane as u64, std::slice::from_mut(value)).ok()?;
                }
                tables.push(row);
            }
            Some(Tables(tables))
        }
    }
}

/// Merge overlapping or adjacent corrections in a monotone sweep. Transform
/// the first version's literal bytes before overlaying later corrections.
fn corrections(first: &[Patch], last: &[Patch], transform: &Transform) -> Option<Vec<Patch>> {
    let mut output = Vec::new();
    let mut budget = MAX_LITERAL;
    let (mut i, mut j) = (0, 0);
    while i < first.len() || j < last.len() {
        if output.len() >= MAX_PATCHES {
            return None;
        }
        let (a, b) = (i, j);
        let start = first
            .get(i)
            .map_or(u64::MAX, |x| x.at)
            .min(last.get(j).map_or(u64::MAX, |x| x.at));
        let mut end = start;
        loop {
            let previous = end;
            while let Some(p) = first.get(i).filter(|p| p.at <= end) {
                end = end.max(p.at + p.remove);
                i += 1;
            }
            while let Some(p) = last.get(j).filter(|p| p.at <= end) {
                end = end.max(p.at + p.remove);
                j += 1;
            }
            if end == previous {
                break;
            }
        }
        let length = usize::try_from(end - start).ok()?;
        budget = budget.checked_sub(length)?;
        let mut data = vec![0; length];
        for p in &first[a..i] {
            let at = (p.at - start) as usize;
            let dest = &mut data[at..at + p.data.len()];
            dest.copy_from_slice(&p.data);
            transform.apply(p.at, dest).ok()?;
        }
        for p in &last[b..j] {
            let at = (p.at - start) as usize;
            data[at..at + p.data.len()].copy_from_slice(&p.data);
        }
        output.push(Patch {
            at: start,
            remove: length as u64,
            data,
        });
    }
    Some(output)
}

/// Compose known consecutive edits. The caller establishes that the later
/// input is the earlier output. This function performs no object lookup.
pub fn compose(first: &Edit, last: &Edit) -> Option<Edit> {
    let size = first.output_size().ok()?;
    if last.output_size().ok()? != size
        || last.start != 0
        || last.length != size
        || last.repeat != 1
        || first
            .patches
            .iter()
            .chain(&last.patches)
            .any(|p| p.remove != p.data.len() as u64)
    {
        return None;
    }
    let result = Edit {
        manifest: first.manifest,
        path: first.path.clone(),
        start: first.start,
        length: first.length,
        repeat: first.repeat,
        transform: combine(&first.transform, &last.transform)?,
        patches: corrections(&first.patches, &last.patches, &last.transform)?,
    };
    (result.output_size().ok()? == size).then_some(result)
}
