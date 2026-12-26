//! A bounded second candidate for same-size, strongly related versions.
//! The first pass scores actual encoded chunks without storing anything.
//! Keep at most 16 MiB of encoded candidates, then regenerate only winning
//! chunks that did not fit. Neither pass needs a temporary copy of the file.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    sync::{Arc, Mutex},
};

use dits_core::{
    recipe::{Edit, Recipe, MAX_RECIPE},
    residual::{self, block_width, Part, Residual, MAX_MODEL},
};

use super::{
    extents::Extents, recipe::invalid, AddResult, ContentMap, ObjectError, ObjectStore, RepoError,
    Repository,
};
use crate::core::{Chunk, Hash, Hasher};

const KEEP: u64 = 16 << 20;

#[derive(Debug)]
struct Cached {
    hash:  Hash,
    bytes: u32,
    data:  Arc<[u8]>,
}

#[derive(Debug)]
pub(super) struct Residuals {
    size:  u64,
    parts: Vec<Part>,
    last:  Mutex<Option<Cached>>,
}

fn bad(s: &'static str) -> ObjectError {
    ObjectError::Io(io::Error::new(io::ErrorKind::InvalidData, s))
}

impl Residuals {
    pub(super) fn new(size: u64, parts: Vec<Part>) -> Self {
        Self { size, parts, last: Mutex::new(None) }
    }

    pub(super) fn check_available(&self, objects: &ObjectStore) -> Result<(), ObjectError> {
        for p in &self.parts {
            if !objects.has_chunk(&p.hash) {
                return Err(ObjectError::NotFound(p.hash.to_hex()));
            }
        }
        Ok(())
    }

    /// At most one independently authenticated error block is retained
    /// across seeks. The encoded and decoded sizes must match at every use.
    fn block(
        &self,
        objects: &ObjectStore,
        part: &Part,
        n: usize,
    ) -> Result<Arc<[u8]>, ObjectError> {
        let mut guard = self
            .last
            .lock()
            .map_err(|_| bad("residual cache failure"))?;
        if let Some(hit) = guard.as_ref().filter(|v| v.hash == part.hash) {
            if hit.data.len() != n || hit.bytes != part.bytes {
                return Err(bad("inconsistent residual extent"));
            }
            return Ok(hit.data.clone());
        }
        let chunk = objects.load_chunk(&part.hash)?;
        if chunk.size() != part.bytes as usize {
            return Err(bad("incorrect residual size"));
        }
        let data: Arc<[u8]> = residual::decode(&chunk.data, n).map_err(bad)?.into();
        *guard = Some(Cached { hash: part.hash, bytes: part.bytes, data: data.clone() });
        Ok(data)
    }

    pub(super) fn apply(
        &self,
        objects: &ObjectStore,
        offset: u64,
        out: &mut [u8],
    ) -> Result<(), ObjectError> {
        let end = offset + out.len() as u64;
        let width = block_width(self.size);
        let first = self
            .parts
            .partition_point(|p| u64::from(p.index) < offset / width);
        for p in &self.parts[first..] {
            let at = u64::from(p.index) * width;
            if at >= end {
                break;
            }
            let need = width.min(self.size - at);
            let delta = self.block(objects, p, need as usize)?;
            let lo = offset.max(at);
            let hi = end.min(at + need);
            let result = &mut out[(lo - offset) as usize..(hi - offset) as usize];
            for (x, &error) in result.iter_mut().zip(&delta[(lo - at) as usize..]) {
                *x = x.wrapping_add(error);
            }
        }
        Ok(())
    }
}

fn difference(prediction: &[u8], target: &mut [u8]) {
    for (x, &p) in target.iter_mut().zip(prediction) {
        *x = x.wrapping_sub(p);
    }
}

struct Trial<'a> {
    repo:   &'a Repository,
    map:    ContentMap,
    source: Vec<u8>,
    target: Vec<u8>,
}

