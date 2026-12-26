//! Distinct payload objects needed to reconstruct a snapshot. Follow the
//! file named by each edit, not every other path in a historical manifest.
//! Count raw payload bytes before encryption/packing. Inline atoms, record
//! metadata, unrelated history and disk allocation are separate quantities.

use std::collections::HashMap;

use dits_core::recipe::{Recipe, MAX_LINKS};

use super::{
    peer::Payload, recipe::invalid, FileDedupStats, FileStats, ObjectType, RepoDedupStats,
    RepoError, Repository,
};
use crate::core::{Hash, Manifest, ManifestEntry};

type Objects = HashMap<Payload, u64>;

fn add(total: &mut u64, n: u64) -> Result<(), RepoError> {
    *total = total
        .checked_add(n)
        .ok_or_else(|| invalid("snapshot size overflow"))?;
    Ok(())
}

fn insert(out: &mut Objects, key: Payload, size: u64) -> Result<(), RepoError> {
    if out.insert(key, size).is_some_and(|other| other != size) {
        return Err(invalid("conflicting lengths for a shared payload"));
    }
    Ok(())
}

fn chunks(out: &Objects) -> Vec<Hash> {
    let mut hashes = out
        .keys()
        .filter_map(|key| match key {
            Payload::Cas(ObjectType::Chunk, hash) => Some(*hash),
            _ => None,
        })
        .collect::<Vec<_>>();
    hashes.sort_unstable_by_key(|hash| *hash.as_bytes());
    hashes
}

#[derive(Default)]
struct Usage {
    files: usize,
    size:  u64,
}

type UseCounts = HashMap<Payload, Usage>;

impl Repository {
    fn payloads(&self, entry: &ManifestEntry) -> Result<Objects, RepoError> {
        self.check_restorable(entry)?;
        let mut out = Objects::new();
        self.references(entry, &mut out)?;
        Ok(out)
    }

    fn references(&self, entry: &ManifestEntry, out: &mut Objects) -> Result<(), RepoError> {
        let mut current = std::borrow::Cow::Borrowed(entry);
        for _ in 0..=MAX_LINKS {
            let entry = current.as_ref();
            if entry.is_git_text() {
                let key = Payload::text(
                    entry
                        .git_oid
                        .as_deref()
                        .ok_or_else(|| invalid("missing text ID"))?,
                )
                .map_err(|e| invalid(e.to_string()))?;
                insert(out, key, entry.size)?;
                return Ok(());
            }
            for c in &entry.chunks {
                insert(out, Payload::Cas(ObjectType::Chunk, c.hash), c.size)?;
            }
            if let Some(mp4) = &entry.mp4_metadata {
                for oid in mp4
                    .ftyp_hash
                    .iter()
                    .chain(&mp4.moov_hash)
                    .chain(mp4.other_atoms.iter().filter_map(|a| a.hash.as_ref()))
                {
                    let key = Payload::Cas(ObjectType::Blob, *oid);
                    if !out.contains_key(&key) {
                        insert(out, key, self.objects().load_blob(oid)?.len() as u64)?;
                    }
                }
            }
            let (tree, path) = match self.recipe(entry)? {
                Some(Recipe::Blocks(blocks)) => {
                    for b in blocks {
                        insert(out, Payload::Cas(ObjectType::Chunk, b.hash), u64::from(b.size))?;
                    }
                    return Ok(());
                },
                Some(Recipe::Residual(r)) => {
                    for p in r.parts {
                        insert(out, Payload::Cas(ObjectType::Chunk, p.hash), u64::from(p.bytes))?;
                    }
                    (r.predictor.manifest, r.predictor.path)
                },
                Some(Recipe::Reapply(r)) => {
                    insert(
                        out,
                        Payload::Cas(ObjectType::Chunk, r.operation),
                        u64::from(r.encoded_size),
                    )?;
                    (r.manifest, r.path)
                },
                Some(Recipe::Edit(e)) => (e.manifest, e.path),
                Some(Recipe::Assembly(a)) => (a.manifest, a.path),
                None => return Ok(()),
            };
            let before = self
                .load_manifest(&tree)?
                .remove(&path)
                .ok_or(RepoError::FileNotFound(path))?;
            current = std::borrow::Cow::Owned(before);
        }
        Err(invalid("recipe history limit exceeded"))
    }

    fn use_counts(&self, tree: &Manifest) -> Result<UseCounts, RepoError> {
        let mut all = UseCounts::new();
        for (_, entry) in tree.iter() {
            for (key, size) in self.payloads(entry)? {
                let record = all.entry(key).or_default();
                if record.files != 0 && record.size != size {
                    return Err(invalid("shared payload size mismatch"));
                }
                record.files += 1;
                record.size = size;
            }
        }
        Ok(all)
    }

