//! Reading parts of a recorded file.
//!
//! [`Repository::materialize`] produces a whole file and proves that it is the
//! recorded one. Searching, comparing, archiving, and mounting need something
//! else: any range, in any order, without holding or writing the file. Both use
//! the same description of where the bytes come from.

use std::{
    collections::{HashMap, HashSet},
    io::{self, Read, Seek, SeekFrom},
    sync::{Arc, Mutex, OnceLock},
};

use dits_core::{assemble::Piece, recipe::Block};

use super::{
    materialize::{Body, VerifyOnly},
    mp4_layout::Segment,
    objects::{ObjectError, ObjectStore},
    recipe::{invalid, Layer, WINDOW},
    repository::{RepoError, Repository},
};
use crate::core::{Hash, Hasher, ManifestEntry};

/// Bounded reuse across nonadjacent blocks, for panel footage and
/// recurring tiles. Each opened map has its own verified immutable bytes.
/// Size and entry limits also apply to adversarial or tiny block lists.
#[derive(Debug)]
struct BlockCache(HashMap<(Hash, u64), OnceLock<Arc<[u8]>>>);

impl BlockCache {
    fn select(blocks: &[Block]) -> Option<Arc<Self>> {
        const MAX_ITEMS: usize = 2048;
        const CAPACITY: u64 = 96 << 20;
        if blocks.len() < 2 {
            return None;
        }
        let mut budget = CAPACITY;
        let mut counts = HashMap::<(Hash, u64), u32>::new();
        for block in blocks {
            let key = (block.hash, u64::from(block.size));
            if let Some(count) = counts.get_mut(&key) {
                *count += 1;
            } else if counts.len() < MAX_ITEMS && u64::from(block.size) <= budget {
                counts.insert(key, 1);
                budget -= u64::from(block.size);
            }
        }
        let selected = counts
            .into_iter()
            .filter(|(_, n)| *n > 1)
            .map(|(hash, _)| (hash, OnceLock::new()))
            .collect::<HashMap<_, _>>();
        (!selected.is_empty()).then(|| Arc::new(Self(selected)))
    }
}

/// Where each byte of a recorded file comes from.
///
/// It is independent of the repository it was made by, so that it can be kept
/// for as long as a file is open.
#[derive(Clone, Debug, Default)]
pub struct ContentMap {
    parts:    Vec<Part>,
    hot:      Option<Arc<BlockCache>>,
    repeated: Option<Arc<Repeated>>,
    layer:    Option<Arc<Layer>>,
    assembly: Option<Arc<ContentMap>>,
    size:     u64,
}

// At most one repeated unit per map. A run of holes or identical
// frames can be streamed without reopening the same object for each unit.
#[derive(Debug)]
struct Repeated {
    hash: Hash,
    unit: u64,
    data: OnceLock<Arc<[u8]>>,
}

#[derive(Clone, Debug)]
struct Part {
    start:  u64,
    size:   u64,
    source: Source,
}

#[derive(Clone, Debug)]
enum Source {
    Literal(Arc<[u8]>),
    Chunk(Hash, u64),
    Copy(u64),
    Fill(u8),
    Reverse(dits_core::reverse::Reverse),
    Video(Arc<Video>),
    Column(Arc<dits_core::column::Index>),
}

type VideoTail = (u64, Arc<Vec<u8>>);

// A seek needs at most the frames intersecting its range. A caller
// reading incrementally can reuse the final partial frame. Guard the
// cache only while copying its handle, never while traversing sources.
#[derive(Debug)]
struct Video {
    index:   dits_core::prores::Index,
    tail:    Mutex<Option<VideoTail>>,
    decoder: Mutex<dits_core::prores::Processor>,
}
impl Video {
    fn read(
        &self,
        mut pos: u64,
        mut out: &mut [u8],
        mut load: impl FnMut(u64, &mut [u8]) -> Result<(), ObjectError>,
    ) -> Result<(), ObjectError> {
        let invalid =
            |message| ObjectError::Io(io::Error::new(io::ErrorKind::InvalidData, message));
        while !out.is_empty() {
            let sample = self
                .index
                .sample(pos)
                .ok_or_else(|| invalid("missing DC frame"))?;
            let begin = (pos - sample.output_at) as usize;
            let size = (sample.output_size - begin).min(out.len());
            let saved = if begin > 0 {
                self.tail.lock().ok().and_then(|guard| {
                    guard
                        .as_ref()
                        .filter(|(at, _)| *at == sample.output_at)
                        .map(|(_, frame)| frame.clone())
                })
            } else {
                None
            };
            if let Some(frame) = saved {
                out[..size].copy_from_slice(&frame[begin..begin + size]);
            } else {
                let mut input = vec![0; sample.input_size];
                load(sample.input_at, &mut input)?;
                let mut decoder = self
                    .decoder
                    .lock()
                    .map_err(|_| invalid("DC reader failed"))?;
                let output = self
                    .index
                    .render_cached(sample, &input, &mut decoder)
                    .map_err(invalid)?;
                drop(decoder);
                out[..size].copy_from_slice(&output[begin..begin + size]);
                if begin + size < sample.output_size {
                    if let Ok(mut guard) = self.tail.lock() {
                        *guard = Some((sample.output_at, Arc::new(output)))
                    }
                }
            }
            pos += size as u64;
            out = &mut out[size..];
        }
        Ok(())
    }
}

