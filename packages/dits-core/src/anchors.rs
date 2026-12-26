//! Sparse, bounded hints for locating *long* unchanged byte runs when
//! source and target do not fit in memory. A hit proves nothing. Compare
//! candidates byte-for-byte before emitting any COPY and verify the result.

use crate::recipe::MAX_LOGICAL;

const BUCKETS: u64 = 1 << 20;
const EMPTY: u64 = u64::MAX;
pub const WIDTH: usize = 24;

#[derive(Clone, Copy)]
struct Location {
    tag: u64,
    offset: u64,
}

/// At most 32 MiB of hints for a 16 TiB source. First and most recent
/// offsets coexist, so flat regions need not displace all alternatives.
pub struct Anchors {
    buckets: Vec<[Location; 2]>,
    stride: u64,
}

fn tag(bytes: &[u8]) -> u64 {
    let a = u64::from_le_bytes(bytes[..8].try_into().unwrap());
    let b = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
    let c = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
    (a ^ b.rotate_left(21) ^ c.rotate_left(42)).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

impl Anchors {
    pub fn new(size: u64) -> Result<Self, &'static str> {
        if !(WIDTH as u64..=MAX_LOGICAL).contains(&size) {
            return Err("invalid source size for anchor sampling");
        }
        let stride = size.div_ceil(BUCKETS).next_power_of_two().max(256);
        let n = (size.div_ceil(stride) * 2).next_power_of_two().min(BUCKETS);
        Ok(Self {
            buckets: vec![
                [Location {
                    tag: 0,
                    offset: EMPTY
                }; 2];
                n as usize
            ],
            stride,
        })
    }

    pub fn stride(&self) -> usize {
        self.stride as usize
    }

    fn bucket(&self, key: u64) -> usize {
        (key >> 32) as usize & (self.buckets.len() - 1)
    }

    /// Supply aligned source pages. Anchors are never split across pages
    /// with size a multiple of 256 bytes.
    pub fn sample(&mut self, start: u64, bytes: &[u8]) -> Result<(), &'static str> {
        if !start.is_multiple_of(256)
            || start
                .checked_add(bytes.len() as u64)
                .is_none_or(|end| end > MAX_LOGICAL)
        {
            return Err("invalid anchor page");
        }
        if bytes.len() < WIDTH {
            return Ok(());
        }
        let first = (start.next_multiple_of(self.stride) - start) as usize;
        for i in (first..=bytes.len() - WIDTH).step_by(self.stride()) {
            let key = tag(&bytes[i..]);
            let k = self.bucket(key);
            let bucket = &mut self.buckets[k];
            let j = usize::from(bucket[0].offset != EMPTY);
            bucket[j] = Location {
                tag: key,
                offset: start + i as u64,
            };
        }
        Ok(())
    }

    /// Sample the input sparsely, probe the target at all alignments.
    /// Each returned pair is (target offset in this slice, source offset).
    pub fn candidates<'a>(&'a self, target: &'a [u8]) -> impl Iterator<Item = (usize, u64)> + 'a {
        target
            .windows(WIDTH)
            .enumerate()
            .flat_map(move |(i, window)| {
                let key = tag(window);
                self.buckets[self.bucket(key)]
                    .into_iter()
                    .filter(move |v| v.offset != EMPTY && v.tag == key)
                    .map(move |v| (i, v.offset))
            })
    }
}
