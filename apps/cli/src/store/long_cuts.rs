//! Find long MOVEs and COPYs without buffering a feature-length file.
//! A bounded sparse index suggests candidate offsets; it is never stored
//! and never substitutes for comparing the recorded source with the input.

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
};

use dits_core::{
    anchors::{Anchors, WIDTH},
    assemble::{Piece, MAX_PIECES},
    recipe::MAX_LITERAL,
};

use super::{
    recipe::{invalid, WINDOW},
    ContentMap, RepoError, Repository,
};
use crate::core::{Hash, Hasher};

/// Extend an exactly matched prefix. Most work here is on equal buffers.
fn common(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    if a[..n] == b[..n] {
        return n;
    }
    let mut pos = 0;
    while pos + 4096 <= n && a[pos..pos + 4096] == b[pos..pos + 4096] {
        pos += 4096;
    }
    pos + a[pos..n]
        .iter()
        .zip(&b[pos..n])
        .take_while(|(a, b)| a == b)
        .count()
}

#[derive(Default)]
struct Hit {
    literal: usize,
    at:      u64,
    length:  usize,
}

struct Search<'a> {
    repo:     &'a Repository,
    map:      &'a ContentMap,
    hints:    Anchors,
    left:     u64,
    original: Vec<u8>,
    target:   Vec<u8>,
}

impl Search<'_> {
    /// Charge all speculative large comparisons. Pathological repetitions
    /// should cost at most a few extra passes, including failed guesses.
    fn read(&mut self, file: &mut File, position: u64, n: usize) -> Result<bool, RepoError> {
        let Some(remaining) = self.left.checked_sub(n as u64) else {
            return Ok(false);
        };
        self.left = remaining;
        file.seek(SeekFrom::Start(position))?;
        file.read_exact(&mut self.target[..n])?;
        Ok(true)
    }

    fn find(&mut self, length: usize) -> Option<Hit> {
        let bytes = &self.target[..length];
        let mut best = Hit::default();
        let mut last = None;
        // Constant data is common in media. Skip repeated guesses for the
        // same alignment, and cap work even for collisions at every byte.
        for (i, at) in self.hints.candidates(bytes).take(256) {
            let shift = at.wrapping_sub(i as u64);
            if last == Some(shift) {
                continue;
            }
            last = Some(shift);
            let back = (i as u64).min(at) as usize;
            let start = at - back as u64;
            let n = (self.map.size() - start).min((length - i + back) as u64) as usize;
            if n <= best.length || n < back + WIDTH {
                continue;
            }
            let Some(remaining) = self.left.checked_sub(n as u64) else {
                break;
            };
            self.left = remaining;
            let old = &mut self.original[..n];
            if self.map.read_at(self.repo.objects(), start, old).ok()? != n {
                return None;
            }
            let suffix = common(&old[back..], &bytes[i..]);
            if suffix < WIDTH {
                continue;
            }
            let prefix = old[..back]
                .iter()
                .rev()
                .zip(bytes[..i].iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            if prefix + suffix > best.length {
                best = Hit {
                    literal: i - prefix,
                    at:      at - prefix as u64,
                    length:  prefix + suffix,
                };
            }
            if suffix == length - i || best.length >= 64 * 1024 {
                break;
            }
        }
        (best.length >= 256).then_some(best)
    }

    fn run(mut self, file: &mut File, size: u64) -> Result<Option<Vec<Piece>>, RepoError> {
        let mut pos = 0;
        let mut pieces = Vec::new();
        let mut literals = MAX_LITERAL;
        while pos < size {
            if pieces.len() >= MAX_PIECES {
                return Ok(None);
            }
            // First try continuing at the current alignment, including
            // byte zero on the first pass.
            let at = match pieces.last() {
                Some(Piece::Copy { at, length }) => at + length,
                _ => 0,
            };
            let n = (self.map.size() - at).min(size - pos).min(WINDOW as u64) as usize;
            if n > 0 {
                if !self.read(file, pos, n)? {
                    return Ok(None);
                }
                if self
                    .map
                    .read_at(self.repo.objects(), at, &mut self.original[..n])
                    .ok()
                    != Some(n)
                {
                    return Ok(None);
                }
                let matched = common(&self.original[..n], &self.target[..n]) as u64;
                if matched != 0 {
                    if let Some(Piece::Copy { length, .. }) = pieces.last_mut() {
                        *length += matched;
                    } else {
                        pieces.push(Piece::Copy { at, length: matched });
                    }
                    pos += matched;
                    if matched == n as u64 {
                        continue;
                    }
                }
            }
            let available = size - pos;
            // Grow lookahead only after a missed probe. Once we exhaust
            // the literal budget plus one stride, give up on this model.
            let limit = (literals + self.hints.stride() + WIDTH)
                .min(available.min(usize::MAX as u64) as usize);
            let mut probe = limit.min(self.hints.stride() + 65536);
            let hit = loop {
                if !self.read(file, pos, probe)? {
                    return Ok(None);
                }
                if let Some(hit) = self.find(probe) {
                    break Some(hit);
                }
                if probe == limit {
                    break None;
                }
                probe = (2 * probe).min(limit);
            };
            let Some(hit) = hit else {
                if available <= literals as u64 && !pieces.is_empty() {
                    pieces.push(Piece::Literal(self.target[..available as usize].to_vec()));
                    break;
                }
                return Ok(None);
            };
            if hit.literal > literals {
                return Ok(None);
            }
            if hit.literal > 0 {
                literals -= hit.literal;
                pieces.push(Piece::Literal(self.target[..hit.literal].to_vec()));
            }
            pieces.push(Piece::Copy { at: hit.at, length: hit.length as u64 });
            pos += (hit.literal + hit.length) as u64;
        }
        Ok((pieces.len() <= MAX_PIECES).then_some(pieces))
    }
}

impl Repository {
    pub(super) fn long_cuts(
        &self,
        map: &ContentMap,
        hash: Hash,
        file: &mut File,
        size: u64,
    ) -> Result<Option<Vec<Piece>>, RepoError> {
        if size.min(map.size()) < 1 << 20 {
            return Ok(None);
        }
        let mut hints = Anchors::new(map.size()).map_err(invalid)?;
        let capacity = (MAX_LITERAL + hints.stride() + WIDTH).max(WINDOW);
        let mut original = vec![0; capacity];
        let mut digest = Hasher::new();
        let mut pos = 0;
        while pos < map.size() {
            let n = (map.size() - pos).min(WINDOW as u64) as usize;
            if map.read_at(self.objects(), pos, &mut original[..n]).ok() != Some(n) {
                return Ok(None);
            }
            digest.update(&original[..n]);
            hints.sample(pos, &original[..n]).map_err(invalid)?;
            pos += n as u64;
        }
        if digest.finalize() != hash {
            return Ok(None);
        }
        Search {
            repo: self,
            map,
            hints,
            left: 4 * size + (64 << 20),
            original,
            target: vec![0; capacity],
        }
        .run(file, size)
    }
}