impl ContentMap {
    pub(super) fn blocks(blocks: Vec<Block>) -> Self {
        let repeated = blocks
            .iter()
            .filter(|b| b.count > 1)
            .max_by_key(|b| u64::from(b.size) * u64::from(b.count))
            .map(|b| {
                Arc::new(Repeated { hash: b.hash, unit: u64::from(b.size), data: OnceLock::new() })
            });
        let mut map = Self { repeated, hot: BlockCache::select(&blocks), ..Self::default() };
        for b in blocks {
            map.push(
                u64::from(b.size) * u64::from(b.count),
                Source::Chunk(b.hash, u64::from(b.size)),
            );
        }
        map
    }

    pub(super) fn assembled(
        source: ContentMap,
        pieces: Vec<Piece>,
        objects: &ObjectStore,
    ) -> Result<Self, RepoError> {
        let mut map = Self::default();
        for piece in pieces {
            let size = piece.size();
            map.push(
                size,
                match piece {
                    Piece::Copy { at, .. } => Source::Copy(at),
                    Piece::Literal(bytes) => Source::Literal(bytes.into()),
                    Piece::Fill { value, .. } => Source::Fill(value),
                    Piece::Reverse(op) => Source::Reverse(op),
                    Piece::Prefix(p) => {
                        let mut input = vec![0; p.input as usize];
                        if source.read_at(objects, p.at, &mut input)? != input.len() {
                            return Err(invalid("short escaped prefix input"));
                        }
                        Source::Literal(p.replay(&input).map_err(invalid)?.into())
                    },
                    Piece::Column(field) => {
                        let spec = field.layout();
                        let mut table = vec![0; spec.table_bytes()];
                        if source.read_at(objects, spec.table, &mut table)? != table.len() {
                            return Err(invalid("short record size table"));
                        }
                        Source::Column(Arc::new(field.index(&table).map_err(invalid)?))
                    },
                    Piece::ProRes(run) => {
                        let mut table = vec![0; run.table_bytes()];
                        if !table.is_empty()
                            && source.read_at(objects, run.table_at(), &mut table)? != table.len()
                        {
                            return Err(invalid("short ProRes sample table"));
                        }
                        Source::Video(Arc::new(Video {
                            index:   run.index(&table).map_err(invalid)?,
                            tail:    Mutex::default(),
                            decoder: Mutex::default(),
                        }))
                    },
                },
            )
        }
        map.assembly = Some(Arc::new(source));
        Ok(map)
    }

    pub(super) fn edited(size: u64, layer: Layer) -> Self {
        Self { size, layer: Some(Arc::new(layer)), ..Self::default() }
    }

    pub(super) fn layer(&self) -> Option<&Layer> {
        self.layer.as_deref()
    }

    pub(super) fn period(&self) -> Option<u64> {
        if let Some(layer) = &self.layer {
            return layer.period();
        }
        if let [Part { source: Source::Chunk(_, unit), size, .. }] = self.parts.as_slice() {
            return (*unit < *size).then_some(*unit);
        }
        None
    }

    /// A repeated template can also exist underneath a small set of
    /// local corrections. Only matches_template windows may reuse it.
    pub(super) fn template_period(&self) -> Option<u64> {
        if let Some(layer) = &self.layer {
            return layer.template_period();
        }
        if let Some(repeated) = &self.repeated {
            return Some(repeated.unit);
        }
        self.period()
    }

