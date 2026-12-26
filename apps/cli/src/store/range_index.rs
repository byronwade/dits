//! Local acceleration for a pinned, already verified base. The index is a
//! disposable hint. Never trust an indexed value without re-deriving the old
//! content ID from the exact same unchanged siblings used for the new one.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use dits_core::{
    range_index::{hash_leaf, leaf_count, Builder, Need, Plan, Update, Value, MAX_TOUCHED, WIDTH},
    recipe::{Edit, MAX_DEPTH},
};

use super::{
    atomic::replace_file, recipe::invalid, ContentMap, ContentSink, RepoError, Repository,
};
use crate::core::{Hash, ManifestEntry};

const DIRECTORY: &str = "verification-v1";
const FULL: &[u8; 8] = b"DTSB3IX\x01";
const DELTA: &[u8; 8] = b"DTSB3DL\x01";
const MAX_NODES: usize = MAX_TOUCHED * 24;
// At this many local overlays, roll the next update up against the
// original full table. Reading the next proof remains bounded even when
// many hundreds of direct-parent recipes accumulate.
const ROLL_UP: usize = 8;
const REBUILD: &str = "missing or invalid verification index. Rebuild it with dits cat FILE \
                       --source REV --verify-only --build-index";

fn directory(repo: &Repository, create: bool) -> Result<PathBuf, RepoError> {
    let dir = repo.dits_dir().join(DIRECTORY);
    if create {
        match fs::create_dir(&dir) {
            Ok(()) => {},
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {},
            Err(e) => return Err(e.into()),
        }
    }
    if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return Err(invalid(REBUILD));
    }
    Ok(dir)
}

struct Sink {
    size:    u64,
    builder: Builder,
}

impl ContentSink for Sink {
    fn append(&mut self, data: &[u8]) -> io::Result<()> {
        self.builder.extend(data).map_err(io::Error::other)
    }
    fn restart(&mut self) -> io::Result<()> {
        self.builder = Builder::new(self.size).map_err(io::Error::other)?;
        Ok(())
    }
}

impl Repository {
    /// Replay the complete stored file. Check the normal flat digest *and*
    /// this independently computed tree root before publishing the cache.
    pub fn build_verification_index(&self, entry: &ManifestEntry) -> Result<u64, RepoError> {
        let mut sink =
            Sink { size: entry.size, builder: Builder::new(entry.size).map_err(invalid)? };
        let dir = directory(self, true)?;
        self.materialize(entry, &mut sink)?;
        let index = sink.builder.finish().map_err(invalid)?;
        if index.hash != entry.content_hash {
            return Err(invalid("verification index root mismatch"));
        }
        let mut bytes = Vec::with_capacity(16 + index.values.len() * 32);
        bytes.extend(FULL);
        bytes.extend(entry.size.to_le_bytes());
        bytes.extend_from_slice(index.values.as_flattened());
        replace_file(&dir, &dir.join(index.hash.to_hex()), &bytes)?;
        Ok(bytes.len() as u64)
    }
}

fn array<const N: usize>(file: &mut impl Read) -> Result<[u8; N], RepoError> {
    let mut buf = [0; N];
    file.read_exact(&mut buf).map_err(|_| invalid(REBUILD))?;
    Ok(buf)
}

struct Cached {
    anchor:   Hash,
    depth:    usize,
    full:     File,
    overlays: BTreeMap<u32, Value>,
}

impl Cached {
    /// Open only local named caches. The sparse overlays are small and
    /// bounded. The base table can be large, so fetch just the required
    /// siblings by slot. An unrelated damaged slot is never evidence.
    fn open(dir: &Path, mut id: Hash, size: u64) -> Result<Self, RepoError> {
        let slots = 2 * (leaf_count(size).map_err(invalid)? - 1);
        let mut visited = BTreeSet::new();
        let mut overlays = BTreeMap::new();
        for depth in 0..=MAX_DEPTH {
            if !visited.insert(id) {
                return Err(invalid(REBUILD));
            }
            let path = dir.join(id.to_hex());
            if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
                return Err(invalid(REBUILD));
            }
            let mut opts = OpenOptions::new();
            opts.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            let mut file = opts.open(path).map_err(|_| invalid(REBUILD))?;
            let header = array::<8>(&mut file)?;
            let len = file.metadata()?.len();
            if u64::from_le_bytes(array(&mut file)?) != size {
                return Err(invalid(REBUILD));
            }
            if &header == FULL && len == 16 + u64::from(slots) * 32 {
                return Ok(Self { anchor: id, depth, full: file, overlays });
            }
            if &header != DELTA {
                return Err(invalid(REBUILD));
            }
            id = Hash::from_bytes(array(&mut file)?);
            let n = u32::from_le_bytes(array(&mut file)?) as usize;
            if !(1..=MAX_NODES).contains(&n) || len != 52 + 36 * n as u64 {
                return Err(invalid(REBUILD));
            }
            let mut previous = 0;
            let mut records = vec![0; n * 36];
            file.read_exact(&mut records)
                .map_err(|_| invalid(REBUILD))?;
            for row in records.as_chunks::<36>().0 {
                let slot = u32::from_le_bytes(row[..4].try_into().unwrap());
                if slot <= previous || slot > slots {
                    return Err(invalid(REBUILD));
                }
                previous = slot;
                overlays
                    .entry(slot)
                    .or_insert_with(|| row[4..].try_into().unwrap());
            }
        }
        Err(invalid(REBUILD))
    }

    fn get(&mut self, slot: u32) -> Result<Value, RepoError> {
        if let Some(value) = self.overlays.get(&slot) {
            return Ok(*value);
        }
        self.full
            .seek(SeekFrom::Start(16 + 32 * u64::from(slot - 1)))?;
        array(&mut self.full)
    }
}

