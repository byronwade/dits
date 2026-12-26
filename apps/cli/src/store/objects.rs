//! Content-addressable store (CAS) for chunks, manifests, commits, and blobs.
//!
//! Objects are immutable and named by a content hash. Writers stage bytes in a
//! temporary file in the destination directory and rename the completed file
//! into place, so readers never observe a partial object.
//!
//! Chunks and blobs are written in bulk and made durable together. Storing a
//! manifest or commit, and saving the index, first flushes everything written
//! before it. Nothing that survives a power loss can therefore refer to an
//! object that did not.
//!
//! Layout:
//! ```text
//! .dits/
//! ├── objects/
//! │   ├── chunks/
//! │   │   ├── a7/b9c3d4...
//! │   │   └── ...
//! │   ├── manifests/
//! │   ├── commits/
//! │   └── blobs/
//! └── refs/
//!     ├── HEAD
//!     └── branches/
//! ```

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use flate2::read::GzDecoder;
use thiserror::Error;

use super::atomic::{flush_written_files, sync_directory, temporary_path_in, write_out};
use crate::{
    core::{Chunk, Commit, Hash, Hasher, Manifest},
    security::{decrypt_chunk, encrypt_chunk, EncryptedChunk, UserSecret},
};

/// Errors from the object store.
#[derive(Debug, Error)]
pub enum ObjectError {
    #[error("Object not found: {0}")]
    NotFound(String),

    #[error("Checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },

    #[error("IO error: {0}")]
    Io(#[from] io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Serialization error: {0}")]
    SerializationError(String),

    #[error("Invalid manifest: {0}")]
    InvalidManifest(String),

    #[error("{kind} object is too large: {size} bytes (maximum {max})")]
    ObjectTooLarge { kind: &'static str, size: u64, max: u64 },
}

/// Stored chunks are normally at most 256 KiB (4 MiB for the documented video
/// profile). A 64 MiB ceiling leaves ample compatibility headroom while
/// bounding local-object reads and legacy encrypted-chunk allocations.
pub(crate) const MAX_CHUNK_DATA_SIZE: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_STORED_CHUNK_SIZE: u64 = MAX_CHUNK_DATA_SIZE + 1024;

/// Directories beside `objects/` that hold frozen chunks as they are.
const PLAIN_TIERS: [&str; 2] = ["warm", "cold"];
/// Directory beside `objects/` that holds frozen chunks compressed with gzip.
const COMPRESSED_TIER: &str = "archive";

/// Type of object in the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ObjectType {
    /// Raw binary chunk.
    Chunk,
    /// Manifest (recipe for reconstructing a file tree).
    Manifest,
    /// Commit (snapshot metadata and parent pointer).
    Commit,
    /// Generic blob (for file-type-specific metadata).
    Blob,
}

impl ObjectType {
    /// Bounds apply both on disk and to decoded network payloads.
    pub fn byte_limit(self) -> u64 {
        match self {
            Self::Chunk => MAX_CHUNK_DATA_SIZE,
            Self::Blob => super::mp4_layout::MAX_STRUCTURE_BYTES,
            Self::Commit => 16 << 20,
            Self::Manifest => 256 << 20,
        }
    }

    pub(crate) fn check_size(self, len: usize) -> Result<(), ObjectError> {
        let size = len as u64;
        let max = self.byte_limit();
        if size > max {
            return Err(ObjectError::ObjectTooLarge { kind: self.dir_name(), size, max });
        }
        Ok(())
    }

    /// Get the directory name for this object type.
    pub fn dir_name(&self) -> &'static str {
        match self {
            ObjectType::Chunk => "chunks",
            ObjectType::Manifest => "manifests",
            ObjectType::Commit => "commits",
            ObjectType::Blob => "blobs",
        }
    }
}

/// How soon an object has to survive a power loss.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Durability {
    /// Before anything can refer to it, at the next [`ObjectStore::flush`].
    Deferred,
    /// When the call returns, because a ref may name it next.
    Immediate,
}

