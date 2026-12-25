//! The single verified path from a recorded entry to its exact bytes.
//!
//! Checkout, restore, stash, archive, merge, diff, and integrity checks all
//! need "the bytes this commit recorded for this path". They used to assemble
//! those bytes separately, and each copy got a different storage case wrong
//! while reporting success. [`Repository::materialize`] is the only
//! implementation now. It returns `Ok` only after the complete output matched
//! the recorded size and BLAKE3 content hash, so a caller cannot publish wrong
//! bytes by accident.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use rayon::prelude::*;

use super::{
    atomic::temporary_path_in,
    mp4_layout::{MdatHeader, Mp4Parts, Segment},
    repository::{RepoError, Repository},
    GitTextEngine,
};
use crate::core::{FileMode, FileType, Hash, Hasher, ManifestEntry, Mp4Metadata, StorageStrategy};

/// Decoded chunk bytes held in memory at once while streaming a file.
const LOAD_AHEAD_BYTES: u64 = 16 * 1024 * 1024;

/// A destination for reconstructed bytes.
///
/// Entries written by older versions can be ambiguous about one header field.
/// The materializer resolves that by trying the possibilities against the
/// recorded hash, so a sink must be able to start over.
pub trait ContentSink {
    /// Append `data`.
    fn append(&mut self, data: &[u8]) -> io::Result<()>;
    /// Discard everything appended so far.
    fn restart(&mut self) -> io::Result<()>;
}

impl ContentSink for Vec<u8> {
    fn append(&mut self, data: &[u8]) -> io::Result<()> {
        self.extend_from_slice(data);
        Ok(())
    }

    fn restart(&mut self) -> io::Result<()> {
        self.clear();
        Ok(())
    }
}

/// Discards the bytes. Materializing into it proves that an entry can be
/// restored without writing anything.
pub struct VerifyOnly;

impl ContentSink for VerifyOnly {
    fn append(&mut self, _data: &[u8]) -> io::Result<()> {
        Ok(())
    }

    fn restart(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A file assembled beside its destination and published with one rename.
///
/// Until [`StagedFile::publish`] succeeds the destination is untouched, so a
/// missing object, a hash mismatch, or a full disk cannot leave a truncated or
/// partially replaced file in the working tree.
pub(crate) struct StagedFile {
    destination: PathBuf,
    temporary:   PathBuf,
    writer:      Option<BufWriter<File>>,
    existing:    Option<fs::Permissions>,
    published:   bool,
}

impl StagedFile {
    pub(crate) fn create(destination: &Path) -> io::Result<Self> {
        let parent = destination.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "checkout path has no parent directory")
        })?;
        let temporary = temporary_path_in(parent);
        let existing = fs::metadata(destination)
            .ok()
            .map(|metadata| metadata.permissions());

        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if existing.is_some() {
            // The replaced file may be private. Keep the staged copy private
            // too until the original permissions are applied on publication.
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&temporary)?;

        Ok(Self {
            destination: destination.to_path_buf(),
            temporary,
            writer: Some(BufWriter::new(file)),
            existing,
            published: false,
        })
    }

    fn writer(&mut self) -> &mut BufWriter<File> {
        self.writer
            .as_mut()
            .expect("the staged file stays open until it is published")
    }

    /// Move the finished file into place.
    ///
    /// Permissions of a file being replaced are kept, except for the
    /// executable bits, which are part of the recorded version.
    pub(crate) fn publish(mut self, executable: bool) -> io::Result<()> {
        self.writer().flush()?;
        let file = self
            .writer
            .take()
            .expect("the staged file stays open until it is published")
            .into_inner()
            .map_err(|error| error.into_error())?;
        // A trailing hole does not extend the file until its length is set.
        let mut file = file;
        let length = file.stream_position()?;
        file.set_len(length)?;
        file.sync_all()?;
        let permissions = match self.existing.take() {
            Some(existing) => existing,
            None => file.metadata()?.permissions(),
        };
        // Windows refuses to rename an open file.
        drop(file);
        fs::set_permissions(&self.temporary, with_executable(permissions, executable))?;
        fs::rename(&self.temporary, &self.destination)?;
        self.published = true;
        if let Some(parent) = self.destination.parent() {
            super::atomic::sync_directory(parent);
        }
        Ok(())
    }
}

