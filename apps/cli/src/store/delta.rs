//! Bounded exact alternatives to normal ingest. Choose a model from small
//! samples, collect every residual and independently replay the result. The
//! first persistent write happens only after the candidate wins.

use std::{
    collections::HashSet,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

use dits_core::{
    assemble::{infer, Assembly, SEARCH_LIMIT},
    pixels,
    predict::{choose, Corrections, OffsetFit, TableCompletion},
    recipe::{
        Block, Edit, Patch, Recipe, Transform, MAX_BLOCKS, MAX_BLOCK_SIZE, MAX_DEPTH, MAX_LITERAL,
        MAX_LOGICAL,
    },
    sample_layout::Container,
    samples,
    sites::{Sites, MAX_PATTERN},
};

use super::{
    recipe::{invalid, WINDOW},
    AddResult, ContentMap, RepoError, Repository, VerifyOnly,
};
use crate::core::{Chunk, Hash, Hasher, ManifestEntry};

/// Four million default FastCDC references can exceed the JSON index cap.
/// Use a compact binary run map for large originals instead.
pub(super) const LARGE_ORIGINAL: u64 = 512 << 20;
const SAMPLE: usize = 48 * 1024;

impl Repository {
    /// Try an edit against the committed version (never another working
    /// file). A rejected predictor is an ordinary lossless fallback.
    pub(super) fn try_delta(
        &self,
        manifest: Hash,
        base: &ManifestEntry,
        full: &Path,
        size: u64,
        result: &mut AddResult,
    ) -> Result<Option<ManifestEntry>, RepoError> {
        if base.is_git_text()
            || base.size == 0
            || base.size > MAX_LOGICAL
            || !(512..=MAX_LOGICAL).contains(&size)
        {
            return Ok(None);
        }
        let map = match self.content_map(base) {
            Ok(map) if map.depth() + 1 < MAX_DEPTH => map,
            Ok(_) => {
                // Near the hard replay bound, try an earlier recorded
                // version rather than unconditionally storing a new master.
                let (id, path) = match self.recipe(base)? {
                    Some(Recipe::Edit(e)) => (e.manifest, e.path),
                    Some(Recipe::Residual(r)) => (r.predictor.manifest, r.predictor.path),
                    Some(Recipe::Reapply(e)) => (e.manifest, e.path),
                    Some(Recipe::Assembly(e)) => (e.manifest, e.path),
                    _ => return Ok(None),
                };
                if path != base.path {
                    return Ok(None);
                }
                let Some(earlier) = self.load_manifest(&id)?.remove(&path) else {
                    return Ok(None);
                };
                return self.try_delta(id, &earlier, full, size, result);
            },
            Err(_) => return Ok(None),
        };
        let mut file = File::open(full)?;
        let mut edit = Edit::source(manifest, base.path.clone(), base.size);
        let hash = if base.size == size {
            self.aligned_delta(&map, base, &mut file, &mut edit)?
        } else if size.saturating_sub(base.size) <= MAX_LITERAL as u64 {
            if let Some(patch) = self.splice_delta(&map, &mut file, size)? {
                edit.patches.push(patch);
                Some(super::hash_file(full)?.0)
            } else {
                None
            }
        } else {
            None
        };
        if hash == Some(base.content_hash) && size == base.size {
            return Ok(Some(base.clone()));
        }
        // A sampled model with too many isolated corrections for the
        // literal grammar can still be a good entropy predictor.
        let candidate = if size == base.size {
            let mut predictor = Edit::source(manifest, base.path.clone(), size);
            if !matches!(edit.transform, Transform::Sites(_) | Transform::Tables(_)) {
                predictor.transform = edit.transform.clone();
            }
            Some(predictor)
        } else {
            None
        };
        let seek_copies =
            hash.is_none() || edit.patches.iter().map(|p| p.data.len() + 3).sum::<usize>() > 256;
        let mut best = if let Some(hash) = hash {
            let mut recipe = self.pack_insert(base, Recipe::Edit(edit))?;
            if map.depth() >= 3 {
                recipe = self.shorten(base, recipe)?;
            }
            let length = recipe.encode().map_err(invalid)?.len() as u64;
            Some((recipe, hash, length))
        } else {
            None
        };
        // Whole-sample reorders often share no long forward runs.
        // Only skip the ordinary copy search after an exact replay.
        let mut seek_copies = seek_copies;
        if seek_copies && size == base.size {
            if let Some(reverse) = self.reversed_delta(&map, manifest, base, &mut file, full)? {
                if best.as_ref().is_none_or(|(_, _, n)| reverse.2 < *n) {
                    best = Some(reverse);
                    seek_copies = false;
                }
            }
        }
        if seek_copies && size.max(base.size) <= SEARCH_LIMIT {
            // For short exports, also look for moved and duplicated ranges.
            // Do not commit either description until the smaller one wins.
            let mut old = vec![0; base.size as usize];
            if map.read_at(self.objects(), 0, &mut old).ok() == Some(old.len())
                && Hasher::hash(&old) == base.content_hash
            {
                let mut new = vec![0; size as usize];
                file.rewind()?;
                file.read_exact(&mut new)?;
                if let Some(pieces) = infer(&old, &new) {
                    let recipe = Recipe::Assembly(Assembly {
                        manifest,
                        path: base.path.clone(),
                        source_size: base.size,
                        pieces,
                    });
                    let length = recipe.encode().map_err(invalid)?.len() as u64;
                    if best.as_ref().is_none_or(|(_, _, n)| length < *n) {
                        best = Some((recipe, Hasher::hash(&new), length));
                    }
                }
            }
        }
        if best.is_none() && size.max(base.size) > SEARCH_LIMIT {
            // For long clips, avoid loading either movie. Hints only find
            // possible copies. Hash the actual input independently of them.
            if let Some(pieces) = self.long_cuts(&map, base.content_hash, &mut file, size)? {
                let recipe = Recipe::Assembly(Assembly {
                    manifest,
                    path: base.path.clone(),
                    source_size: base.size,
                    pieces,
                });
                let length = recipe.encode().map_err(invalid)?.len() as u64;
                best = Some((recipe, super::hash_file(full)?.0, length));
            }
        }
        if let Some(predictor) = candidate {
            let limit = best
                .as_ref()
                .map_or(size / 2, |(_, _, bytes)| (*bytes).min(size / 2));
            // Do not add another scan to already compact descriptions.
            if limit > 192.max(size / 1_000_000) {
                if let Some(winner) = self.try_residual(predictor, &mut file, limit, result)? {
                    best = Some(winner);
                }
            }
        }
        let Some((recipe, hash, bytes)) = best else {
            return Ok(None);
        };
        if bytes >= size / 2 {
            return Ok(None);
        }
        // Prove the exact target from the recorded base and serialized form.
        let replay = self
            .resolve_recipe(recipe.clone())?
            .replay(self.objects(), &mut VerifyOnly)?;
        if replay != hash {
            return Err(invalid("candidate did not reproduce the input file"));
        }
        let (entry, fresh) = self.publish_recipe(&recipe, &base.path, hash)?;
        result.recipe_files += 1;
        result.recipe_bytes += bytes;
        if fresh {
            result.new_bytes += bytes;
        }
        Ok(Some(entry))
    }

    fn reversed_delta(
        &self,
        map: &ContentMap,
        manifest: Hash,
        base: &ManifestEntry,
        file: &mut File,
        full: &Path,
    ) -> Result<Option<(Recipe, Hash, u64)>, RepoError> {
        let size = base.size;
        let mut prefix = vec![0; size.min(dits_core::sample_layout::LIMIT as u64) as usize];
        if map.read_at(self.objects(), 0, &mut prefix).ok() != Some(prefix.len()) {
            return Ok(None);
        }
        let mut target_hash = None;
        'candidate: for op in dits_core::reverse::candidates(&prefix, size) {
            let plan = Assembly::reverse(manifest, base.path.clone(), size, op).map_err(invalid)?;
            let recipe = Recipe::Assembly(plan);
            // A candidate can hit a chain limit on a previously edited
            // file. Ordinary lossless ingest is always available.
            let Ok(trial) = self.resolve_recipe(recipe.clone()) else {
                continue;
            };
            let mut a = [0u8; 2048];
            let mut b = [0u8; 2048];
            for pos in [op.start(), op.start() + op.length() / 2, size.saturating_sub(2048)] {
                let n = (size - pos).min(a.len() as u64) as usize;
                file.seek(SeekFrom::Start(pos))?;
                file.read_exact(&mut a[..n])?;
                if trial.read_at(self.objects(), pos, &mut b[..n]).ok() != Some(n)
                    || a[..n] != b[..n]
                {
                    continue 'candidate;
                }
            }
            let identity = match target_hash {
                Some(hash) => hash,
                None => *target_hash.insert(super::hash_file(full)?.0),
            };
            if trial.replay(self.objects(), &mut VerifyOnly)? == identity {
                let bytes = recipe.encode().map_err(invalid)?.len() as u64;
                return Ok(Some((recipe, identity, bytes)));
            }
        }
        Ok(None)
    }

    fn aligned_delta(
        &self,
        map: &ContentMap,
        base: &ManifestEntry,
        file: &mut File,
        edit: &mut Edit,
    ) -> Result<Option<Hash>, RepoError> {
        let size = base.size;
        let mut sample = Vec::new();
        let mut target = Vec::new();
        let len = size.min(SAMPLE as u64);
        let positions = if size < 3 * len {
            vec![0]
        } else {
            vec![0, (size - len) / 2, (size - len)]
        };
        for pos in positions {
            let offset = pos - pos % 12;
            let begin = sample.len();
            sample.resize(begin + len as usize, 0);
            target.resize(sample.len(), 0);
            if map
                .read_at(self.objects(), offset, &mut sample[begin..])
                .ok()
                != Some(len as usize)
            {
                return Ok(None);
            }
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut target[begin..])?;
        }
        let prefix = &sample[..len as usize];
        let typed = Container::guess(prefix, size)
            .and_then(|container| container.layout(prefix, size).ok())
            .and_then(|layout| {
                [Some(layout.primary), layout.red]
                    .into_iter()
                    .flatten()
                    .filter_map(|f| samples::infer(f, prefix, &target[..prefix.len()]))
                    .max_by_key(|&(_, saved)| saved)
                    .map(|(s, _)| s)
            })
            .or_else(|| {
                let field = pixels::Container::guess(prefix)?
                    .parse(prefix, size)
                    .ok()?
                    .byte_field()?;
                samples::infer(field, prefix, &target[..prefix.len()]).map(|(s, _)| s)
            });
        let transform = typed
            .map(Transform::Samples)
            .or_else(|| choose(&sample, &target, size));
        let exact_offset = transform.as_ref().is_some_and(|model| {
            if !matches!(model, Transform::Add { .. }) {
                return false;
            }
            let mut trial = sample.clone();
            model.apply(0, &mut trial).is_ok() && trial == target
        });
        let mut fit = if typed.is_none() && !exact_offset {
            OffsetFit::with_repairs(&sample, &target, size, false)
        } else {
            None
        };
        let mut words = if typed.is_none() {
            OffsetFit::with_repairs(&sample, &target, size, true)
        } else {
            None
        };
        if transform.is_none() && fit.is_none() && words.is_none() {
            return Ok(None);
        }
        let mut corrections = transform.as_ref().map(|_| Corrections::default());
        edit.transform = transform.unwrap_or(Transform::Identity);
        let mut completion = TableCompletion::new(&edit.transform, &sample);
        let mut source_hash = Hasher::new();
        let mut target_hash = Hasher::new();
        let mut pos = 0;
        let mut input = super::extents::Extents::new(file)?;
        let mut old = vec![0; size.min(WINDOW as u64) as usize];
        let mut new = vec![0; old.len()];
        let budget = (size / 2).min(MAX_LITERAL as u64) as usize;
        while pos < size {
            let end = size.min(pos + old.len() as u64);
            let stop = if let Some(model) = typed {
                model.field.cover(end, end).map_err(invalid)?.0
            } else {
                end
            };
            let n = (stop - pos) as usize;
            if map.read_at(self.objects(), pos, &mut old[..n]).ok() != Some(n) {
                return Ok(None);
            }
            source_hash.update(&old[..n]);
            input.read_exact(&mut new[..n])?;
            target_hash.update(&new[..n]);
            if fit
                .as_mut()
                .is_some_and(|f| !f.extend(&old[..n], &new[..n]))
            {
                fit = None;
            }
            if words
                .as_mut()
                .is_some_and(|f| !f.extend(&old[..n], &new[..n]))
            {
                words = None;
            }
            if let Some(residuals) = &mut corrections {
                if let Some(tables) = &mut completion {
                    tables.observe(&mut edit.transform, pos, &old[..n], &new[..n]);
                }
                edit.transform.apply(pos, &mut old[..n]).map_err(invalid)?;
                if !residuals.extend(&old[..n], &new[..n], budget) {
                    corrections = None;
                }
            }
            if corrections.is_none() && fit.is_none() && words.is_none() {
                return Ok(None);
            }
            pos += n as u64;
        }
        if source_hash.finalize() != base.content_hash {
            return Ok(None);
        }
        let patches = corrections.map(Corrections::finish);
        let cost = |repairs: &[Patch]| repairs.iter().map(|r| 3 + r.data.len()).sum::<usize>();
        if let Some((transform, repairs)) = [fit, words]
            .into_iter()
            .flatten()
            .filter_map(OffsetFit::finish_edit)
            .min_by_key(|(_, p)| cost(p))
        {
            if patches
                .as_ref()
                .is_none_or(|p| cost(p) > 34 + cost(&repairs))
            {
                edit.transform = transform;
                edit.patches = repairs;
                return Ok(Some(target_hash.finalize()));
            }
        }
        let Some(patches) = patches else {
            return Ok(None);
        };
        // A repeated field (a material ID, header table, etc.) may have
        // irregular spacing. Both encodings pay identical offset gaps.
        // Each original run also costs at least two length bytes.
        if let Some(first) = patches.first() {
            let width = first.data.len();
            if edit.transform == Transform::Identity
                && width <= MAX_PATTERN
                && patches.len() * (width + 2) > width + 9
                && patches
                    .iter()
                    .all(|p| p.data == first.data && p.remove == width as u64)
            {
                let offsets = patches.iter().map(|p| p.at).collect();
                let sites = Sites::replace(offsets, first.data.clone()).map_err(invalid)?;
                edit.transform = Transform::Sites(sites);
                return Ok(Some(target_hash.finalize()));
            }
        }
        edit.patches = patches;
        Ok(Some(target_hash.finalize()))
    }

    /// Maximal common prefix and suffix turn a trim, paste or insertion
    /// into one splice even when every later byte has shifted.
    fn splice_delta(
        &self,
        map: &ContentMap,
        file: &mut File,
        size: u64,
    ) -> Result<Option<Patch>, RepoError> {
        let overlap = map.size().min(size);
        let mut old = vec![0; overlap.min(WINDOW as u64) as usize];
        let mut new = vec![0; old.len()];
        let mut prefix = 0;
        let mut suffix = 0;
        for reverse in [false, true] {
            while prefix + suffix < overlap {
                let n = (overlap - prefix - suffix).min(old.len() as u64);
                let left = if reverse {
                    map.size() - suffix - n
                } else {
                    prefix
                };
                let right = if reverse { size - suffix - n } else { prefix };
                let n = n as usize;
                if map.read_at(self.objects(), left, &mut old[..n]).ok() != Some(n) {
                    return Ok(None);
                }
                file.seek(SeekFrom::Start(right))?;
                file.read_exact(&mut new[..n])?;
                if old[..n] == new[..n] {
                    if reverse {
                        suffix += n as u64;
                    } else {
                        prefix += n as u64;
                    }
                    continue;
                }
                let pairs = old[..n].iter().zip(&new[..n]);
                if reverse {
                    suffix += pairs.rev().take_while(|(a, b)| a == b).count() as u64;
                } else {
                    prefix += pairs.take_while(|(a, b)| a == b).count() as u64;
                }
                break;
            }
        }
        let literal = size - prefix - suffix;
        if literal > MAX_LITERAL as u64 || literal >= size / 2 {
            return Ok(None);
        }
        let mut data = vec![0; literal as usize];
        file.seek(SeekFrom::Start(prefix))?;
        file.read_exact(&mut data)?;
        Ok(Some(Patch { at: prefix, remove: map.size() - prefix - suffix, data }))
    }

    /// The block list itself is an immutable recipe. A long run of identical
    /// frames or empty extents retains one reference, independent of duration.
    pub(super) fn store_large(
        &self,
        path: &str,
        full: &Path,
        size: u64,
        result: &mut AddResult,
    ) -> Result<ManifestEntry, RepoError> {
        if size > MAX_LOGICAL {
            return Err(invalid("file exceeds the 16 TiB recipe limit"));
        }
        let mut file = File::open(full)?;
        let mut input = super::extents::Extents::new(&mut file)?;
        let width = if size <= WINDOW as u64 * MAX_BLOCKS as u64 {
            WINDOW
        } else {
            16 << 20
        };
        self.read_blocks(path, size, width, result, |buffer| input.read_exact(buffer))
    }

    pub(super) fn read_blocks(
        &self,
        path: &str,
        size: u64,
        width: usize,
        result: &mut AddResult,
        mut read: impl FnMut(&mut [u8]) -> std::io::Result<()>,
    ) -> Result<ManifestEntry, RepoError> {
        if !(1..=MAX_LOGICAL).contains(&size)
            || !(1..=MAX_BLOCK_SIZE as usize).contains(&width)
            || size.div_ceil(width as u64) > MAX_BLOCKS as u64
        {
            return Err(invalid(
                "expected 1 to 1,048,576 blocks of at most 16 MiB, up to 16 TiB total",
            ));
        }
        let mut hasher = Hasher::new();
        let mut blocks: Vec<Block> = Vec::new();
        let mut remaining = size;
        let mut seen = HashSet::new();
        let mut current = vec![0; width];
        let mut previous = Vec::new();
        while remaining > 0 {
            current.resize(remaining.min(width as u64) as usize, 0);
            read(&mut current)?;
            hasher.update(&current);
            let n = current.len() as u64;
            remaining -= n;
            if current == previous {
                blocks.last_mut().unwrap().count += 1;
                result.dedup_bytes += n;
                result.dedup_chunks += 1;
                continue;
            }
            let chunk = Chunk::new(current);
            // A duplicate unit already written in this pass needs no
            // second store. Persisted replay below still checks its bytes.
            if seen.insert(chunk.hash) && self.objects().store_chunk(&chunk)? {
                result.new_bytes += n;
                result.new_chunks += 1;
            } else {
                result.dedup_bytes += n;
                result.dedup_chunks += 1;
            }
            blocks.push(Block { hash: chunk.hash, size: n as u32, count: 1 });
            current = previous;
            previous = chunk.data;
        }
        let recipe = Recipe::Blocks(blocks);
        let (entry, fresh) = self.publish_recipe(&recipe, path, hasher.finalize())?;
        if fresh {
            result.new_bytes += entry.chunks[0].size;
        }
        result.recipe_files += 1;
        result.recipe_bytes += entry.chunks[0].size;
        self.materialize(&entry, &mut VerifyOnly)?;
        Ok(entry)
    }
}
