//! Remembers the content hash of working-tree files that have not changed.
//!
//! Comparing a file with a commit needs its BLAKE3 hash. Without a cache every
//! `dits status` re-reads the whole working tree, which for media means reading
//! terabytes to learn that nothing happened. This cache maps a path to the hash
//! last computed for it, together with the filesystem metadata observed at that
//! time. If the metadata is identical, the hash still applies.
//!
//! The cache is derived state. It is never consulted for repository objects, it
//! is not part of any commit, and deleting it only costs one re-read. A
//! missing, unreadable, or malformed cache is treated as empty.
//!
//! # When a match is trusted
//!
//! A file can be written twice within one tick of the filesystem clock, leaving
//! identical timestamps for different bytes. A record is therefore only trusted
//! if it was taken some time *after* the file's newest timestamp: any later
//! write must then have produced a visibly different timestamp. On Unix the
//! inode change time takes part in the comparison, so tools that restore the
//! modification time after editing are still noticed.

use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata},
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use super::atomic::replace_file;
use crate::core::{Hash, Hasher};

const CACHE_FILE: &str = "stat-cache";
const CACHE_VERSION: u32 = 1;
const MAX_CACHE_BYTES: u64 = 256 * 1024 * 1024;

/// Safety margin for filesystems with sub-second timestamps. Linux updates them
/// from a clock that ticks every 1-10 ms.
const FINE_CLOCK_MARGIN: Duration = Duration::from_millis(20);
/// Margin when a timestamp has no sub-second part, which is how FAT (2 s) and
/// several network filesystems (1 s) look.
const COARSE_CLOCK_MARGIN: Duration = Duration::from_secs(3);

/// Read size for streaming hashes.
const HASH_BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// Filesystem metadata that changes whenever a file's content does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Fingerprint {
    size:        u64,
    modified_ns: i128,
    /// Inode change time on Unix; equal to `modified_ns` elsewhere.
    changed_ns:  i128,
    inode:       u64,
    device:      u64,
}

impl Fingerprint {
    pub(crate) fn of(metadata: &Metadata) -> Self {
        let modified_ns = metadata.modified().map(nanoseconds).unwrap_or(0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                size: metadata.len(),
                modified_ns,
                changed_ns: i128::from(metadata.ctime()) * 1_000_000_000
                    + i128::from(metadata.ctime_nsec()),
                inode: metadata.ino(),
                device: metadata.dev(),
            }
        }
        #[cfg(not(unix))]
        Self { size: metadata.len(), modified_ns, changed_ns: modified_ns, inode: 0, device: 0 }
    }

    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    /// Modification time in whole seconds since the Unix epoch.
    pub(crate) fn modified_seconds(&self) -> i64 {
        self.modified_ns.div_euclid(1_000_000_000) as i64
    }

    fn newest_ns(&self) -> i128 {
        self.modified_ns.max(self.changed_ns)
    }

    /// How long after the newest timestamp an observation must be made before a
    /// later write is guaranteed to look different.
    fn margin(&self) -> Duration {
        if self.modified_ns % 1_000_000_000 == 0 {
            COARSE_CLOCK_MARGIN
        } else {
            FINE_CLOCK_MARGIN
        }
    }

    fn settled_at(&self, observed_ns: i128) -> bool {
        observed_ns - self.newest_ns() >= self.margin().as_nanos() as i128
    }
}