pub(super) struct Proof {
    size:     u64,
    parent:   Hash,
    plan:     Plan,
    siblings: BTreeMap<u32, Value>,
    compact:  Option<Cached>,
}

impl Proof {
    pub(super) fn affected_bytes(&self) -> u64 {
        self.plan.affected_bytes()
    }

    /// Re-read and hash every affected old range, authenticate the supplied
    /// frontier and retain those exact values across both target replays.
    pub(super) fn open(
        repo: &Repository,
        entry: &ManifestEntry,
        edit: &Edit,
    ) -> Result<Self, RepoError> {
        let plan = Plan::new(entry.size, edit).map_err(invalid)?;
        let mut cache = Cached::open(&directory(repo, false)?, entry.content_hash, entry.size)?;
        let mut siblings = BTreeMap::new();
        let map = repo.content_map(entry)?;
        let old = evaluate(repo, &plan, &map, |slot| {
            let value = cache.get(slot)?;
            siblings.insert(slot, value);
            Ok(value)
        })?;
        if old.hash != entry.content_hash {
            return Err(invalid(REBUILD));
        }
        let compact =
            (cache.depth >= ROLL_UP || cache.overlays.len() >= MAX_NODES).then_some(cache);
        Ok(Self { size: entry.size, parent: entry.content_hash, plan, siblings, compact })
    }

    pub(super) fn compute(&self, repo: &Repository, map: &ContentMap) -> Result<Update, RepoError> {
        if map.size() != self.size {
            return Err(invalid("indexed edit changed the file length"));
        }
        evaluate(repo, &self.plan, map, |slot| {
            self.siblings
                .get(&slot)
                .copied()
                .ok_or_else(|| invalid(REBUILD))
        })
    }

    pub(super) fn verify_and_cache(
        &self,
        repo: &Repository,
        entry: &ManifestEntry,
    ) -> Result<(), RepoError> {
        let result = self.compute(repo, &repo.content_map(entry)?)?;
        if result.hash != entry.content_hash {
            return Err(invalid("indexed replay digest mismatch"));
        }
        if result.replacements.len() > MAX_NODES {
            return Err(invalid("verification overlay too large"));
        }
        let dir = directory(repo, false)?;
        let path = dir.join(result.hash.to_hex());
        // Never replace an existing index with an overlay. A revert could
        // otherwise introduce a dependency cycle through its own previous ID.
        if path.try_exists()? {
            return Ok(());
        }
        let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
        let mut values = BTreeMap::new();
        let parent = if let Some(cache) = &self.compact {
            values.clone_from(&cache.overlays);
            cache.anchor
        } else {
            self.parent
        };
        values.extend(result.replacements);
        if values.len() > MAX_NODES {
            // Roll a very broad update into a new local table, streaming
            // the old slots in order. A corrupt *unused* hint is still
            // untrusted and will fail the ordinary old-root check at use.
            let cache = self.compact.as_ref().ok_or_else(|| invalid(REBUILD))?;
            let mut file = &cache.full;
            file.rewind()?;
            let slots = 2 * (leaf_count(self.size).map_err(invalid)? - 1);
            let mut input = io::BufReader::new(file);
            temp.write_all(&array::<16>(&mut input)?)?;
            let mut writer = io::BufWriter::new(&mut temp);
            for slot in 1..=slots {
                let old = array::<32>(&mut input)?;
                writer.write_all(values.get(&slot).unwrap_or(&old))?;
            }
            writer.flush()?;
        } else {
            let mut bytes = DELTA.to_vec();
            bytes.extend(self.size.to_le_bytes());
            bytes.extend(parent.as_bytes());
            bytes.extend((values.len() as u32).to_le_bytes());
            for (slot, value) in values {
                bytes.extend(slot.to_le_bytes());
                bytes.extend(value);
            }
            temp.write_all(&bytes)?;
        }
        temp.as_file().sync_data()?;
        match temp.persist_noclobber(path) {
            Ok(_) => Ok(()),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e.error.into()),
        }
    }
}

fn evaluate(
    repo: &Repository,
    plan: &Plan,
    map: &ContentMap,
    mut sibling: impl FnMut(u32) -> Result<Value, RepoError>,
) -> Result<Update, RepoError> {
    let mut bytes = vec![0; WIDTH as usize];
    plan.evaluate(|need| match need {
        Need::Sibling(slot) => sibling(slot),
        Need::Bytes { offset, length } => {
            let window = &mut bytes[..length];
            if map.read_at(repo.objects(), offset, window)? != length {
                return Err(invalid("short verification block"));
            }
            hash_leaf(map.size(), offset, window).map_err(invalid)
        },
    })
}