/// Never follow a substituted fan-out directory or a non-regular object.
/// These components are relative to the repository's validated metadata dir.
fn check_object_path(path: &Path) -> io::Result<()> {
    for dir in path.ancestors().skip(1).take(3) {
        match fs::symlink_metadata(dir) {
            Ok(info) if !info.is_dir() => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid object directory"))
            },
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {},
        }
    }
    match fs::symlink_metadata(path) {
        Ok(info) if !info.is_file() => {
            Err(io::Error::new(io::ErrorKind::InvalidData, "invalid object file"))
        },
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// A length check alone misses equal-length corruption. Compare in bounded
/// windows so a known-good write can also repair a damaged object.
fn matches_bytes(path: &Path, data: &[u8]) -> io::Result<bool> {
    check_object_path(path)?;
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if file.metadata()?.len() != data.len() as u64 {
        return Ok(false);
    }
    let mut buf = [0u8; 16384];
    for part in data.chunks(buf.len()) {
        file.read_exact(&mut buf[..part.len()])?;
        if part != &buf[..part.len()] {
            return Ok(false);
        }
    }
    Ok(file.read(&mut buf[..1])? == 0)
}

/// Write an immutable object without exposing a partial destination file.
fn write_object(path: &Path, data: &[u8], durability: Durability) -> io::Result<bool> {
    if matches_bytes(path, data)? {
        return Ok(false);
    }

    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "object path has no parent directory")
    })?;
    fs::create_dir_all(parent)?;

    let temporary = temporary_path_in(parent);
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(data)?;
        match durability {
            Durability::Deferred => write_out(&file)?,
            Durability::Immediate => file.sync_all()?,
        }
        drop(file);
        // Objects are named by their content, so replacing one that a competing
        // writer published in the meantime changes nothing. Unlike a hard link,
        // a rename also works on exFAT and on network drives.
        fs::rename(&temporary, path)
    })();

    match result {
        Ok(()) => {
            if durability == Durability::Immediate {
                sync_directory(parent);
            }
            Ok(true)
        },
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            // Windows refuses to replace a file that another process is
            // reading.
            if matches_bytes(path, data)? {
                Ok(false)
            } else {
                Err(error)
            }
        },
    }
}

/// Read a stored chunk, or `None` if there is no such file.
fn read_bounded(path: &Path) -> Result<Option<Vec<u8>>, ObjectError> {
    read_object(path, "stored chunk", MAX_STORED_CHUNK_SIZE)
}

fn read_object(path: &Path, kind: &'static str, max: u64) -> Result<Option<Vec<u8>>, ObjectError> {
    check_object_path(path)?;
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let size = file.metadata()?.len();
    let too_large = |size| ObjectError::ObjectTooLarge { kind, size, max };
    if size > max {
        return Err(too_large(size));
    }
    let mut data = Vec::with_capacity(size as usize);
    file.take(max + 1).read_to_end(&mut data)?;
    if data.len() as u64 > max {
        return Err(too_large(data.len() as u64));
    }
    Ok(Some(data))
}

fn validate_manifest_paths(manifest: &Manifest) -> Result<(), ObjectError> {
    for (path, entry) in manifest.iter() {
        crate::util::validate_repo_relative_path(path).map_err(|reason| {
            ObjectError::InvalidManifest(format!("invalid path '{path}': {reason}"))
        })?;
        if path != &entry.path {
            return Err(ObjectError::InvalidManifest(format!(
                "entry key '{path}' does not match embedded path '{}'",
                entry.path
            )));
        }
    }
    Ok(())
}

/// Object store for the local `.dits` directory.
pub struct ObjectStore {
    /// Root path of the objects directory.
    root:       PathBuf,
    /// Encryption configuration (if enabled).
    encryption: Option<EncryptionConfig>,
    /// Whether objects were written that might not survive a power loss yet.
    unflushed:  AtomicBool,
}

/// Encryption configuration for the object store.
#[derive(Clone)]
pub struct EncryptionConfig {
    /// User secret for convergent encryption.
    pub user_secret: UserSecret,
}

impl ObjectStore {
    /// Create a new object store.
    pub fn new(dits_dir: &Path) -> Self {
        Self {
            root:       dits_dir.join("objects"),
            encryption: None,
            unflushed:  AtomicBool::new(false),
        }
    }

    /// Create a new object store with encryption enabled.
    pub fn new_with_encryption(dits_dir: &Path, user_secret: UserSecret) -> Self {
        Self {
            root:       dits_dir.join("objects"),
            encryption: Some(EncryptionConfig { user_secret }),
            unflushed:  AtomicBool::new(false),
        }
    }