impl ContentSink for StagedFile {
    fn append(&mut self, data: &[u8]) -> io::Result<()> {
        // Preserve sparse extents. Never allocate terabytes just to write
        // zeros.
        if data.len() >= 4096 && data.iter().all(|b| *b == 0) {
            self.writer().seek(SeekFrom::Current(data.len() as i64))?;
            Ok(())
        } else {
            self.writer().write_all(data)
        }
    }

    fn restart(&mut self) -> io::Result<()> {
        let writer = self.writer();
        writer.flush()?;
        let file = writer.get_mut();
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        Ok(())
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        // Close before unlinking; Windows rejects removal of an open file.
        drop(self.writer.take());
        if !self.published {
            let _ = fs::remove_file(&self.temporary);
        }
    }
}

/// Set or clear the executable bits the way a umask-respecting tool would:
/// whoever can read the file may execute it.
pub(crate) fn with_executable(permissions: fs::Permissions, executable: bool) -> fs::Permissions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = permissions.mode() & 0o7777;
        let mode = if executable {
            mode | ((mode & 0o444) >> 2)
        } else {
            mode & !0o111
        };
        fs::Permissions::from_mode(mode)
    }
    #[cfg(not(unix))]
    {
        let _ = executable;
        permissions
    }
}

/// The byte sources that make up one entry.
pub(crate) enum Body {
    /// Complete content held by the embedded Git text store.
    Text(Vec<u8>),
    /// Alternative layouts, most likely first. Exactly one matches the content
    /// hash of an intact entry.
    Layouts(Vec<Vec<Segment>>),
}

impl Repository {
    /// Write the exact bytes recorded by `entry` into `sink`.
    ///
    /// Memory use is bounded by a few chunks regardless of file size.
    /// On error the sink may hold partial output that must not be used.
    pub fn materialize(
        &self,
        entry: &ManifestEntry,
        sink: &mut dyn ContentSink,
    ) -> Result<(), RepoError> {
        if entry.storage == StorageStrategy::RecipeV1 {
            let actual = self.content_map(entry)?.replay(self.objects(), sink)?;
            if actual != entry.content_hash {
                return Err(unrestorable(
                    entry,
                    "recipe output does not match the recorded content hash",
                ));
            }
            return Ok(());
        }
        let layouts = match self.entry_body(entry)? {
            Body::Text(data) => {
                return Ok(sink.append(&data)?);
            },
            Body::Layouts(layouts) => layouts,
        };

        self.matching_layout(entry, &layouts, sink).map(|_| ())
    }

    /// Write one layout after the other into `sink` until one matches the
    /// recorded hash, and return its position.
    pub(crate) fn matching_layout(
        &self,
        entry: &ManifestEntry,
        layouts: &[Vec<Segment>],
        sink: &mut dyn ContentSink,
    ) -> Result<usize, RepoError> {
        for (attempt, segments) in layouts.iter().enumerate() {
            if attempt > 0 {
                sink.restart()?;
            }
            if self.write_segments(entry, segments, sink)? == entry.content_hash {
                return Ok(attempt);
            }
        }
        Err(unrestorable(entry, "the reconstructed bytes do not match the recorded content hash"))
    }

    /// Return the exact bytes recorded by `entry`.
    ///
    /// Use [`Repository::materialize`] with a streaming sink for media; this
    /// holds the whole file in memory.
    pub fn reconstruct_entry_bytes(&self, entry: &ManifestEntry) -> Result<Vec<u8>, RepoError> {
        // The recorded size is untrusted until the hash matches, so it only
        // informs a bounded initial allocation.
        let mut data = Vec::with_capacity(entry.size.min(LOAD_AHEAD_BYTES) as usize);
        self.materialize(entry, &mut data)?;
        Ok(data)
    }

