//! Canonical baseline Huffman codes, MSB first. Each table is small
//! enough for direct code generation and a bounded inverse lookup.

use super::Result;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Code {
    pub len: u8,
    pub value: u32,
}

impl Code {
    pub fn with_amplitude(self, n: u8, signed: i32) -> Self {
        let value = if signed < 0 { signed - 1 } else { signed };
        Self {
            len: self.len + n,
            value: (self.value << n) | ((value as u32) & ((1 << n) - 1)),
        }
    }
}

pub(super) fn category(value: i32) -> u8 {
    (u32::BITS - value.unsigned_abs().leading_zeros()) as u8
}

#[derive(Clone)]
pub(super) struct Table {
    // Byte position of the segment size and of the 16 code counts.
    pub size_at: usize,
    pub counts_at: usize,
    pub counts: [u8; 16],
    pub values: Vec<u8>,
    pub codes: [Code; 256],
    first: [u32; 16],
    index: [usize; 16],
}

impl Table {
    pub fn parse(data: &[u8], size_at: usize, counts_at: usize, dc: bool) -> Result<Self> {
        let counts: [u8; 16] = *data.first_chunk().ok_or("truncated JPEG code counts")?;
        let n = counts.iter().map(|&v| usize::from(v)).sum::<usize>();
        if n == 0 || n > if dc { 12 } else { 162 } {
            return Err("invalid JPEG Huffman table size");
        }
        let values = data.get(16..16 + n).ok_or("truncated JPEG codes")?;
        let mut table = Self {
            size_at,
            counts_at,
            counts,
            values: values.to_vec(),
            codes: [Code::default(); 256],
            first: [0; 16],
            index: [0; 16],
        };
        table.assign(dc)?;
        Ok(table)
    }

    pub fn assign(&mut self, dc: bool) -> Result<()> {
        let mut code = 0u32;
        let mut index = 0;
        self.codes.fill(Code::default());
        for (j, &count) in self.counts.iter().enumerate() {
            self.first[j] = code;
            self.index[j] = index;
            // The all-ones code is reserved so entropy padding cannot
            // be mistaken for another symbol.
            if code + u32::from(count) >= 2 << j {
                return Err("oversubscribed JPEG Huffman table or all-ones code");
            }
            for _ in 0..count {
                let sym = *self.values.get(index).ok_or("short JPEG code table")?;
                let invalid = if dc {
                    sym > 11
                } else {
                    !matches!(sym, 0 | 0xf0) && !(1..=10).contains(&(sym & 15))
                };
                let entry = &mut self.codes[usize::from(sym)];
                if invalid || entry.len != 0 {
                    return Err("invalid or duplicate baseline symbol");
                }
                *entry = Code {
                    len: (j + 1) as u8,
                    value: code,
                };
                code += 1;
                index += 1;
            }
            code <<= 1;
        }
        if index != self.values.len() {
            return Err("trailing JPEG symbols");
        }
        Ok(())
    }

    pub fn symbol(&self, r: &mut Bits<'_>) -> Result<u8> {
        let mut word = 0;
        for j in 0..16 {
            word = (word << 1) | r.take(1)?;
            let idx = word.wrapping_sub(self.first[j]);
            if idx < u32::from(self.counts[j]) {
                return Ok(self.values[self.index[j] + idx as usize]);
            }
        }
        Err("invalid baseline Huffman code")
    }

    /// An optimized JPEG may omit unused DC categories. Add a leaf
    /// only after all existing codes. Neither the old canonical codes nor
    /// the order of their symbols can change.
    pub fn extend_dc(&mut self, n: u8) -> Result<()> {
        if n > 11 {
            return Err("DC differential out of range");
        }
        if self.codes[usize::from(n)].len != 0 {
            return Ok(());
        }
        let last = self
            .counts
            .iter()
            .rposition(|&v| v != 0)
            .ok_or("empty DC table")?;
        for j in last..16 {
            if self.first[j] + u32::from(self.counts[j]) + 1 < 2 << j {
                self.counts[j] += 1;
                self.values.push(n);
                return self.assign(true);
            }
        }
        Err("no spare JPEG Huffman code for this DC shift")
    }

    pub fn dc(&self, diff: i32) -> Result<Code> {
        let n = category(diff);
        if n > 11 || self.codes[usize::from(n)].len == 0 {
            return Err("missing DC symbol");
        }
        Ok(self.codes[usize::from(n)].with_amplitude(n, diff))
    }
}

pub(super) struct Bits<'a> {
    data: &'a [u8],
    pub at: usize,
    pub remaining: u8,
    byte: u8,
}

impl<'a> Bits<'a> {
    pub fn at(data: &'a [u8], at: usize) -> Self {
        Self {
            data,
            at,
            remaining: 0,
            byte: 0,
        }
    }

    fn next(&mut self) -> Result<u8> {
        let b = *self.data.get(self.at).ok_or("short JPEG data")?;
        self.at += 1;
        Ok(b)
    }

    pub fn take(&mut self, mut n: u8) -> Result<u32> {
        let mut out = 0;
        while n != 0 {
            if self.remaining == 0 {
                self.byte = self.next()?;
                if self.byte == 255 && self.next()? != 0 {
                    return Err("unexpected marker inside JPEG block");
                }
                self.remaining = 8;
            }
            let count = n.min(self.remaining);
            self.remaining -= count;
            out = (out << count) | (u32::from(self.byte >> self.remaining) & ((1 << count) - 1));
            n -= count;
        }
        Ok(out)
    }

    pub fn signed(&mut self, n: u8) -> Result<i32> {
        let v = self.take(n)? as i32;
        Ok(if n == 0 || v >= 1 << (n - 1) {
            v
        } else {
            v + 1 - (1 << n)
        })
    }

    pub fn marker(&mut self, marker: u8) -> Result<()> {
        let tail = self.remaining;
        if self.take(tail)? != (1 << tail) - 1 || self.next()? != 255 || self.next()? != marker {
            return Err("invalid JPEG padding or marker sequence");
        }
        Ok(())
    }
}