    /// Raw content bytes needed for a snapshot or one selected file that
    /// the reference snapshot does not already require. Sync may find
    /// additional reusable objects from other local history.
    pub fn payload_difference(
        &self,
        base: &Hash,
        commit: &Hash,
        path: Option<&str>,
    ) -> Result<u64, RepoError> {
        let old = self.use_counts(&self.manifest_of(base)?)?;
        let tree = self.manifest_of(commit)?;
        let mut bytes = 0;
        if let Some(name) = path {
            let item = tree
                .get(name)
                .ok_or_else(|| RepoError::FileNotFound(name.to_string()))?;
            for (key, n) in self.payloads(item)? {
                if !old.contains_key(&key) {
                    add(&mut bytes, n)?;
                }
            }
        } else {
            for (key, record) in self.use_counts(&tree)? {
                if !old.contains_key(&key) {
                    add(&mut bytes, record.size)?;
                }
            }
        }
        Ok(bytes)
    }

    pub fn file_stats_for_commit(&self, commit_hash: &Hash) -> Result<Vec<FileStats>, RepoError> {
        let commit = self.load_commit(commit_hash)?;
        let manifest = self.load_manifest(&commit.manifest)?;
        let mut files = Vec::new();
        for (path, entry) in manifest.iter() {
            let chunk_hashes = chunks(&self.payloads(entry)?);
            files.push(FileStats {
                path: path.clone(),
                manifest_hash: commit.manifest,
                content_hash: entry.content_hash,
                file_size: entry.size,
                chunk_count: chunk_hashes.len(),
                chunk_hashes,
                is_mp4: entry.mp4_metadata.is_some(),
            });
        }
        Ok(files)
    }

    pub fn compute_repo_dedup_stats(
        &self,
        commit_hash: &Hash,
    ) -> Result<RepoDedupStats, RepoError> {
        let tree = self.manifest_of(commit_hash)?;
        let mut logical_size = 0;
        let mut physical_size = 0;
        let mut unique_chunk_count = 0;
        let mut file_count = 0;
        for (_, entry) in tree.iter() {
            add(&mut logical_size, entry.size)?;
            file_count += 1;
        }
        let counts = self.use_counts(&tree)?;
        let payload_objects = counts.len();
        for (key, usage) in counts {
            add(&mut physical_size, usage.size)?;
            if matches!(key, Payload::Cas(ObjectType::Chunk, _)) {
                unique_chunk_count += 1;
            }
        }
        let saved_bytes = logical_size.saturating_sub(physical_size);
        Ok(RepoDedupStats {
            commit_hash: *commit_hash,
            file_count,
            logical_size,
            unique_chunk_count,
            payload_objects,
            physical_size,
            saved_bytes,
            dedup_ratio: if logical_size == 0 {
                1.0
            } else {
                physical_size as f64 / logical_size as f64
            },
            savings_percentage: 100.0 * saved_bytes as f64 / logical_size.max(1) as f64,
        })
    }

    pub fn compute_file_dedup_stats(
        &self,
        commit_hash: &Hash,
        path: &str,
    ) -> Result<FileDedupStats, RepoError> {
        let commit = self.load_commit(commit_hash)?;
        let tree = self.load_manifest(&commit.manifest)?;
        let entry = tree
            .get(path)
            .ok_or_else(|| RepoError::FileNotFound(path.to_string()))?;
        let counts = self.use_counts(&tree)?;
        let objects = self.payloads(entry)?;
        let chunk_hashes = chunks(&objects);
        let chunk_count = chunk_hashes.len();
        let mut shared_chunk_count = 0;
        let mut estimated_unique_bytes = 0;
        let mut payload_bytes = 0;
        for (key, n) in &objects {
            add(&mut payload_bytes, *n)?;
            let count = counts
                .get(key)
                .ok_or_else(|| invalid("missing payload reference"))?;
            if count.files == 1 {
                add(&mut estimated_unique_bytes, *n)?;
            } else if matches!(key, Payload::Cas(ObjectType::Chunk, _)) {
                shared_chunk_count += 1;
            }
        }
        Ok(FileDedupStats {
            path: path.to_string(),
            manifest_hash: commit.manifest,
            content_hash: entry.content_hash,
            logical_size: entry.size,
            chunk_count,
            shared_chunk_count,
            unique_chunk_count: chunk_count - shared_chunk_count,
            estimated_unique_bytes,
            payload_bytes,
            payload_objects: objects.len(),
            chunk_hashes,
            is_mp4: entry.mp4_metadata.is_some(),
        })
    }
}
