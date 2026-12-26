//! Use code lengths 13-s for every DC magnitude category s = 0..11.
//! Their Kraft sum is below 1/2, so every code begins with zero.
//! The first DC therefore always takes 13 bits and starts with zero.
//! Keep the first AC code out of the 111 subtree to guarantee a zero
//! in the next three bits. Neither of the first two bytes can be FF.

use super::{
    codes::{category, Code, Table},
    Image, Result, Visitor, MAX_JPEG,
};
use crate::{Hash, Hasher};

#[derive(Debug)]
pub struct Prepared {
    pub bytes: Vec<u8>,
    pub control_at: usize,
    pub y_blocks: usize,
    pub restarts_removed: usize,
    pub swapped_ac: bool,
    pub quantizer: u8,
    /// BLAKE3 of the ordered DC values and AC run/amplitude tokens,
    /// checked against the original block stream during preparation.
    pub tokens: Hash,
}

#[derive(Default)]
struct Audit {
    hash: Hasher,
    prev: [i32; 3],
    counts: Vec<[u32; 256]>,
}

impl Audit {
    fn new() -> Self {
        Self {
            counts: vec![[0; 256]; 4],
            ..Self::default()
        }
    }
}

impl Visitor for Audit {
    fn dc(&mut self, c: usize, table: usize, value: i32) -> Result<()> {
        // Count as if there were no restart markers in the output.
        let n = category(value - self.prev[c]);
        self.prev[c] = value;
        self.counts[table][usize::from(n)] += 1;
        let [a, b] = (value as i16).to_le_bytes();
        self.hash.update(&[0, c as u8, a, b]);
        Ok(())
    }
    fn ac(&mut self, table: usize, symbol: u8, amplitude: u32) -> Result<()> {
        self.counts[table][usize::from(symbol)] += 1;
        let [a, b] = (amplitude as u16).to_le_bytes();
        self.hash.update(&[1, symbol, a, b]);
        Ok(())
    }
}

fn guard(code: Code) -> bool {
    code.len < 3 || (code.value >> (code.len - 3)) != 7
}

// Preserve the code-length histogram. If necessary, swap two symbols,
// choosing the least added number of unescaped bits over the entire scan.
fn swap_first(table: &mut Table, first: u8, counts: &[u32; 256]) -> Result<bool> {
    let j = usize::from(first);
    let code = table.codes[j];
    if guard(code) {
        return Ok(false);
    }
    let idx = table
        .values
        .iter()
        .position(|&s| s == first)
        .ok_or("missing AC symbol")?;
    let pos = table
        .values
        .iter()
        .enumerate()
        .filter(|&(_, &s)| guard(table.codes[usize::from(s)]))
        .min_by_key(|&(_, &s)| {
            let k = usize::from(s);
            let change = i64::from(table.codes[k].len) - i64::from(code.len);
            change * (i64::from(counts[j]) - i64::from(counts[k]))
        })
        .map(|(i, _)| i)
        .ok_or("missing guard code")?;
    table.values.swap(idx, pos);
    table.assign(false)?;
    Ok(true)
}

fn header(data: &[u8], start: usize, tables: &[Option<Table>; 4]) -> Result<Vec<u8>> {
    let mut out = data[..2].to_vec();
    let mut at = 2;
    while at < start {
        let end = at + 2 + usize::from(u16::from_be_bytes([data[at + 2], data[at + 3]]));
        match data[at + 1] {
            0xc4 => {
                let mut body = Vec::new();
                // Table identifiers, as well as every non-entropy marker
                // except DRI, stay at their original logical positions.
                let mut members = tables
                    .iter()
                    .flatten()
                    .filter(|t| t.size_at == at + 2)
                    .collect::<Vec<_>>();
                members.sort_by_key(|t| t.counts_at);
                for t in members {
                    body.push(data[t.counts_at - 1]);
                    body.extend(t.counts);
                    body.extend(&t.values);
                }
                let size = u16::try_from(2 + body.len()).map_err(|_| "DHT overflow")?;
                out.extend([255, 196]);
                out.extend(size.to_be_bytes());
                out.extend(body);
            }
            0xdd => {} // One continuous sequence of differences per component.
            _ => out.extend(&data[at..end]),
        }
        at = end;
    }
    Ok(out)
}