    /// Enable encryption for this object store.
    pub fn enable_encryption(&mut self, user_secret: UserSecret) {
        self.encryption = Some(EncryptionConfig { user_secret });
    }

    /// Check if encryption is enabled.
    pub fn encryption_enabled(&self) -> bool {
        self.encryption.is_some()
    }

    /// Initialize the object store directories.
    pub fn init(&self) -> io::Result<()> {
        fs::create_dir_all(self.root.join(ObjectType::Chunk.dir_name()))?;
        fs::create_dir_all(self.root.join(ObjectType::Manifest.dir_name()))?;
        fs::create_dir_all(self.root.join(ObjectType::Commit.dir_name()))?;
        fs::create_dir_all(self.root.join(ObjectType::Blob.dir_name()))?;
        Ok(())
    }

    /// Whether an object is stored, without checking its content.
    pub fn has(&self, obj_type: ObjectType, hash: &Hash) -> bool {
        self.object_path(obj_type, hash).is_file()
    }

    /// Get the path for an object.
    fn object_path(&self, obj_type: ObjectType, hash: &Hash) -> PathBuf {
        let hex = hash.to_hex();
        self.root
            .join(obj_type.dir_name())
            .join(&hex[..2])
            .join(&hex[2..])
    }

    fn data(&self, kind: ObjectType, hash: &Hash) -> Result<Vec<u8>, ObjectError> {
        let path = self.object_path(kind, hash);
        read_object(&path, kind.dir_name(), kind.byte_limit())?
            .ok_or_else(|| ObjectError::NotFound(hash.to_hex()))
    }

    fn write_deferred(&self, path: &Path, data: &[u8]) -> io::Result<bool> {
        let written = write_object(path, data, Durability::Deferred)?;
        if written {
            self.unflushed.store(true, Ordering::Release);
        }
        Ok(written)
    }

    fn write_immediate(&self, path: &Path, data: &[u8]) -> io::Result<bool> {
        self.flush()?;
        write_object(path, data, Durability::Immediate)
    }

    /// Make every object written so far survive a power loss.
    pub fn flush(&self) -> io::Result<()> {
        if self.unflushed.swap(false, Ordering::AcqRel) {
            if let Err(error) = flush_written_files(&self.root) {
                self.unflushed.store(true, Ordering::Release);
                return Err(error);
            }
        }
        Ok(())
    }