    pub(super) fn matches_template(&self, offset: u64, end: u64) -> bool {
        if let Some(layer) = &self.layer {
            return layer.matches_template(offset, end);
        }
        if let Some(repeated) = &self.repeated {
            let Some(part) = self.part_at(offset) else {
                return false;
            };
            return end <= part.start + part.size
                && matches!(part.source, Source::Chunk(hash,unit)
                if hash==repeated.hash && part.start.is_multiple_of(unit) && unit==repeated.unit);
        }
        self.period().is_some()
    }

    pub(super) fn check_available(&self, objects: &ObjectStore) -> Result<(), RepoError> {
        if let Some(layer) = &self.layer {
            return layer.check_available(objects);
        }
        if let Some(base) = &self.assembly {
            return base.check_available(objects);
        }
        let mut checked = HashSet::new();
        for part in &self.parts {
            if let Source::Chunk(hash, unit) = part.source {
                if self
                    .hot
                    .as_ref()
                    .is_some_and(|ids| ids.0.contains_key(&(hash, unit)))
                    && !checked.insert(hash)
                {
                    continue;
                }
                if !objects.has_chunk(&hash) {
                    return Err(ObjectError::NotFound(hash.to_hex()).into());
                }
            }
        }
        Ok(())
    }

    pub(super) fn depth(&self) -> usize {
        if let Some(source) = &self.assembly {
            return 1 + source.depth();
        }
        self.layer
            .as_ref()
            .map_or(0, |layer| 1 + layer.base.depth())
    }

    /// Read each physical block in a run once. Feed all repetitions to
    /// both the logical digest and the consumer, including a short tail.
    pub(super) fn replay_blocks(
        &self,
        objects: &ObjectStore,
        sink: &mut dyn super::ContentSink,
    ) -> Result<Option<Hash>, RepoError> {
        if self.layer.is_some() || self.assembly.is_some() {
            return Ok(None);
        }
        let mut hash = Hasher::new();
        for part in &self.parts {
            let Source::Chunk(id, unit) = part.source else {
                return Err(invalid("expected a block"));
            };
            let data = self.load_unit(objects, &id, unit)?;
            if unit == 0 || !part.size.is_multiple_of(unit) {
                return Err(invalid("incorrect block length"));
            }
            for _ in 0..part.size / unit {
                hash.update(&data);
                sink.append(&data)?;
            }
        }
        Ok(Some(hash.finalize()))
    }