    /// Replace `destination` with the version recorded by `entry`.
    ///
    /// The destination keeps its previous content if anything goes wrong.
    pub fn restore_entry(
        &self,
        entry: &ManifestEntry,
        destination: &Path,
    ) -> Result<(), RepoError> {
        let mut staged = StagedFile::create(destination)?;
        self.materialize(entry, &mut staged)?;
        staged.publish(entry.mode == FileMode::Executable)?;
        Ok(())
    }

    /// Check that `entry` is self-consistent and that everything it refers to
    /// is present, without reading media content.
    ///
    /// Commits run this before recording an entry and checkout runs it before
    /// touching the working tree, so a problem surfaces while nothing has
    /// changed yet. It does not detect silent corruption inside a chunk;
    /// [`Repository::materialize`] does.
    pub fn check_restorable(&self, entry: &ManifestEntry) -> Result<(), RepoError> {
        if entry.storage == StorageStrategy::RecipeV1 {
            return self.content_map(entry)?.check_available(self.objects());
        }
        self.check_structure(entry)?;
        if entry.is_git_text() {
            return Ok(());
        }
        let missing = entry
            .chunks
            .par_iter()
            .find_any(|chunk| !self.objects().has_chunk(&chunk.hash));
        match missing {
            None => Ok(()),
            Some(chunk) => Err(unrestorable(
                entry,
                format!("chunk {} is missing from the object store", chunk.hash.short()),
            )),
        }
    }

    /// Check everything about `entry` except whether its chunks are present.
    ///
    /// Resolving the body loads and size-checks every structural part, which is
    /// cheap enough to run for each unchanged file.
    pub(crate) fn check_structure(&self, entry: &ManifestEntry) -> Result<(), RepoError> {
        if entry.storage == StorageStrategy::RecipeV1 {
            return self.content_map(entry).map(|_| ());
        }
        self.entry_body(entry).map(|_| ())
    }

    pub(crate) fn entry_body(&self, entry: &ManifestEntry) -> Result<Body, RepoError> {
        if entry.file_type != FileType::Regular || entry.mode == FileMode::Symlink {
            return Err(unrestorable(entry, "only regular files can be restored"));
        }

        if entry.is_git_text() {
            let oid = entry
                .git_oid
                .as_deref()
                .filter(|oid| !oid.is_empty())
                .ok_or_else(|| {
                    unrestorable(entry, "the entry does not record where its text is stored")
                })?;
            let engine = self
                .git_engine()
                .ok_or_else(|| unrestorable(entry, "the embedded Git text store is missing"))?;
            let data = engine.read_blob(GitTextEngine::parse_oid(oid)?)?;
            if data.len() as u64 != entry.size || Hasher::hash(&data) != entry.content_hash {
                return Err(unrestorable(
                    entry,
                    "the stored text does not match the recorded content hash",
                ));
            }
            return Ok(Body::Text(data));
        }

        let chunked = chunked_length(entry)?;
        match &entry.mp4_metadata {
            // Very old entries can carry metadata without the split atoms;
            // their chunks then cover the complete file.
            Some(metadata) if metadata.ftyp_hash.is_some() && metadata.moov_hash.is_some() => self
                .mp4_layouts(entry, metadata, chunked)
                .map(Body::Layouts),
            _ if chunked == entry.size => {
                Ok(Body::Layouts(vec![vec![Segment::Media { size: chunked }]]))
            },
            _ => Err(unrestorable(
                entry,
                format!(
                    "its chunks hold {chunked} bytes, but the entry records {} bytes",
                    entry.size
                ),
            )),
        }
    }