struct Encoder {
    tables: [Option<Table>; 4],
    data: Vec<u8>,
    pending: u64,
    used: u8,
    prev: [i32; 3],
}

impl Encoder {
    fn table(&self, index: usize) -> Result<&Table> {
        self.tables[index]
            .as_ref()
            .ok_or("missing preparation table")
    }

    fn put(&mut self, code: Code) -> Result<()> {
        self.pending = (self.pending << code.len) | u64::from(code.value);
        self.used += code.len;
        while self.used >= 8 {
            self.used -= 8;
            let byte = (self.pending >> self.used) as u8;
            self.data.push(byte);
            if byte == 255 {
                self.data.push(0);
            }
            if self.data.len() + 2 > MAX_JPEG {
                return Err("prepared JPEG exceeds 64 MiB");
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<u8>> {
        if self.used > 0 {
            let len = 8 - self.used;
            self.put(Code {
                len,
                value: (1 << len) - 1,
            })?;
        }
        self.data.extend([255, 217]);
        Ok(self.data)
    }
}

impl Visitor for Encoder {
    fn dc(&mut self, c: usize, table: usize, value: i32) -> Result<()> {
        let word = self.table(table)?.dc(value - self.prev[c])?;
        self.prev[c] = value;
        self.put(word)
    }
    fn ac(&mut self, table: usize, symbol: u8, amplitude: u32) -> Result<()> {
        let code = self.table(table)?.codes[usize::from(symbol)];
        let n = symbol & 15;
        self.put(Code {
            len: code.len + n,
            value: (code.value << n) | amplitude,
        })
    }
}

/// Recode the entropy data once, with no inverse transform or new
/// quantization. The initial file bytes can change throughout. Subsequent
/// representable uniform shifts touch only one or two bytes.
pub fn prepare(data: &[u8]) -> Result<Prepared> {
    let image = Image::open(data)?;
    let mut stats = Audit::new();
    let scan = image.scan(data, &mut stats)?;
    let first = scan.first_ac.ok_or("missing first JPEG block")?;
    let y = image.parts[0];
    let mut tables = image.tables.clone();
    let luma = tables[y.dc].as_mut().ok_or("missing DC table")?;
    luma.counts.fill(0);
    luma.counts[1..=12].fill(1);
    luma.values = (0..=11).rev().collect();
    luma.assign(true)?;
    // Removing restarts can create new chroma differences. Keep the
    // original table unless some required category is unavailable.
    let other = 1 - y.dc;
    if let Some(t) = tables[other].as_mut() {
        if (0..12).any(|s| stats.counts[other][s] != 0 && t.codes[s].len == 0) {
            t.counts.fill(0);
            t.counts[3] = 12;
            t.values = (0..=11).collect();
            t.assign(true)?;
        }
    }
    let ac = tables[y.ac].as_mut().ok_or("missing AC table")?;
    let swapped_ac = swap_first(ac, first, &stats.counts[y.ac])?;
    let front = header(data, image.start, &tables)?;
    let mut writer = Encoder {
        tables,
        data: front,
        used: 0,
        pending: 0,
        prev: [0; 3],
    };
    image.scan(data, &mut writer)?;
    let bytes = writer.finish()?;
    let check = Image::open(&bytes)?;
    let mut audit = Audit::new();
    let actual = check.scan(&bytes, &mut audit)?;
    let tokens = stats.hash.finalize();
    if tokens != audit.hash.finalize()
        || actual.intervals.len() != 1
        || actual.intervals[0].len != 13
        || bytes[check.start..check.start + 2].contains(&255)
        || !guard(check.table(y.ac)?.codes[usize::from(first)])
    {
        return Err("JPEG preparation did not preserve coefficient stream");
    }
    Ok(Prepared {
        control_at: check.start,
        bytes,
        y_blocks: scan.y_blocks,
        restarts_removed: scan.intervals.len() - 1,
        swapped_ac,
        quantizer: image.quant,
        tokens,
    })
}