    /// Size of the file in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    fn push(&mut self, size: u64, source: Source) {
        if size > 0 {
            self.parts.push(Part { start: self.size, size, source });
            self.size += size;
        }
    }

    fn part_at(&self, offset: u64) -> Option<&Part> {
        let next = self
            .parts
            .partition_point(|part| part.start + part.size <= offset);
        self.parts.get(next)
    }

    /// Fill `buffer` from `offset`, and return how much was available. Only the
    /// chunks that overlap the range are loaded. Each is checked against its
    /// hash.
    pub fn read_at(
        &self,
        objects: &ObjectStore,
        offset: u64,
        buffer: &mut [u8],
    ) -> Result<usize, ObjectError> {
        let available = self.size.saturating_sub(offset).min(buffer.len() as u64) as usize;
        let buffer = &mut buffer[..available];
        if let Some(layer) = &self.layer {
            for (index, chunk) in buffer.chunks_mut(WINDOW).enumerate() {
                layer.read(objects, offset + (index * WINDOW) as u64, chunk)?;
            }
            return Ok(available);
        }
        if let Some(base) = &self.assembly {
            self.read_pieces(objects, base, offset, buffer)?;
            return Ok(available);
        }
        let mut filled = 0;
        while filled < buffer.len() {
            let Some(bytes) = self.bytes_at(objects, offset + filled as u64)? else {
                break;
            };
            let count = bytes.rest().len().min(buffer.len() - filled);
            buffer[filled..filled + count].copy_from_slice(&bytes.rest()[..count]);
            filled += count;
        }
        Ok(filled)
    }

    /// Use one verified chunk across successive short COPYs without
    /// retaining the source in memory. Nested maps remain range readers.
    fn read_pieces(
        &self,
        objects: &ObjectStore,
        base: &ContentMap,
        mut offset: u64,
        mut out: &mut [u8],
    ) -> Result<(), ObjectError> {
        let short = || {
            ObjectError::Io(io::Error::new(io::ErrorKind::UnexpectedEof, "short assembly input"))
        };
        let mut cache: Option<LoadedPart> = None;
        let mut read = |mut pos: u64, mut dest: &mut [u8]| -> Result<(), ObjectError> {
            if base.layer.is_some() || base.assembly.is_some() {
                if base.read_at(objects, pos, dest)? != dest.len() {
                    return Err(short());
                }
            } else {
                while !dest.is_empty() {
                    if !cache.as_ref().is_some_and(|c| c.contains(pos)) {
                        cache = base.bytes_at(objects, pos)?;
                    }
                    let Some(chunk) = cache.as_ref() else {
                        return Err(short());
                    };
                    let bytes = &chunk.data[(pos - chunk.start) as usize..];
                    let count = bytes.len().min(dest.len());
                    dest[..count].copy_from_slice(&bytes[..count]);
                    dest = &mut dest[count..];
                    pos += count as u64;
                }
            }
            Ok(())
        };
        while !out.is_empty() {
            let part = self.part_at(offset).ok_or_else(short)?;
            let local = offset - part.start;
            let n = (part.size - local).min(out.len() as u64) as usize;
            let (target, rest) = out.split_at_mut(n);
            match &part.source {
                Source::Literal(data) => target.copy_from_slice(&data[local as usize..][..n]),
                Source::Fill(value) => target.fill(*value),
                Source::Copy(at) => read(at + local, target)?,
                Source::Reverse(op) => {
                    if op.read(local, target, &mut read)? != n {
                        return Err(short());
                    }
                },
                Source::Video(video) => video.read(local, target, &mut read)?,
                Source::Column(c) => {
                    read(c.source_start() + local, target)?;
                    c.apply(local, target);
                },
                Source::Chunk(_, _) => return Err(short()),
            }
            offset += n as u64;
            out = rest;
        }
        Ok(())
    }

    fn load_unit(
        &self,
        objects: &ObjectStore,
        hash: &Hash,
        unit: u64,
    ) -> Result<Arc<[u8]>, ObjectError> {
        let cache = self
            .hot
            .as_ref()
            .and_then(|hot| hot.0.get(&(*hash, unit)))
            .or_else(|| {
                self.repeated
                    .as_ref()
                    .filter(|c| c.hash == *hash && c.unit == unit)
                    .map(|c| &c.data)
            });
        let data = if let Some(data) = cache.and_then(OnceLock::get) {
            data.clone()
        } else {
            let bytes: Arc<[u8]> = objects.load_chunk(hash)?.data.into();
            // An incorrect size must never populate the cache.
            if let Some(cache) = cache.filter(|_| bytes.len() as u64 == unit) {
                let _ = cache.set(bytes.clone());
            }
            bytes
        };
        if unit == 0 || data.len() as u64 != unit {
            return Err(ObjectError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "incorrect stored block length",
            )));
        }
        Ok(data)
    }

    /// The stored bytes around `offset`, or `None` at the end of the file.
    fn bytes_at(
        &self,
        objects: &ObjectStore,
        offset: u64,
    ) -> Result<Option<LoadedPart>, ObjectError> {
        if self.layer.is_some() || self.assembly.is_some() {
            let n = self.size.saturating_sub(offset).min(WINDOW as u64) as usize;
            if n == 0 {
                return Ok(None);
            }
            let mut data = vec![0; n];
            self.read_at(objects, offset, &mut data)?;
            return Ok(Some(LoadedPart { start: offset, position: 0, data: data.into() }));
        }
        let Some(part) = self.part_at(offset) else {
            return Ok(None);
        };
        let (data, unit): (Arc<[u8]>, u64) = match &part.source {
            Source::Reverse(_)
            | Source::Copy(_)
            | Source::Fill(_)
            | Source::Video(_)
            | Source::Column(_) => {
                return Err(ObjectError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "assembly without source",
                )))
            },
            Source::Literal(data) => (data.clone(), part.size),
            Source::Chunk(hash, unit) => (self.load_unit(objects, hash, *unit)?, *unit),
        };
        if data.len() as u64 != unit || unit == 0 {
            return Err(ObjectError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "a stored chunk does not have the recorded size",
            )));
        }
        let position = (offset - part.start) % unit;
        Ok(Some(LoadedPart { start: offset - position, position: position as usize, data }))
    }
}

/// One part of a file in memory.
struct LoadedPart {
    start:    u64,
    position: usize,
    data:     Arc<[u8]>,
}

impl LoadedPart {
    fn rest(&self) -> &[u8] {
        &self.data[self.position..]
    }

    fn contains(&self, offset: u64) -> bool {
        (self.start..self.start + self.data.len() as u64).contains(&offset)
    }
}

