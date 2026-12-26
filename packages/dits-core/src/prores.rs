//! Independent ProRes 422 DC adjustments. See ADR 0010. Only the first
//! luma DC code in each slice is replaced. Reconstruction uses no codec.
mod bitstream;
mod reuse;
mod solve;
pub use reuse::Processor;

use crate::recipe::{MAX_BLOCKS, MAX_BLOCK_SIZE, MAX_LOGICAL};
use bitstream::Picture;

type Result<T> = std::result::Result<T, &'static str>;

const MIN_FRAME: u32 = 128;
pub const MAX_DRIFT: i32 = 3 * 65535;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Policy {
    Prefix = 0,
    Plane = 1,
    Frame = 2,
    Nearest = 3,
}

impl TryFrom<u8> for Policy {
    type Error = &'static str;
    fn try_from(code: u8) -> Result<Self> {
        match code {
            0 => Ok(Self::Prefix),
            1 => Ok(Self::Plane),
            2 => Ok(Self::Frame),
            3 => Ok(Self::Nearest),
            _ => Err("unsupported DC policy"),
        }
    }
}

fn check_delta(delta: i16) -> Result<()> {
    if delta == 0 || !(-255..=255).contains(&delta) {
        return Err("use a nonzero 10-bit luma offset in -255..255");
    }
    Ok(())
}

/// A contiguous sequence of samples referenced by a single assembly
/// instruction. Fixed-size effects reuse the original MOV sample table
/// even on the receiver. No per-frame or per-slice payload is needed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub(crate) at: u64,
    pub(crate) length: u64,
    pub(crate) sizes_at: u64,
    pub(crate) frames: u32,
    pub(crate) delta: i16,
    pub(crate) policy: Policy,
    pub(crate) changes: Vec<i32>,
    output: u64,
}

impl Run {
    pub fn new(
        at: u64,
        length: u64,
        sizes_at: u64,
        frames: u32,
        delta: i16,
        policy: Policy,
        changes: Vec<i32>,
    ) -> Result<Self> {
        check_delta(delta)?;
        let count = u64::from(frames);
        if !(1..=MAX_BLOCKS).contains(&(frames as usize))
            || !(count * u64::from(MIN_FRAME)..=count * u64::from(MAX_BLOCK_SIZE)).contains(&length)
            || (sizes_at == 0 && !length.is_multiple_of(count))
            || changes.len()
                != if policy == Policy::Nearest {
                    frames as usize
                } else {
                    0
                }
            || changes.iter().any(|&v| v.unsigned_abs() > MAX_DRIFT as u32)
        {
            return Err("invalid DC run sizes");
        }
        let output = length
            .checked_add_signed(changes.iter().map(|&v| i64::from(v)).sum())
            .filter(|&n| {
                (count * u64::from(MIN_FRAME)..=count * u64::from(MAX_BLOCK_SIZE)).contains(&n)
                    && n <= MAX_LOGICAL
            })
            .ok_or("bad DC output length")?;
        let run = Self {
            at,
            length,
            sizes_at,
            frames,
            delta,
            policy,
            changes,
            output,
        };
        run.validate(MAX_LOGICAL)?;
        Ok(run)
    }
    pub fn validate(&self, source_size: u64) -> Result<()> {
        if self
            .at
            .checked_add(self.length)
            .is_none_or(|v| v > source_size)
            || self
                .sizes_at
                .checked_add(self.table_bytes() as u64)
                .is_none_or(|v| v > source_size)
        {
            return Err("DC data or sample size array exceeds input");
        }
        Ok(())
    }
    pub fn output_len(&self) -> u64 {
        self.output
    }
    pub fn table_at(&self) -> u64 {
        self.sizes_at
    }
    pub fn table_bytes(&self) -> usize {
        if self.sizes_at == 0 {
            0
        } else {
            self.frames as usize * 4
        }
    }

    /// Materialize a seek index once, independently checking the source
    /// table, every frame length and the total input and output sizes.
    pub fn index(&self, table: &[u8]) -> Result<Index> {
        if table.len() != self.table_bytes() {
            return Err("wrong size array length");
        }
        let mut boundaries = Vec::with_capacity(self.frames as usize + 1);
        let (mut at, mut to) = (self.at, 0u64);
        boundaries.push((at, to));
        for i in 0..self.frames as usize {
            let input = if self.sizes_at == 0 {
                (self.length / u64::from(self.frames)) as u32
            } else {
                u32::from_be_bytes(table.as_chunks::<4>().0[i])
            };
            let output = input
                .checked_add_signed(self.changes.get(i).copied().unwrap_or(0))
                .ok_or("DC sample length overflow")?;
            if !(MIN_FRAME..=MAX_BLOCK_SIZE).contains(&input)
                || !(MIN_FRAME..=MAX_BLOCK_SIZE).contains(&output)
            {
                return Err("DC sample exceeds frame size bounds");
            }
            at += u64::from(input);
            to += u64::from(output);
            boundaries.push((at, to));
        }
        if at != self.at + self.length || to != self.output {
            return Err("DC timeline and sample sizes disagree");
        }
        Ok(Index {
            boundaries,
            delta: self.delta,
            policy: self.policy,
        })
    }
}

#[derive(Debug)]
pub struct Index {
    boundaries: Vec<(u64, u64)>,
    delta: i16,
    policy: Policy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub input_at: u64,
    pub output_at: u64,
    pub input_size: usize,
    pub output_size: usize,
}

impl Index {
    pub fn sample(&self, offset: u64) -> Option<Sample> {
        let next = self.boundaries.partition_point(|&(_, end)| end <= offset);
        let &(end, stop) = self.boundaries.get(next)?;
        let (input_at, output_at) = self.boundaries[next - 1];
        Some(Sample {
            input_at,
            output_at,
            input_size: (end - input_at) as usize,
            output_size: (stop - output_at) as usize,
        })
    }
    pub fn render(&self, sample: Sample, data: &[u8]) -> Result<Vec<u8>> {
        self.render_cached(sample, data, &mut Processor::default())
    }
    pub fn render_cached(
        &self,
        sample: Sample,
        data: &[u8],
        processor: &mut Processor,
    ) -> Result<Vec<u8>> {
        if self.sample(sample.output_at) != Some(sample) || data.len() != sample.input_size {
            return Err("incorrect DC frame coordinates");
        }
        let frame = processor.apply(data, self.delta, self.policy)?;
        if frame.data.len() != sample.output_size {
            return Err("DC output size differs from recipe");
        }
        Ok(frame.data)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub slices: u64,
    pub shifted: u64,
    pub repacked: u64,
    pub resized: u64,
    pub blocks: u64,
    /// Sum over luma blocks of squared shift error, in 1/32 units.
    pub loss: u64,
    pub max_error: u32,
}

#[derive(Debug)]
pub struct Adjusted {
    pub data: Vec<u8>,
    pub stats: Stats,
    /// Set when the renderer counted all changed byte positions.
    pub known_differences: Option<u64>,
}

pub fn adjust(data: &[u8], delta: i16, policy: Policy) -> Result<Adjusted> {
    check_delta(delta)?;
    let pic = Picture::parse(data)?;
    let values = solve::best(&pic.slices, delta, policy)?;
    pic.render(&values, delta)
}
