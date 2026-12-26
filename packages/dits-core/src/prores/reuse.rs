//! Reuse one fully parsed picture when only the first DC codes vary.
//! Check every other bit. A cache miss always takes the ordinary parser.
//! No cache state is necessary for an identical result.

use super::{
    bitstream::{code, Picture},
    check_delta, solve, Adjusted, Policy, Result, Stats,
};

#[derive(Default, Debug)]
pub struct Processor {
    reference: Option<Reference>,
    hits: u64,
}

#[derive(Debug)]
struct Reference {
    data: Vec<u8>,
    fields: Vec<Field>,
    stats: Stats,
    delta: i16,
}

#[derive(Debug)]
struct Field {
    at: usize,
    width: usize,
    shift: i32,
    smallest: i32,
    largest: i32,
}

impl Reference {
    fn new(data: &[u8], pic: &Picture<'_>, delta: i16, stats: Stats) -> Self {
        let mut cursor = pic.header.len() + 2 * pic.slices.len();
        let fields = pic
            .slices
            .iter()
            .map(|s| {
                let bound = 16384 / s.scale;
                let field = Field {
                    at: cursor + 6,
                    width: s.width,
                    shift: 32 * i32::from(delta) / s.scale,
                    smallest: s.first - bound - s.min,
                    largest: s.first + bound - s.max,
                };
                cursor += s.data.len();
                field
            })
            .collect();
        Self {
            data: data.to_vec(),
            fields,
            stats,
            delta,
        }
    }

    fn attempt(&self, data: &[u8], delta: i16) -> Option<Adjusted> {
        if self.delta != delta || self.data.len() != data.len() {
            return None;
        }
        let mut output = Vec::with_capacity(data.len());
        let mut touched = 0;
        let mut cursor = 0;
        for f in &self.fields {
            let at = f.at;
            if data[cursor..at] != self.data[cursor..at] {
                return None;
            }
            let get =
                |bytes: &[u8]| Some(u32::from_be_bytes(*bytes.get(at..)?.first_chunk::<4>()?));
            let old = get(data)?;
            let padding = 32 - f.width;
            let keep = u32::MAX >> f.width;
            if (get(&self.data)? ^ old) & keep != 0 {
                return None;
            }
            let zig = (old >> padding).checked_sub(32)? as i32;
            let dc = (zig >> 1) ^ -(zig & 1);
            let (width, new) = code(dc + f.shift);
            if code(dc).0 != f.width || width != f.width || !(f.smallest..=f.largest).contains(&dc)
            {
                return None;
            }
            // The original was within ±16384. This exact shift adds at
            // most 255*32 units. Every new product is within ±24576.
            // Zero loss and unchanged prefix width prove the unique
            // optimal solution under the prefix policy.
            let word = (old & keep) | (new << padding);
            touched += (word ^ old)
                .to_be_bytes()
                .iter()
                .filter(|&&v| v != 0)
                .count() as u64;
            output.extend_from_slice(&data[cursor..at]);
            output.extend(word.to_be_bytes());
            cursor = at + 4;
        }
        if data[cursor..] != self.data[cursor..] {
            return None;
        }
        output.extend_from_slice(&data[cursor..]);
        Some(Adjusted {
            data: output,
            stats: self.stats,
            known_differences: Some(touched),
        })
    }
}

impl Processor {
    pub fn hits(&self) -> u64 {
        self.hits
    }

    pub fn apply(&mut self, data: &[u8], delta: i16, policy: Policy) -> Result<Adjusted> {
        check_delta(delta)?;
        if policy == Policy::Prefix {
            if let Some(adjusted) = self.reference.as_ref().and_then(|r| r.attempt(data, delta)) {
                self.hits = self.hits.saturating_add(1);
                return Ok(adjusted);
            }
        }
        let pic = Picture::parse(data)?;
        let values = solve::best(&pic.slices, delta, policy)?;
        let frame = pic.render(&values, delta)?;
        self.reference = (policy == Policy::Prefix && frame.stats.loss == 0)
            .then(|| Reference::new(data, &pic, delta, frame.stats));
        Ok(frame)
    }
}