fn nanoseconds(time: SystemTime) -> i128 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Record {
    fingerprint:  Fingerprint,
    /// When the metadata was read, before hashing began.
    observed_ns:  i128,
    content_hash: Hash,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Records {
    version: u32,
    files:   BTreeMap<String, Record>,
}

/// Cached hashes for one working tree.
#[derive(Debug)]
pub(crate) struct StatCache {
    dits_dir: PathBuf,
    files:    BTreeMap<String, Record>,
    dirty:    bool,
}

impl StatCache {
    pub(crate) fn load(dits_dir: &Path) -> Self {
        let files = Self::read(&dits_dir.join(CACHE_FILE)).unwrap_or_default();
        Self { dits_dir: dits_dir.to_path_buf(), files, dirty: false }
    }

    fn read(path: &Path) -> Option<BTreeMap<String, Record>> {
        if fs::metadata(path).ok()?.len() > MAX_CACHE_BYTES {
            return None;
        }
        let data = fs::read(path).ok()?;
        let records: Records =
            crate::util::deserialize_bincode_with_limit(&data, MAX_CACHE_BYTES).ok()?;
        (records.version == CACHE_VERSION).then_some(records.files)
    }

    /// Persist new records. Failure is ignored: the cache is an optimization,
    /// and read-only repositories are supported.
    pub(crate) fn save(&mut self) {
        if !self.dirty {
            return;
        }
        let records = Records { version: CACHE_VERSION, files: std::mem::take(&mut self.files) };
        if let Ok(data) = bincode::serialize(&records) {
            if data.len() as u64 <= MAX_CACHE_BYTES {
                let _ = replace_file(&self.dits_dir, &self.dits_dir.join(CACHE_FILE), &data);
            }
        }
        self.files = records.files;
        self.dirty = false;
    }

    /// Drop records for paths that `keep` rejects.
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        let before = self.files.len();
        self.files.retain(|path, _| keep(path));
        self.dirty |= self.files.len() != before;
    }

    /// The hash recorded for `path`, if the file provably has not changed.
    pub(crate) fn lookup(&self, path: &str, metadata: &Metadata) -> Option<Hash> {
        let record = self.files.get(path)?;
        (record.fingerprint == Fingerprint::of(metadata)
            && record.fingerprint.settled_at(record.observed_ns))
        .then_some(record.content_hash)
    }

    /// Hash of the file at `full_path`, read only if the cache cannot answer.
    pub(crate) fn content_hash(&mut self, path: &str, full_path: &Path) -> io::Result<Hash> {
        let before = fs::metadata(full_path)?;
        if let Some(hash) = self.lookup(path, &before) {
            return Ok(hash);
        }
        let observed_ns = nanoseconds(SystemTime::now());
        let (hash, _) = hash_file(full_path)?;
        // Only remember the hash if the file held still while it was read.
        let fingerprint = Fingerprint::of(&before);
        if Fingerprint::of(&fs::metadata(full_path)?) == fingerprint {
            self.insert(path, Record { fingerprint, observed_ns, content_hash: hash });
        }
        Ok(hash)
    }

    /// Remember a hash that is already known, for example because Dits has just
    /// written or ingested the file.
    ///
    /// The record only becomes useful once the file has settled; see
    /// [`StatCache::wait_until_settled`].
    pub(crate) fn remember(&mut self, path: &str, metadata: &Metadata, content_hash: Hash) {
        self.insert(
            path,
            Record {
                fingerprint: Fingerprint::of(metadata),
                observed_ns: nanoseconds(SystemTime::now()),
                content_hash,
            },
        );
    }

    fn insert(&mut self, path: &str, record: Record) {
        self.files.insert(path.to_string(), record);
        self.dirty = true;
    }

    pub(crate) fn forget(&mut self, path: &str) {
        self.dirty |= self.files.remove(path).is_some();
    }

    /// Pause briefly so that hashes recorded right after writing files are
    /// already trusted by the next command.
    ///
    /// Only sub-second clocks are waited for. On coarse filesystems the next
    /// command re-reads the files once instead.
    pub(crate) fn wait_until_settled(newest: &Metadata) {
        let fingerprint = Fingerprint::of(newest);
        if fingerprint.margin() != FINE_CLOCK_MARGIN {
            return;
        }
        let age = nanoseconds(SystemTime::now()) - fingerprint.newest_ns();
        let margin = FINE_CLOCK_MARGIN.as_nanos() as i128;
        if (0..margin).contains(&age) {
            std::thread::sleep(Duration::from_nanos((margin - age) as u64 + 1));
        }
    }
}

