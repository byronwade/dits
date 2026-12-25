//! Reading parts of a recorded file.
//!
//! [`Repository::materialize`] produces a whole file and proves that it is the
//! recorded one. Searching, comparing, archiving, and mounting need something
//! else: any range, in any order, without holding or writing the file. Both use
//! the same description of where the bytes come from.

use std::{
    io::{self, Read, Seek, SeekFrom},
    sync::Arc,
};

use super::{
    materialize::{Body, VerifyOnly},
    mp4_layout::Segment,
    objects::{ObjectError, ObjectStore},
    repository::{RepoError, Repository},
};
use crate::core::{Hash, Hasher, ManifestEntry};

/// Where each byte of a recorded file comes from.
///
/// It is independent of the repository it was made by, so that it can be kept
/// for as long as a file is open.
#[derive(Clone, Debug, Default)]
pub struct ContentMap {
    parts: Vec<Part>,
    size:  u64,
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
    Chunk(Hash),
}

impl ContentMap {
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

    /// The stored bytes around `offset`, or `None` at the end of the file.
    fn bytes_at(
        &self,
        objects: &ObjectStore,
        offset: u64,
    ) -> Result<Option<LoadedPart>, ObjectError> {
        let Some(part) = self.part_at(offset) else {
            return Ok(None);
        };
        let data: Arc<[u8]> = match &part.source {
            Source::Literal(data) => data.clone(),
            Source::Chunk(hash) => objects.load_chunk(hash)?.data.into(),
        };
        if data.len() as u64 != part.size {
            return Err(ObjectError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "a stored chunk does not have the recorded size",
            )));
        }
        Ok(Some(LoadedPart { start: part.start, position: (offset - part.start) as usize, data }))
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
                                map.push(chunk.size, Source::Chunk(chunk.hash));
                            }
                        },
                    }
                }
            },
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