impl Trial<'_> {
    fn errors(&mut self, offset: u64, n: usize) -> Result<&[u8], RepoError> {
        let prediction = &mut self.source[..n];
        if self.map.read_at(self.repo.objects(), offset, prediction)? != n {
            return Err(invalid("truncated residual predictor"));
        }
        let target = &mut self.target[..n];
        difference(prediction, target);
        Ok(target)
    }

    fn worthwhile(&mut self, file: &mut File, size: u64) -> Result<bool, RepoError> {
        let n = size.min(32 << 10);
        let mut changed = false;
        let mut related = false;
        for at in [0, (size - n) / 2, size - n] {
            file.seek(SeekFrom::Start(at))?;
            file.read_exact(&mut self.target[..n as usize])?;
            let errors = self.errors(at, n as usize)?;
            changed |= errors.iter().any(|&v| v != 0);
            related |= residual::plausible(errors);
            if changed && related {
                return Ok(true);
            }
            if n == size {
                break;
            }
        }
        Ok(false)
    }
}

impl Repository {
    pub(super) fn try_residual(
        &self,
        predictor: Edit,
        file: &mut File,
        limit: u64,
        result: &mut AddResult,
    ) -> Result<Option<(Recipe, Hash, u64)>, RepoError> {
        let size = predictor.length;
        let program = Recipe::Edit(predictor.clone());
        let model = program.encode().map_err(invalid)?.len();
        if model > MAX_MODEL || limit <= model as u64 + 17 + 40 + 13 {
            return Ok(None);
        }
        let map = match self.resolve_recipe(program) {
            Ok(m) => m,
            Err(_) => return Ok(None),
        };
        let width = block_width(size);
        let n = width.min(size) as usize;
        let mut trial = Trial { repo: self, map, source: vec![0; n], target: vec![0; n] };
        if !trial.worthwhile(file, size)? {
            return Ok(None);
        }
        let mut input = Extents::new(file)?;
        let mut parts = Vec::new();
        let mut cost = model as u64 + 17;
        let mut directory = cost;
        let mut recorded = HashSet::new();
        let mut cache = HashMap::new();
        let mut cached_bytes = 0;
        let mut target_hash = Hasher::new();
        for index in 0..size.div_ceil(width) {
            let offset = index * width;
            let n = width.min(size - offset) as usize;
            input.read_exact(&mut trial.target[..n])?;
            target_hash.update(&trial.target[..n]);
            let errors = trial.errors(offset, n)?;
            let Some(data) = residual::encode(errors).map_err(invalid)? else {
                continue;
            };
            let chunk = Chunk::new(data);
            let hash = chunk.hash;
            let bytes = chunk.size() as u32;
            directory += 40;
            cost += 40;
            if recorded.insert(hash) && !self.objects().has_chunk(&hash) {
                cost += u64::from(bytes);
                if cached_bytes + u64::from(bytes) <= KEEP {
                    cached_bytes += u64::from(bytes);
                    cache.insert(hash, chunk);
                }
            }
            if cost >= limit || directory > MAX_RECIPE as u64 {
                return Ok(None);
            }
            parts.push(Part { index: index as u32, bytes, hash });
        }
        if parts.is_empty() {
            return Ok(None);
        }
        let body = Residual { predictor, parts };
        body.output_size().map_err(invalid)?;
        // No object is touched until this candidate has won. A version
        // appears in the index only after the final exact replay in try_delta.
        recorded.clear();
        for p in &body.parts {
            if !recorded.insert(p.hash) || self.objects().has_chunk(&p.hash) {
                continue;
            }
            let chunk = if let Some(chunk) = cache.remove(&p.hash) {
                chunk
            } else {
                let at = u64::from(p.index) * width;
                let n = width.min(size - at) as usize;
                file.seek(SeekFrom::Start(at))?;
                file.read_exact(&mut trial.target[..n])?;
                let data = residual::encode(trial.errors(at, n)?)
                    .map_err(invalid)?
                    .ok_or_else(|| invalid("residual disappeared during add"))?;
                Chunk::new(data)
            };
            if chunk.hash != p.hash || chunk.size() != p.bytes as usize {
                return Err(invalid("residual changed during add"));
            }
            if self.objects().store_chunk(&chunk)? {
                result.new_bytes += u64::from(p.bytes);
            }
        }
        Ok(Some((Recipe::Residual(body), target_hash.finalize(), directory)))
    }
}
