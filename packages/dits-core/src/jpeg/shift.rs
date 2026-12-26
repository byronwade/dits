use super::{codes::category, Image, Result, MAX_JPEG};
use crate::{
    assemble::{Assembly, Piece},
    entropy::Prefix,
    recipe::{Edit, Patch, Recipe},
    Hash, Hasher,
};

#[derive(Debug)]
pub enum Change {
    Fixed(Vec<Patch>),
    Repacked(Vec<Piece>),
}

#[derive(Debug)]
pub struct Shift {
    pub change: Change,
    pub input: usize,
    pub output: usize,
    pub expected: Hash,
    pub positions: Option<usize>,
    pub quantizer: u8,
    pub dc: i32,
    pub y_blocks: usize,
    pub intervals: usize,
    pub codes_added: usize,
    pub repacked: usize,
}

impl Shift {
    pub fn recipe(&self, manifest: Hash, path: String) -> Recipe {
        let size = self.input as u64;
        match &self.change {
            Change::Fixed(patches) => {
                let mut edit = Edit::source(manifest, path, size);
                edit.patches.clone_from(patches);
                Recipe::Edit(edit)
            }
            Change::Repacked(pieces) => Recipe::Assembly(Assembly {
                manifest,
                path,
                source_size: size,
                pieces: pieces.clone(),
            }),
        }
    }
}

fn copy(out: &mut Vec<Piece>, from: usize, to: usize) {
    if from < to {
        out.push(Piece::Copy {
            at: from as u64,
            length: (to - from) as u64,
        });
    }
}

/// Round to the nearest quantized DC step with ties away from zero.
/// Exact mode refuses quantization error. It does not disable clipping
/// or integer rounding in an external decoder.
pub fn shift(data: &[u8], delta: i16, exact: bool, fixed: bool) -> Result<Shift> {
    if delta == 0 || !(-255..=255).contains(&delta) {
        return Err("use a nonzero luma shift in -255..=255");
    }
    let image = Image::open(data)?;
    let q = i32::from(image.quant);
    let units = i32::from(delta) * 8;
    if exact && units % q != 0 {
        return Err("requested shift is not an exact multiple of the JPEG DC step");
    }
    let dc = units.signum() * ((units.abs() + q / 2) / q);
    if dc == 0 {
        return Err("requested shift rounds to zero");
    }
    let scan = image.scan(data, &mut ())?;
    if scan.low + dc < -1024 || scan.high + dc > 1023 {
        return Err("shift would exceed the baseline coefficient range");
    }

    let old = image.table(image.parts[0].dc)?;
    let mut new = old.clone();
    for start in &scan.intervals {
        new.extend_dc(category(start.dc + dc))?;
    }
    let added = new.values.len() - old.values.len();
    let mut pieces = Vec::new();
    let mut patches = Vec::new();
    let mut target = Vec::with_capacity(data.len());
    let mut cursor = 0;
    if added != 0 {
        if fixed {
            return Err("shift requires another DC code in the Huffman table");
        }
        let at = old.size_at;
        let end = old.counts_at + 16 + old.values.len();
        let size = u16::from_be_bytes([data[at], data[at + 1]])
            .checked_add(added as u16)
            .ok_or("oversized JPEG DHT")?;
        let mut header = size.to_be_bytes().to_vec();
        header.extend_from_slice(&data[at + 2..old.counts_at]);
        header.extend(new.counts);
        header.extend(&new.values);
        target.extend_from_slice(&data[..at]);
        target.extend_from_slice(&header);
        copy(&mut pieces, 0, at);
        pieces.push(Piece::Literal(header));
        cursor = end;
    }

    let mut repacked = 0;
    for part in &scan.intervals {
        let code = new.dc(part.dc + dc)?;
        let source = &data[part.at..part.end];
        let (prefix, replacement) = Prefix::plan(
            part.at as u64,
            source,
            part.len,
            part.pad,
            code.len,
            code.value,
        )?;
        let unchanged_layout = part.len == code.len && source.len() == replacement.len();
        if !unchanged_layout {
            if fixed {
                return Err("shift would move compressed data");
            }
            repacked += 1;
        }
        copy(&mut pieces, cursor, part.at);
        pieces.push(Piece::Prefix(prefix));
        if added == 0 && repacked == 0 {
            // With equal bit widths and total escape counts, the rest of
            // the interval keeps its positions. Save only the prefix bytes.
            let left = source
                .iter()
                .zip(&replacement)
                .position(|(a, b)| a != b)
                .ok_or("unchanged JPEG prefix")?;
            let right = source
                .iter()
                .zip(&replacement)
                .rposition(|(a, b)| a != b)
                .ok_or("unchanged JPEG prefix")?
                + 1;
            if right > 8 {
                return Err("unexpected JPEG prefix span");
            }
            patches.push(Patch {
                at: (part.at + left) as u64,
                remove: (right - left) as u64,
                data: replacement[left..right].to_vec(),
            });
        }
        if target.len() + (part.at - cursor) + replacement.len() > MAX_JPEG {
            return Err("JPEG output exceeds 64 MiB");
        }
        target.extend_from_slice(&data[cursor..part.at]);
        target.extend_from_slice(&replacement);
        cursor = part.end;
    }
    copy(&mut pieces, cursor, data.len());
    target.extend_from_slice(&data[cursor..]);
    let result = Image::open(&target)?.scan(&target, &mut ())?;
    if result.y_blocks != scan.y_blocks
        || result.low != scan.low + dc
        || result.high != scan.high + dc
    {
        return Err("could not verify shifted JPEG");
    }
    let positions = (target.len() == data.len())
        .then(|| target.iter().zip(data).filter(|(a, b)| a != b).count());
    Ok(Shift {
        change: if added == 0 && repacked == 0 {
            Change::Fixed(patches)
        } else {
            Change::Repacked(pieces)
        },
        input: data.len(),
        output: target.len(),
        expected: Hasher::hash(&target),
        positions,
        quantizer: image.quant,
        dc,
        y_blocks: scan.y_blocks,
        intervals: scan.intervals.len(),
        codes_added: added,
        repacked,
    })
}
