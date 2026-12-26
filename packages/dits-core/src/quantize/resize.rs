//! Minimal sample table updates for a contiguous, self-contained movie.
//! Positions are in the original file. Assembly applies them simultaneously.

use super::{Result, VideoTrack, MAX_MOOV};

/// An exact substitution, before the source movie is moved or resized.
pub struct TableEdit {
    pub at: u64,
    pub remove: usize,
    pub data: Vec<u8>,
}

#[derive(Debug)]
struct Length {
    payload: usize,
    size: usize,
    wide: bool,
}

impl Length {
    fn update(&self, origin: u64, extra: usize) -> Result<TableEdit> {
        let length = self.size + extra + if self.wide { 16 } else { 8 };
        let data = number(length as u64, self.wide)?;
        Ok(TableEdit {
            // In a wide atom the 64-bit size immediately precedes
            // the payload. In an ordinary atom the type follows it.
            at: origin + self.payload as u64 - 8,
            remove: data.len(),
            data,
        })
    }
}

fn number(n: u64, wide: bool) -> Result<Vec<u8>> {
    Ok(if wide {
        n.to_be_bytes().to_vec()
    } else {
        u32::try_from(n)
            .map_err(|_| "a 32-bit MOV field cannot represent the new value")?
            .to_be_bytes()
            .to_vec()
    })
}

#[derive(Debug)]
pub(super) struct Tables {
    movie_length: usize,
    lengths: Vec<Length>,
    first_sample: Vec<usize>,
    offsets: usize,
    wide: bool,
    media: u64,
}

impl Tables {
    pub(super) fn new(
        moov: &[u8],
        ancestors: [&[u8]; 5],
        first_sample: Vec<usize>,
        chunks: &[u8],
        wide: bool,
        media: u64,
    ) -> Result<Self> {
        let mut lengths = Vec::new();
        for part in ancestors {
            let payload = part.as_ptr() as usize - moov.as_ptr() as usize;
            let size = part.len();
            let wide = super::be32(moov, payload - 8)? as usize != size + 8;
            lengths.push(Length {
                payload,
                size,
                wide,
            });
        }
        Ok(Self {
            movie_length: moov.len(),
            lengths,
            first_sample,
            offsets: chunks.as_ptr() as usize - moov.as_ptr() as usize,
            wide,
            media,
        })
    }
}

impl VideoTrack {
    /// Author a new size table without repacking unrelated metadata.
    /// If the common-size encoding no longer fits, grow stsz and its
    /// ancestors. Relocate every chunk whose first sample has moved.
    pub fn resize(
        &self,
        moov_payload: u64,
        wide_moov: bool,
        sizes: &[u32],
    ) -> Result<Vec<TableEdit>> {
        let table = &self.tables;
        if self.shared.is_some()
            || sizes.len() != self.sizes.len()
            || sizes.is_empty()
            || sizes.contains(&0)
            || moov_payload < if wide_moov { 16 } else { 8 }
            || moov_payload > crate::recipe::MAX_LOGICAL
        {
            return Err("invalid MOV resize request");
        }
        let mut edits = Vec::new();
        if sizes == self.sizes {
            return Ok(edits);
        }
        let common = self.size_table.is_none();
        let grow = common && sizes.iter().any(|&len| len != sizes[0]);
        let extra = if grow { 4 * sizes.len() } else { 0 };
        if table.movie_length + extra > MAX_MOOV {
            return Err("expanded movie table exceeds metadata limit");
        }
        let stsz = table.lengths.last().ok_or("missing stsz")?;
        let at = moov_payload + stsz.payload as u64;
        if grow {
            let movie = Length {
                payload: 0,
                size: table.movie_length,
                wide: wide_moov,
            };
            for item in std::iter::once(&movie).chain(&table.lengths) {
                edits.push(item.update(moov_payload, extra)?);
            }
        }
        if common && !grow {
            edits.push(TableEdit {
                at: at + 4,
                remove: 4,
                data: sizes[0].to_be_bytes().to_vec(),
            });
        } else {
            let mut data = Vec::with_capacity(8 + 4 * sizes.len());
            if grow {
                data.extend(0u32.to_be_bytes());
                data.extend((sizes.len() as u32).to_be_bytes());
            }
            for size in sizes {
                data.extend(size.to_be_bytes());
            }
            edits.push(TableEdit {
                at: if grow { at + 4 } else { at + 12 },
                remove: if grow { 8 } else { 4 * sizes.len() },
                data,
            });
        }
        let mut new = table.media
            + if moov_payload < table.media {
                extra as u64
            } else {
                0
            };
        let mut old = table.media;
        let mut changed = false;
        let mut offsets = Vec::new();
        let mut sample = 0;
        for &first in &table.first_sample {
            if first < sample || first >= sizes.len() {
                return Err("invalid chunk boundary");
            }
            for (&a, &b) in self.sizes[sample..first].iter().zip(&sizes[sample..first]) {
                old += u64::from(a);
                new += u64::from(b);
            }
            changed |= new != old;
            offsets.extend(number(new, table.wide)?);
            sample = first;
        }
        if changed {
            edits.push(TableEdit {
                at: moov_payload + table.offsets as u64,
                remove: offsets.len(),
                data: offsets,
            });
        }
        Ok(edits)
    }
}