/// Stream a file through BLAKE3 with bounded memory.
pub fn hash_file(path: &Path) -> io::Result<(Hash, u64)> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    let mut buffer = vec![0u8; length.clamp(1, HASH_BUFFER_BYTES as u64) as usize];
    let mut hasher = Hasher::new();
    let mut total = 0;
    let mut input = super::extents::Extents::new(&mut file)?;
    while total < length {
        let len = (length - total).min(buffer.len() as u64) as usize;
        input.read_exact(&mut buffer[..len])?;
        hasher.update(&buffer[..len]);
        total += len as u64;
    }
    if file.metadata()?.len() != length {
        return Err(io::Error::other("file changed size while being read"));
    }
    Ok((hasher.finalize(), total))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settle(path: &Path) {
        StatCache::wait_until_settled(&fs::metadata(path).unwrap());
    }

    /// Replace the recorded hash so a cache hit is distinguishable from a read.
    fn poison(cache: &mut StatCache, path: &str) -> Hash {
        let marker = Hasher::hash(b"answer came from the cache");
        cache.files.get_mut(path).unwrap().content_hash = marker;
        marker
    }

    #[test]
    fn an_unchanged_file_is_not_read_again_even_across_processes() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("clip.bin");
        fs::write(&file, b"frames").unwrap();
        settle(&file);

        let mut cache = StatCache::load(temp.path());
        assert_eq!(cache.content_hash("clip.bin", &file).unwrap(), Hasher::hash(b"frames"));
        let marker = poison(&mut cache, "clip.bin");
        cache.save();

        let mut reloaded = StatCache::load(temp.path());
        assert_eq!(reloaded.content_hash("clip.bin", &file).unwrap(), marker);
    }

    #[test]
    fn a_same_size_edit_is_always_noticed() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("clip.bin");
        let mut cache = StatCache::load(temp.path());
        for round in 0..50u8 {
            fs::write(&file, [round; 64]).unwrap();
            assert_eq!(
                cache.content_hash("clip.bin", &file).unwrap(),
                Hasher::hash(&[round; 64]),
                "round {round}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_edit_that_restores_the_modification_time_is_noticed() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("clip.bin");
        fs::write(&file, b"before").unwrap();
        settle(&file);
        let mut cache = StatCache::load(temp.path());
        cache.content_hash("clip.bin", &file).unwrap();

        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        fs::write(&file, b"after!").unwrap();
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();

        assert_eq!(cache.content_hash("clip.bin", &file).unwrap(), Hasher::hash(b"after!"));
    }

    #[test]
    fn a_record_taken_in_the_same_clock_tick_is_not_trusted() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("clip.bin");
        fs::write(&file, b"frames").unwrap();
        let metadata = fs::metadata(&file).unwrap();
        let mut cache = StatCache::load(temp.path());
        cache.insert(
            "clip.bin",
            Record {
                fingerprint:  Fingerprint::of(&metadata),
                observed_ns:  Fingerprint::of(&metadata).newest_ns(),
                content_hash: Hasher::hash(b"stale"),
            },
        );
        assert_eq!(cache.lookup("clip.bin", &metadata), None);
        assert_eq!(cache.content_hash("clip.bin", &file).unwrap(), Hasher::hash(b"frames"));
    }

    #[test]
    fn a_damaged_cache_is_ignored() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("clip.bin");
        fs::write(&file, b"frames").unwrap();
        for garbage in [&b""[..], b"\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff", b"{}"] {
            fs::write(temp.path().join(CACHE_FILE), garbage).unwrap();
            let mut cache = StatCache::load(temp.path());
            assert_eq!(cache.content_hash("clip.bin", &file).unwrap(), Hasher::hash(b"frames"));
        }
    }

    #[test]
    fn hashing_covers_files_larger_than_the_buffer() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("big.bin");
        let data: Vec<u8> = (0..HASH_BUFFER_BYTES * 2 + 13)
            .map(|index| (index % 251) as u8)
            .collect();
        fs::write(&file, &data).unwrap();
        assert_eq!(hash_file(&file).unwrap(), (Hasher::hash(&data), data.len() as u64));
        fs::write(&file, b"").unwrap();
        assert_eq!(hash_file(&file).unwrap(), (Hasher::hash(b""), 0));
    }
}