    /// Hashes and stored sizes of all objects of one type, in no particular
    /// order. Files that are not objects, such as leftovers of an interrupted
    /// write, are skipped.
    pub fn list(&self, obj_type: ObjectType) -> io::Result<Vec<(Hash, u64)>> {
        let mut objects = Vec::new();
        let fanouts = match fs::read_dir(self.root.join(obj_type.dir_name())) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(objects),
            Err(error) => return Err(error),
        };
        for fanout in fanouts {
            let fanout = fanout?;
            if !fanout.file_type()?.is_dir() {
                continue;
            }
            let prefix = fanout.file_name();
            for object in fs::read_dir(fanout.path())? {
                let object = object?;
                if !object.file_type()?.is_file() {
                    continue;
                }
                let name = object.file_name();
                let hash = match (prefix.to_str(), name.to_str()) {
                    (Some(prefix), Some(name)) if prefix.len() == 2 => {
                        Hash::from_hex(&format!("{prefix}{name}")).ok()
                    },
                    _ => None,
                };
                if let Some(hash) = hash {
                    objects.push((hash, object.metadata()?.len()));
                }
            }
        }
        Ok(objects)
    }

    // ========== Chunk Operations ==========

    /// Store a chunk. Returns true if it was newly stored, false if it already
    /// existed. If encryption is enabled, the chunk data is encrypted before
    /// storage.
    pub fn store_chunk(&self, chunk: &Chunk) -> Result<bool, ObjectError> {
        if chunk.data.len() as u64 > MAX_CHUNK_DATA_SIZE {
            return Err(ObjectError::ObjectTooLarge {
                kind: "chunk",
                size: chunk.data.len() as u64,
                max:  MAX_CHUNK_DATA_SIZE,
            });
        }
        let actual = Hasher::hash(&chunk.data);
        if actual != chunk.hash {
            return Err(ObjectError::ChecksumMismatch {
                expected: chunk.hash.to_hex(),
                actual:   actual.to_hex(),
            });
        }
        let path = self.object_path(ObjectType::Chunk, &chunk.hash);

        if let Some(config) = &self.encryption {
            if path.try_exists()? {
                self.load_chunk(&chunk.hash)?;
                return Ok(false);
            }
            let encrypted = encrypt_chunk(&chunk.data, &config.user_secret).map_err(|error| {
                ObjectError::SerializationError(format!("Encryption failed: {error}"))
            })?;
            let serialized = bincode::serialize(&encrypted).map_err(|error| {
                ObjectError::SerializationError(format!("Serialization failed: {error}"))
            })?;
            self.write_deferred(&path, &serialized)
                .map_err(ObjectError::Io)
        } else {
            // Borrow plaintext directly instead of cloning every chunk before
            // writing it.
            self.write_deferred(&path, &chunk.data)
                .map_err(ObjectError::Io)
        }
    }

    /// Load a chunk by hash.
    ///
    /// Chunks that `dits freeze` moved to another tier are found there, so
    /// freezing never makes a version unreadable. If encryption is enabled, the
    /// stored payload is decrypted before its plaintext checksum is verified.
    pub fn load_chunk(&self, hash: &Hash) -> Result<Chunk, ObjectError> {
        let path = self.object_path(ObjectType::Chunk, hash);
        let stored_data = match read_bounded(&path)? {
            Some(data) => data,
            None => self
                .read_frozen_chunk(hash)?
                .ok_or_else(|| ObjectError::NotFound(hash.to_hex()))?,
        };

        let plaintext_data = if let Some(config) = &self.encryption {
            // Fail closed: when encryption is enabled, refuse opaque plaintext
            // fallback so a corrupt or swapped object cannot be treated as
            // data.
            let encrypted_chunk = crate::util::deserialize_bincode_with_limit::<EncryptedChunk>(
                &stored_data,
                MAX_STORED_CHUNK_SIZE,
            )
            .map_err(|error| {
                ObjectError::SerializationError(format!(
                    "Encrypted chunk decode failed (plaintext fallback disabled): {error}"
                ))
            })?;
            decrypt_chunk(&encrypted_chunk, &config.user_secret).map_err(|error| {
                ObjectError::SerializationError(format!("Decryption failed: {error}"))
            })?
        } else {
            stored_data
        };

        if plaintext_data.len() as u64 > MAX_CHUNK_DATA_SIZE {
            return Err(ObjectError::ObjectTooLarge {
                kind: "chunk",
                size: plaintext_data.len() as u64,
                max:  MAX_CHUNK_DATA_SIZE,
            });
        }

        let computed = Hasher::hash(&plaintext_data);
        if computed != *hash {
            return Err(ObjectError::ChecksumMismatch {
                expected: hash.to_hex(),
                actual:   computed.to_hex(),
            });
        }

        Ok(Chunk::with_hash(*hash, plaintext_data))
    }

    /// Where `dits freeze` puts a chunk of the given tier.
    fn frozen_path(&self, tier: &str, hash: &Hash) -> PathBuf {
        let hex = hash.to_hex();
        self.root
            .with_file_name(tier)
            .join(&hex[..2])
            .join(&hex[2..])
    }

    fn read_frozen_chunk(&self, hash: &Hash) -> Result<Option<Vec<u8>>, ObjectError> {
        for tier in PLAIN_TIERS {
            if let Some(data) = read_bounded(&self.frozen_path(tier, hash))? {
                return Ok(Some(data));
            }
        }
        let Some(compressed) = read_bounded(&self.frozen_path(COMPRESSED_TIER, hash))? else {
            return Ok(None);
        };
        let mut data = Vec::new();
        GzDecoder::new(compressed.as_slice())
            .take(MAX_STORED_CHUNK_SIZE)
            .read_to_end(&mut data)?;
        Ok(Some(data))
    }

    /// Check if a chunk exists.
    pub fn has_chunk(&self, hash: &Hash) -> bool {
        self.object_path(ObjectType::Chunk, hash).exists()
            || PLAIN_TIERS
                .iter()
                .chain([&COMPRESSED_TIER])
                .any(|tier| self.frozen_path(tier, hash).exists())
    }

    /// Get the size of a stored chunk.
    pub fn chunk_size(&self, hash: &Hash) -> Result<u64, ObjectError> {
        let path = self.object_path(ObjectType::Chunk, hash);
        let metadata = fs::metadata(&path)?;
        Ok(metadata.len())
    }

    // ========== Blob Operations ==========

    /// Store a generic blob. Returns the hash and whether it was newly stored.
    pub fn store_blob(&self, data: &[u8]) -> Result<(Hash, bool), ObjectError> {
        ObjectType::Blob.check_size(data.len())?;
        let hash = Hasher::hash(data);
        let path = self.object_path(ObjectType::Blob, &hash);
        let was_new = self.write_deferred(&path, data)?;
        Ok((hash, was_new))
    }

    /// Load a blob by hash.
    pub fn load_blob(&self, hash: &Hash) -> Result<Vec<u8>, ObjectError> {
        let data = self.data(ObjectType::Blob, hash)?;
        let computed = Hasher::hash(&data);
        if computed != *hash {
            return Err(ObjectError::ChecksumMismatch {
                expected: hash.to_hex(),
                actual:   computed.to_hex(),
            });
        }

        Ok(data)
    }

    /// Check if a blob exists.
    pub fn has_blob(&self, hash: &Hash) -> bool {
        self.object_path(ObjectType::Blob, hash).exists()
    }

    // Legacy MP4 methods - now aliases to blob storage.
    #[deprecated(note = "Use store_blob instead")]
    pub fn store_mp4_ftyp(&self, data: &[u8]) -> Result<(Hash, bool), ObjectError> {
        self.store_blob(data)
    }

    #[deprecated(note = "Use load_blob instead")]
    pub fn load_mp4_ftyp(&self, hash: &Hash) -> Result<Vec<u8>, ObjectError> {
        self.load_blob(hash)
    }

    #[deprecated(note = "Use store_blob instead")]
    pub fn store_mp4_moov(&self, data: &[u8]) -> Result<(Hash, bool), ObjectError> {
        self.store_blob(data)
    }

    #[deprecated(note = "Use load_blob instead")]
    pub fn load_mp4_moov(&self, hash: &Hash) -> Result<Vec<u8>, ObjectError> {
        self.load_blob(hash)
    }

    // ========== Manifest Operations ==========

    /// Store a manifest as JSON and return its content hash.
    pub fn store_manifest(&self, manifest: &Manifest) -> Result<Hash, ObjectError> {
        validate_manifest_paths(manifest)?;
        if let Some(path) = manifest.file_used_as_directory() {
            return Err(ObjectError::InvalidManifest(format!(
                "'{path}' is recorded both as a file and as a folder"
            )));
        }
        let data = manifest.to_json();
        ObjectType::Manifest.check_size(data.len())?;
        let hash = Hasher::hash(data.as_bytes());
        let path = self.object_path(ObjectType::Manifest, &hash);
        self.write_immediate(&path, data.as_bytes())?;
        Ok(hash)
    }

    /// Load a manifest by hash.
    ///
    /// Manifests use one deterministic, human-inspectable JSON representation.
    /// The on-disk bytes are hashed and verified before parsing.
    pub fn load_manifest(&self, hash: &Hash) -> Result<Manifest, ObjectError> {
        let data = self.data(ObjectType::Manifest, hash)?;
        Self::decode_manifest(hash, &data)
    }

    pub(super) fn decode_manifest(hash: &Hash, data: &[u8]) -> Result<Manifest, ObjectError> {
        ObjectType::Manifest.check_size(data.len())?;
        let computed = Hasher::hash(data);
        if computed != *hash {
            return Err(ObjectError::ChecksumMismatch {
                expected: hash.to_hex(),
                actual:   computed.to_hex(),
            });
        }

        let json = std::str::from_utf8(data).map_err(|error| {
            ObjectError::SerializationError(format!("Manifest is not valid UTF-8 JSON: {error}"))
        })?;
        let manifest = Manifest::from_json(json).map_err(ObjectError::Json)?;
        validate_manifest_paths(&manifest)?;
        Ok(manifest)
    }

    // ========== Commit Operations ==========

    /// Store a commit.
    pub fn store_commit(&self, commit: &Commit) -> Result<(), ObjectError> {
        if !commit.verify_hash() {
            return Err(ObjectError::ChecksumMismatch {
                expected: commit.hash.to_hex(),
                actual:   commit.computed_hash().to_hex(),
            });
        }
        let path = self.object_path(ObjectType::Commit, &commit.hash);
        let json = commit.to_json();
        ObjectType::Commit.check_size(json.len())?;
        self.write_immediate(&path, json.as_bytes())?;
        Ok(())
    }

    /// Load a commit by hash.
    pub fn load_commit(&self, hash: &Hash) -> Result<Commit, ObjectError> {
        let data = self.data(ObjectType::Commit, hash)?;
        Self::decode_commit(hash, &data)
    }

    pub(super) fn decode_commit(hash: &Hash, data: &[u8]) -> Result<Commit, ObjectError> {
        ObjectType::Commit.check_size(data.len())?;
        let commit: Commit = serde_json::from_slice(data)?;
        if commit.hash != *hash {
            return Err(ObjectError::ChecksumMismatch {
                expected: hash.to_hex(),
                actual:   commit.hash.to_hex(),
            });
        }
        if !commit.verify_hash() {
            return Err(ObjectError::ChecksumMismatch {
                expected: commit.hash.to_hex(),
                actual:   commit.computed_hash().to_hex(),
            });
        }

        Ok(commit)
    }

    /// Transport uses plaintext chunks and the original JSON bytes. Never
    /// expose arbitrary filesystem paths or copy an embedded Git database.
    pub(super) fn export(&self, kind: ObjectType, id: &Hash) -> Result<Vec<u8>, ObjectError> {
        match kind {
            ObjectType::Chunk => Ok(self.load_chunk(id)?.data),
            ObjectType::Blob => self.load_blob(id),
            _ => {
                let data = self.data(kind, id)?;
                Self::validate_payload(kind, id, &data)?;
                Ok(data)
            },
        }
    }

    pub(super) fn validate_payload(
        kind: ObjectType,
        id: &Hash,
        data: &[u8],
    ) -> Result<(), ObjectError> {
        kind.check_size(data.len())?;
        match kind {
            ObjectType::Commit => {
                Self::decode_commit(id, data)?;
            },
            ObjectType::Manifest => {
                let tree = Self::decode_manifest(id, data)?;
                if let Some(path) = tree.file_used_as_directory() {
                    return Err(ObjectError::InvalidManifest(format!(
                        "file used as a directory: {path}"
                    )));
                }
                if let Some((path, _)) = tree
                    .iter()
                    .find(|(p, _)| crate::util::metadata_component(p).is_some())
                {
                    return Err(ObjectError::InvalidManifest(format!("metadata path: {path}")));
                };
            },
            _ => {
                let actual = Hasher::hash(data);
                if *id != actual {
                    return Err(ObjectError::ChecksumMismatch {
                        expected: id.to_hex(),
                        actual:   actual.to_hex(),
                    });
                }
            },
        }
        Ok(())
    }

    /// A received object becomes visible only after its complete identity is
    /// proven. Preserve manifest bytes so legacy identities survive a transfer.
    pub(super) fn import(
        &self,
        kind: ObjectType,
        id: &Hash,
        data: &[u8],
    ) -> Result<bool, ObjectError> {
        Self::validate_payload(kind, id, data)?;
        let path = self.object_path(kind, id);
        if kind == ObjectType::Chunk && self.encryption_enabled() {
            return self.store_chunk(&Chunk::with_hash(*id, data.to_vec()));
        }
        Ok(self.write_deferred(&path, data)?)
    }

    // ========== Stats ==========

    /// Count chunks, manifests, and commits.
    pub fn count_objects(&self) -> io::Result<(usize, usize, usize)> {
        Ok((
            self.list(ObjectType::Chunk)?.len(),
            self.list(ObjectType::Manifest)?.len(),
            self.list(ObjectType::Commit)?.len(),
        ))
    }

    /// Calculate total storage size.
    pub fn total_size(&self) -> io::Result<u64> {
        let mut total = 0;
        for entry in walkdir::WalkDir::new(&self.root) {
            let entry = entry?;
            if entry.file_type().is_file() {
                total += entry.metadata()?.len();
            }
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn an_intact_object_is_not_written_again() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("aa").join("object");

        for durability in [Durability::Deferred, Durability::Immediate] {
            let _ = fs::remove_file(&path);
            assert!(write_object(&path, b"first", durability).unwrap());
            assert!(!write_object(&path, b"first", durability).unwrap());
            assert_eq!(fs::read(&path).unwrap(), b"first");
        }
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn an_object_cut_short_by_a_crash_is_written_again() {
        let temp = tempdir().unwrap();
        let store = ObjectStore::new(temp.path());
        store.init().unwrap();
        let chunk = Chunk::new(b"complete content".to_vec());
        store.store_chunk(&chunk).unwrap();

        let path = store.object_path(ObjectType::Chunk, &chunk.hash);
        for remaining in [b"".as_slice(), b"complete", b"damaged! content"] {
            fs::write(&path, remaining).unwrap();
            assert!(store.store_chunk(&chunk).unwrap());
            assert_eq!(store.load_chunk(&chunk.hash).unwrap().data, chunk.data);
        }
    }

    #[test]
    fn frozen_chunks_stay_readable() {
        use flate2::{write::GzEncoder, Compression};

        let temp = tempdir().unwrap();
        let store = ObjectStore::new(temp.path());
        store.init().unwrap();
        let chunk = Chunk::new(b"rarely needed footage".to_vec());
        store.store_chunk(&chunk).unwrap();
        fs::remove_file(store.object_path(ObjectType::Chunk, &chunk.hash)).unwrap();
        assert!(!store.has_chunk(&chunk.hash));
        assert!(matches!(store.load_chunk(&chunk.hash), Err(ObjectError::NotFound(_))));

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&chunk.data).unwrap();
        let compressed = encoder.finish().unwrap();
        for (tier, bytes) in
            [("warm", &chunk.data), ("cold", &chunk.data), ("archive", &compressed)]
        {
            let path = store.frozen_path(tier, &chunk.hash);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
            assert!(store.has_chunk(&chunk.hash), "{tier}");
            assert_eq!(store.load_chunk(&chunk.hash).unwrap().data, chunk.data, "{tier}");
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn listing_skips_files_that_are_not_objects() {
        let temp = tempdir().unwrap();
        let store = ObjectStore::new(temp.path());
        assert!(store.list(ObjectType::Chunk).unwrap().is_empty());
        store.init().unwrap();
        let chunk = Chunk::new(b"object".to_vec());
        store.store_chunk(&chunk).unwrap();

        let path = store.object_path(ObjectType::Chunk, &chunk.hash);
        fs::write(temporary_path_in(path.parent().unwrap()), "interrupted").unwrap();
        fs::write(temp.path().join("objects/chunks/README"), "note").unwrap();

        assert_eq!(store.list(ObjectType::Chunk).unwrap(), [(chunk.hash, 6)]);
        assert_eq!(store.count_objects().unwrap(), (1, 0, 0));
    }

    #[test]
    fn a_manifest_cannot_use_one_path_as_file_and_folder() {
        let temp = tempdir().unwrap();
        let store = ObjectStore::new(temp.path());
        store.init().unwrap();
        let entry =
            |path: &str| crate::core::ManifestEntry::new(path.to_string(), 0, Hash::ZERO, vec![]);

        let mut manifest = Manifest::new();
        for path in ["scene", "scene-2/take", "scene.txt"] {
            manifest.add(entry(path));
        }
        store.store_manifest(&manifest).unwrap();

        manifest.add(entry("scene/take"));
        assert!(matches!(
            store.store_manifest(&manifest),
            Err(ObjectError::InvalidManifest(reason)) if reason.contains("'scene'")
        ));
    }

    #[test]
    fn test_store_and_load_chunk() {
        let temp = tempdir().unwrap();
        let store = ObjectStore::new(temp.path());
        store.init().unwrap();

        let data = b"hello world".to_vec();
        let chunk = Chunk::new(data.clone());

        let was_new = store.store_chunk(&chunk).unwrap();
        assert!(was_new);

        let was_new = store.store_chunk(&chunk).unwrap();
        assert!(!was_new);

        let loaded = store.load_chunk(&chunk.hash).unwrap();
        assert_eq!(loaded.data, data);
        assert!(loaded.verify());
    }

    #[test]
    fn test_store_and_load_manifest() {
        let temp = tempdir().unwrap();
        let store = ObjectStore::new(temp.path());
        store.init().unwrap();

        let mut manifest = Manifest::new();
        manifest.add(crate::core::ManifestEntry::new(
            "test.txt".to_string(),
            100,
            Hash::ZERO,
            vec![],
        ));

        let hash = store.store_manifest(&manifest).unwrap();
        let loaded = store.load_manifest(&hash).unwrap();

        assert_eq!(manifest.len(), loaded.len());
    }

    #[test]
    fn test_rejects_non_json_manifest() {
        let temp = tempdir().unwrap();
        let store = ObjectStore::new(temp.path());
        store.init().unwrap();

        let data = b"\x80\x81\x82not-json";
        let hash = Hasher::hash(data);
        let path = store.object_path(ObjectType::Manifest, &hash);
        assert!(write_object(&path, data, Durability::Immediate).unwrap());

        assert!(matches!(store.load_manifest(&hash), Err(ObjectError::SerializationError(_))));
    }

    #[test]
    fn test_rejects_noncanonical_manifest_paths() {
        let temp = tempdir().unwrap();
        let store = ObjectStore::new(temp.path());
        store.init().unwrap();

        let mut traversal = Manifest::new();
        traversal.add(crate::core::ManifestEntry::new(
            "../outside.bin".to_string(),
            0,
            Hash::ZERO,
            vec![],
        ));
        assert!(matches!(store.store_manifest(&traversal), Err(ObjectError::InvalidManifest(_))));

        // Loading an externally supplied object applies the same validation.
        let data = traversal.to_json();
        let hash = Hasher::hash(data.as_bytes());
        let path = store.object_path(ObjectType::Manifest, &hash);
        assert!(write_object(&path, data.as_bytes(), Durability::Immediate).unwrap());
        assert!(matches!(store.load_manifest(&hash), Err(ObjectError::InvalidManifest(_))));

        let mut mismatch = Manifest::new();
        let entry =
            crate::core::ManifestEntry::new("actual.bin".to_string(), 0, Hash::ZERO, vec![]);
        mismatch.entries.insert("different.bin".to_string(), entry);
        assert!(matches!(store.store_manifest(&mismatch), Err(ObjectError::InvalidManifest(_))));
    }

    #[test]
    fn test_store_and_load_commit() {
        let temp = tempdir().unwrap();
        let store = ObjectStore::new(temp.path());
        store.init().unwrap();

        use crate::core::Author;
        let commit =
            Commit::new(None, Hash::ZERO, "Test commit", Author::new("Test", "test@test.com"));

        store.store_commit(&commit).unwrap();
        let loaded = store.load_commit(&commit.hash).unwrap();

        assert_eq!(commit.hash, loaded.hash);
        assert_eq!(commit.message, loaded.message);
    }

    #[test]
    fn test_load_commit_recomputes_content_hash() {
        let temp = tempdir().unwrap();
        let store = ObjectStore::new(temp.path());
        store.init().unwrap();

        let commit = Commit::new(
            None,
            Hash::ZERO,
            "original",
            crate::core::Author::new("Test", "test@example.com"),
        );
        store.store_commit(&commit).unwrap();

        let path = store.object_path(ObjectType::Commit, &commit.hash);
        let mut tampered: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        tampered["message"] = serde_json::Value::String("tampered".to_string());
        fs::write(&path, serde_json::to_string_pretty(&tampered).unwrap()).unwrap();

        assert!(matches!(
            store.load_commit(&commit.hash),
            Err(ObjectError::ChecksumMismatch { .. })
        ));
    }

    #[test]
    fn test_checksum_verification() {
        let temp = tempdir().unwrap();
        let store = ObjectStore::new(temp.path());
        store.init().unwrap();

        let chunk = Chunk::new(b"test data".to_vec());
        store.store_chunk(&chunk).unwrap();

        let path = store.object_path(ObjectType::Chunk, &chunk.hash);
        fs::write(&path, b"corrupted data").unwrap();

        let result = store.load_chunk(&chunk.hash);
        assert!(matches!(result, Err(ObjectError::ChecksumMismatch { .. })));
    }
}