    fn mp4_layouts(
        &self,
        entry: &ManifestEntry,
        metadata: &Mp4Metadata,
        chunked: u64,
    ) -> Result<Vec<Vec<Segment>>, RepoError> {
        if chunked != metadata.mdat_size {
            return Err(unrestorable(
                entry,
                format!(
                    "its chunks hold {chunked} media bytes, but the metadata records {}",
                    metadata.mdat_size
                ),
            ));
        }
        let load = |hash: &Option<Hash>| {
            let hash = hash
                .as_ref()
                .expect("the caller checked both structural hashes");
            self.objects().load_blob(hash)
        };
        let parts = Mp4Parts {
            ftyp:   load(&metadata.ftyp_hash)?,
            moov:   load(&metadata.moov_hash)?,
            others: Mp4Parts::resolve_others(&metadata.other_atoms, |hash| {
                self.objects()
                    .load_blob(hash)
                    .map_err(|error| error.to_string())
            })
            .map_err(|error| unrestorable(entry, error.to_string()))?,
        };

        let mut layouts: Vec<Vec<Segment>> = Vec::new();
        let mut canonical_size = 0;
        for header in MdatHeader::ALL {
            // A size-zero header is only legal on the last atom.
            if header == MdatHeader::ToEndOfFile
                && metadata
                    .atom_order
                    .last()
                    .is_some_and(|last| last != "mdat")
            {
                continue;
            }
            let segments = parts
                .segments(metadata, header)
                .map_err(|error| unrestorable(entry, error.to_string()))?;
            let size: u64 = segments.iter().map(Segment::len).sum();
            if header == MdatHeader::Canonical {
                canonical_size = size;
            }
            if size == entry.size && !layouts.contains(&segments) {
                layouts.push(segments);
            }
        }
        if layouts.is_empty() {
            return Err(unrestorable(
                entry,
                format!(
                    "the recorded structure describes {canonical_size} bytes, but the original \
                     file had {} bytes",
                    entry.size
                ),
            ));
        }
        Ok(layouts)
    }

    /// Stream one layout into `sink` and return the hash of what was written.
    fn write_segments(
        &self,
        entry: &ManifestEntry,
        segments: &[Segment],
        sink: &mut dyn ContentSink,
    ) -> Result<Hash, RepoError> {
        let mut hasher = Hasher::new();
        for segment in segments {
            match segment {
                Segment::Literal(bytes) => {
                    hasher.update(bytes);
                    sink.append(bytes)?;
                },
                Segment::Media { .. } => {
                    self.for_each_chunk(entry, |data| {
                        hasher.update(data);
                        sink.append(data)
                    })?;
                },
            }
        }
        Ok(hasher.finalize())
    }

    /// Load an entry's chunks in order, reading ahead in parallel.
    fn for_each_chunk(
        &self,
        entry: &ManifestEntry,
        mut consume: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<(), RepoError> {
        let mut remaining = entry.chunks.as_slice();
        while !remaining.is_empty() {
            let mut bytes = 0u64;
            let count = remaining
                .iter()
                .take_while(|chunk| {
                    let first = bytes == 0;
                    bytes = bytes.saturating_add(chunk.size.max(1));
                    first || bytes <= LOAD_AHEAD_BYTES
                })
                .count();
            let (batch, rest) = remaining.split_at(count);
            let loaded = batch
                .par_iter()
                .map(|reference| {
                    let chunk = self.objects().load_chunk(&reference.hash)?;
                    if chunk.data.len() as u64 != reference.size {
                        return Err(unrestorable(
                            entry,
                            format!(
                                "chunk {} holds {} bytes, but the entry records {}",
                                reference.hash.short(),
                                chunk.data.len(),
                                reference.size
                            ),
                        ));
                    }
                    Ok(chunk)
                })
                .collect::<Result<Vec<_>, RepoError>>()?;
            for chunk in &loaded {
                consume(&chunk.data)?;
            }
            remaining = rest;
        }
        Ok(())
    }
}

/// Total size of an entry's chunk list.
fn chunked_length(entry: &ManifestEntry) -> Result<u64, RepoError> {
    entry.chunks.iter().try_fold(0u64, |total, chunk| {
        if chunk.offset != total || chunk.size > super::objects::MAX_CHUNK_DATA_SIZE {
            return Err(unrestorable(entry, "invalid chunk position or size"));
        }
        total
            .checked_add(chunk.size)
            .ok_or_else(|| unrestorable(entry, "its chunk sizes overflow a 64-bit integer"))
    })
}

fn unrestorable(entry: &ManifestEntry, reason: impl Into<String>) -> RepoError {
    RepoError::Unrestorable { path: entry.path.clone(), reason: reason.into() }
}
