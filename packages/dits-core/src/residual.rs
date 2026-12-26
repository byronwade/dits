//! Exact conditional residuals for aligned media. A block records the
//! modulo-256 difference from a deterministic predictor. Blocks are
//! independently addressed so unchanged ones cost no payload on a peer
//! that already has those objects. No platform codec participates.
//!
//! The entropy coder is byte-renormalized range asymmetric numeral systems
//! (rANS), with a 16-bit cumulative frequency table and 31-bit state.
//! See Duda, arXiv:1311.2540. All selection and replay use integers.

use crate::{
    recipe::{Edit, MAX_BLOCKS, MAX_BLOCK_SIZE},
    Hash,
};

type Result<T> = std::result::Result<T, &'static str>;
const MAGIC: &[u8; 8] = b"DITSERR\x01";
const HEADER: usize = 13;
const BITS: u32 = 16;
const TOTAL: u32 = 1 << BITS;
const L: u32 = 1 << 23;
const LAGS: [usize; 11] = [0, 1, 2, 3, 4, 6, 8, 12, 16, 24, 32];
pub const MAX_MODEL: usize = 65536;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part {
    pub index: u32,
    pub bytes: u32,
    pub hash: Hash,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Residual {
    pub predictor: Edit,
    pub parts: Vec<Part>,
}

/// Fixed offsets keep the directory load bounded by 40 MiB up to 16 TiB.
pub fn block_width(size: u64) -> u64 {
    if size <= 4u64 << 40 {
        4 << 20
    } else {
        16 << 20
    }
}

impl Residual {
    pub fn output_size(&self) -> Result<u64> {
        let edit = &self.predictor;
        let size = edit.output_size()?;
        if edit.start != 0
            || edit.repeat != 1
            || !edit.patches.is_empty()
            || size != edit.length
            || self.parts.is_empty()
            || self.parts.len() > MAX_BLOCKS
        {
            return Err("expected a whole-file predictor with residual blocks");
        }
        let width = block_width(size);
        let mut previous = None;
        for p in &self.parts {
            let at = u64::from(p.index) * width;
            if previous.is_some_and(|i| i >= p.index)
                || at >= size
                || p.bytes <= HEADER as u32
                || u64::from(p.bytes) > HEADER as u64 + width.min(size - at)
            {
                return Err("invalid residual block or ordering");
            }
            previous = Some(p.index);
        }
        Ok(size)
    }
}

fn frequencies(data: &[u8]) -> [u32; 256] {
    let mut hist = [0; 256];
    for &v in data {
        hist[v as usize] += 1;
    }
    hist
}

/// Reserve one unit for every observed symbol. Distribute the remainder
/// proportionally using largest remainders, with smaller symbol winning ties.
/// The normalized table sums to exactly 65536 even for a singleton alphabet.
fn normalize(hist: &[u32; 256], n: usize) -> [u32; 256] {
    let mut out = [0; 256];
    let mut fractions = Vec::with_capacity(256);
    let remaining = TOTAL - hist.iter().filter(|&&x| x > 0).count() as u32;
    let mut left = remaining;
    for (s, &count) in hist.iter().enumerate().filter(|&(_, &count)| count > 0) {
        let product = u64::from(count) * u64::from(remaining);
        let units = (product / n as u64) as u32;
        left -= units;
        out[s] = 1 + units;
        fractions.push((std::cmp::Reverse(product % n as u64), s));
    }
    fractions.sort_unstable();
    for &(_, s) in fractions.iter().take(left as usize) {
        out[s] += 1;
    }
    out
}

fn starts(freq: &[u32; 256]) -> [u32; 256] {
    let mut sum = 0;
    std::array::from_fn(|i| {
        let start = sum;
        sum += freq[i];
        start
    })
}

fn derivative(data: &[u8], lag: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(data.len());
    bytes.extend_from_slice(&data[..lag]);
    bytes.extend(
        data[lag..]
            .iter()
            .zip(data)
            .map(|(a, b)| a.wrapping_sub(*b)),
    );
    bytes
}

/// Collision count estimates concentration on three small contiguous
/// windows. Retain the direct signal if the improvement is marginal.
/// A bad choice can cost space. It cannot weaken the final hash check.
fn select(data: &[u8]) -> (usize, u64, u64) {
    let n = data.len().min(8192);
    let mut best = (0, 0);
    let mut direct = 0;
    for lag in LAGS.into_iter().filter(|&lag| lag < n) {
        let mut hist = [0u32; 256];
        for start in [0, (data.len() - n) / 2, data.len() - n] {
            let s = &data[start..start + n];
            for i in 0..n {
                let x = if lag == 0 || i < lag {
                    s[i]
                } else {
                    s[i].wrapping_sub(s[i - lag])
                };
                hist[x as usize] += 1;
            }
        }
        let score = hist
            .into_iter()
            .map(|v| u64::from(v) * u64::from(v))
            .sum::<u64>();
        if lag == 0 {
            direct = score;
        }
        if score > best.1 {
            best = (lag, score);
        }
    }
    let lag = if best.1 > direct + direct / 32 {
        best.0
    } else {
        0
    };
    (lag, best.1, (n as u64 * 3).pow(2))
}

/// Skip a full additional pass for nearly uniform, unrelated exports.
pub fn plausible(data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    let (_, score, n2) = select(data);
    score * 48 >= n2
}

fn header(method: u8, n: usize) -> Vec<u8> {
    let mut bytes = MAGIC.to_vec();
    bytes.push(method);
    bytes.extend((n as u32).to_le_bytes());
    bytes
}

fn ans(data: &[u8], lag: usize) -> Option<Vec<u8>> {
    let n = data.len();
    let freq = normalize(&frequencies(data), n);
    let cdf = starts(&freq);
    let symbols = freq.iter().filter(|&&v| v != 0).count();
    let mut out = header(1 + lag as u8, n);
    out.push((symbols - 1) as u8);
    for (i, &f) in freq.iter().enumerate().filter(|&(_, &v)| v > 0) {
        out.push(i as u8);
        out.extend(((f - 1) as u16).to_le_bytes());
    }
    let body = out.len();
    let mut state = L;
    for &symbol in data.iter().rev() {
        let i = symbol as usize;
        let f = freq[i];
        let threshold = ((L >> BITS) << 8) * f;
        while state >= threshold {
            out.push(state as u8);
            state >>= 8;
        }
        state = ((state / f) << BITS) + state % f + cdf[i];
        if out.len() + 4 >= n + HEADER {
            return None;
        }
    }
    out.extend(state.to_be_bytes());
    out[body..].reverse();
    Some(out)
}

/// Encode one nonempty block. Entirely zero residuals are omitted from the
/// directory. A raw fallback bounds the cost of an incompressible block.
pub fn encode(data: &[u8]) -> Result<Option<Vec<u8>>> {
    if !(1..=MAX_BLOCK_SIZE as usize).contains(&data.len()) {
        return Err("invalid residual span");
    }
    if data.iter().all(|&x| x == 0) {
        return Ok(None);
    }
    let (lag, _, _) = select(data);
    let candidate = if lag == 0 {
        ans(data, 0)
    } else {
        ans(&derivative(data, lag), lag)
    };
    let out = candidate.unwrap_or_else(|| {
        let mut bytes = header(0, data.len());
        bytes.extend_from_slice(data);
        bytes
    });
    Ok(Some(out))
}

fn unans(data: &[u8], n: usize, lag: usize) -> Result<Vec<u8>> {
    let (&count, rest) = data.split_first().ok_or("missing alphabet")?;
    let symbols = count as usize + 1;
    let (table, body) = rest
        .split_at_checked(3 * symbols)
        .ok_or("truncated alphabet")?;
    let mut freq = [0u32; 256];
    let mut previous = None;
    for &[v, a, b] in table.as_chunks::<3>().0 {
        if previous.is_some_and(|p| p >= v) {
            return Err("unordered residual alphabet");
        }
        previous = Some(v);
        freq[v as usize] = u32::from(u16::from_le_bytes([a, b])) + 1;
    }
    if freq.iter().sum::<u32>() != TOTAL {
        return Err("invalid residual frequencies");
    }
    let cdf = starts(&freq);
    let (head, mut tail) = body
        .split_first_chunk::<4>()
        .ok_or("missing entropy state")?;
    let mut state = u32::from_le_bytes(*head);
    if !(L..L * 256).contains(&state) {
        return Err("invalid initial entropy state");
    }
    let mut lookup = vec![0; TOTAL as usize];
    for (i, &f) in freq.iter().enumerate() {
        lookup[cdf[i] as usize..(cdf[i] + f) as usize].fill(i as u8);
    }
    let mut counts = [0; 256];
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let slot = state & (TOTAL - 1);
        let symbol = lookup[slot as usize];
        let s = symbol as usize;
        counts[s] += 1;
        out.push(symbol);
        state = freq[s] * (state >> BITS) + (slot - cdf[s]);
        while state < L {
            let (&v, next) = tail.split_first().ok_or("truncated entropy stream")?;
            state = state << 8 | u32::from(v);
            tail = next;
        }
    }
    if state != L || !tail.is_empty() || normalize(&counts, n) != freq {
        return Err("noncanonical residual stream");
    }
    if lag != 0 {
        for i in lag..n {
            out[i] = out[i].wrapping_add(out[i - lag]);
        }
    }
    Ok(out)
}

/// Validate the expected position length *before* allocating output.
/// The object store separately verifies the encoded bytes against the
/// directory hash. The caller verifies the complete reconstructed target.
pub fn decode(bytes: &[u8], n: usize) -> Result<Vec<u8>> {
    if !(1..=MAX_BLOCK_SIZE as usize).contains(&n)
        || bytes.len() <= HEADER
        || bytes.len() > n + HEADER
        || !bytes.starts_with(MAGIC)
    {
        return Err("invalid residual header");
    }
    let length = u32::from_le_bytes(
        bytes[9..13]
            .try_into()
            .map_err(|_| "invalid residual length")?,
    );
    if length as usize != n {
        return Err("unexpected residual length");
    }
    let method = bytes[8];
    let data = &bytes[HEADER..];
    let result = if method == 0 {
        if data.len() != n {
            return Err("short uncompressed residual");
        }
        data.to_vec()
    } else {
        let lag = usize::from(method - 1);
        if !LAGS.contains(&lag) || lag >= n || data.len() >= n {
            return Err("invalid residual method");
        }
        unans(data, n, lag)?
    };
    if result.iter().all(|&v| v == 0) {
        return Err("redundant zero residual");
    }
    Ok(result)
}