/// A recorded file that can be read like one on disk.
///
/// Every chunk is checked while it is read. Whether the file as a whole is the
/// recorded one is only known at its end: [`EntryReader::verify_to_end`] tells.
pub struct EntryReader<'a> {
    objects: &'a ObjectStore,
    map:     ContentMap,
    offset:  u64,
    loaded:  Option<LoadedPart>,
    /// Hash of everything before `offset`, while it was read without gaps.
    hasher:  Option<Hasher>,
    path:    String,
    expects: Hash,
}

impl EntryReader<'_> {
    /// Size of the file in bytes.
    pub fn size(&self) -> u64 {
        self.map.size()
    }

    /// Read what is left and check that the complete content is the recorded
    /// one. The file must have been read from the beginning without gaps.
    pub fn verify_to_end(mut self) -> Result<(), RepoError> {
        io::copy(&mut self, &mut io::sink())?;
        match self.hasher {
            Some(hasher) if hasher.finalize() == self.expects => Ok(()),
            _ => Err(RepoError::Unrestorable {
                path:   self.path,
                reason: "the bytes that were read do not match the recorded content hash"
                    .to_string(),
            }),
        }
    }
}

impl Read for EntryReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.offset >= self.map.size() || buffer.is_empty() {
            return Ok(0);
        }
        if !self
            .loaded
            .as_ref()
            .is_some_and(|part| part.contains(self.offset))
        {
            self.loaded = self
                .map
                .bytes_at(self.objects, self.offset)
                .map_err(|error| {
                    io::Error::new(io::ErrorKind::InvalidData, format!("{}: {error}", self.path))
                })?;
        }
        let Some(part) = &mut self.loaded else {
            return Ok(0);
        };
        part.position = (self.offset - part.start) as usize;
        let count = part.rest().len().min(buffer.len());
        buffer[..count].copy_from_slice(&part.rest()[..count]);
        if let Some(hasher) = &mut self.hasher {
            hasher.update(&buffer[..count]);
        }
        self.offset += count as u64;
        Ok(count)
    }
}

impl Seek for EntryReader<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let (base, distance) = match position {
            SeekFrom::Start(offset) => (offset, 0),
            SeekFrom::End(distance) => (self.map.size(), distance),
            SeekFrom::Current(distance) => (self.offset, distance),
        };
        let offset = base.checked_add_signed(distance).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "seek to a position before the start")
        })?;
        if offset == 0 {
            self.hasher = Some(Hasher::new());
        } else if offset != self.offset {
            self.hasher = None;
        }
        self.offset = offset;
        Ok(offset)
    }
}

impl Repository {
    /// Find out where the bytes of a recorded file come from.
    pub fn content_map(&self, entry: &ManifestEntry) -> Result<ContentMap, RepoError> {
        if let Some(recipe) = self.recipe(entry)? {
            return self.resolve_recipe(recipe);
        }
        self.ordinary_map(entry)
    }

    pub(super) fn ordinary_map(&self, entry: &ManifestEntry) -> Result<ContentMap, RepoError> {
        let mut map = ContentMap::default();
        match self.entry_body(entry)? {
            Body::Text(data) => map.push(data.len() as u64, Source::Literal(data.into())),
            Body::Layouts(mut layouts) => {
                // Old entries can be ambiguous about one header field. Only the
                // hash of the complete file tells which form is right.
                let chosen = if layouts.len() > 1 {
                    self.matching_layout(entry, &layouts, &mut VerifyOnly)?
                } else {
                    0
                };
                for segment in layouts.swap_remove(chosen) {
                    match segment {
                        Segment::Literal(data) => {
                            map.push(data.len() as u64, Source::Literal(data.into()))
                        },
                        Segment::Media { .. } => {
                            for chunk in &entry.chunks {
                                map.push(chunk.size, Source::Chunk(chunk.hash, chunk.size));
                            }
                        },
                    }
                }
            },
        }
        if map.size != entry.size {
            return Err(invalid("recorded length and range map disagree"));
        }
        Ok(map)
    }

    /// Read a recorded file without writing it anywhere.
    pub fn open_entry(&self, entry: &ManifestEntry) -> Result<EntryReader<'_>, RepoError> {
        Ok(EntryReader {
            objects: self.objects(),
            map:     self.content_map(entry)?,
            offset:  0,
            loaded:  None,
            hasher:  Some(Hasher::new()),
            path:    entry.path.clone(),
            expects: entry.content_hash,
        })
    }
}
