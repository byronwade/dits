//! Turning working-tree files into recorded versions (`dits add`).
//!
//! Content is streamed: apart from small text files and the structural atoms of
//! an MP4, memory use does not depend on file size. A file is only recorded if
//! it held still while it was read, and an MP4 is only split into parts if the
//! parts provably reassemble into the original bytes.

use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File, Metadata},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use walkdir::WalkDir;

use super::{
    materialize::VerifyOnly,
    mp4_layout::{MdatHeader, Mp4Parts, Segment, MAX_STRUCTURE_BYTES},
    repository::{AddFailure, AddResult, RepoError, Repository},
    restore::staged_tree,
    stat_cache::{Fingerprint, StatCache},
    worktree::staged_status,
};
use crate::{
    core::{
        stream_chunk_reader, ChunkRef, ChunkStreamError, FileStatus, FileType, Hash, Hasher, Index,
        IndexEntry, Manifest, Mp4Metadata, StorageStrategy, StoredAtom, StreamChunkSummary,
    },
    mp4::{Deconstructor, Mp4Parser},
    util::path_is_within,
};

/// Text above this size is stored as chunks. Line-based tooling is not useful
/// at that size, and the Git object format would hold the whole file in memory.
const MAX_GIT_TEXT_BYTES: u64 = 32 * 1024 * 1024;

/// Atoms below this size are kept inside the manifest instead of an object.
const INLINE_ATOM_BYTES: usize = 64;

/// The content of one file once it is in the object store.
struct StoredContent {
    content_hash: Hash,
    size:         u64,
    chunks:       Vec<ChunkRef>,
    mp4_metadata: Option<Mp4Metadata>,
    storage:      StorageStrategy,
    git_oid:      Option<String>,
}

/// The version a path should have from now on.
enum Change {
    /// The recorded content of a file that exists.
    Present(IndexEntry),
    /// The content is the committed one, but the committed form of it cannot be
    /// restored. Replacing it is a change even though no byte differs.
    Repaired(IndexEntry),
    /// The file no longer exists.
    Gone,
}

/// Changes made on behalf of one `add` argument.
///
/// Reading media can take hours, so it happens without holding the repository
/// lock. What was found is applied to the index afterwards in one short step.
struct Staging<'a> {
    index:   &'a Index,
    head:    &'a Manifest,
    head_id: Option<Hash>,
    changes: BTreeMap<String, Change>,
}

impl Staging<'_> {
    /// The staged version of `path`, if it is tracked.
    fn get(&self, path: &str) -> Option<&IndexEntry> {
        match self.changes.get(path) {
            Some(Change::Present(entry) | Change::Repaired(entry)) => Some(entry),
            Some(Change::Gone) => None,
            None => self
                .index
                .get(path)
                .filter(|entry| entry.status != FileStatus::Deleted),
        }
    }

    fn record(&mut self, path: &str, change: Change) {
        self.changes.insert(path.to_string(), change);
    }

    /// Tracked paths equal to `scope` or below it, including staged deletions.
    fn paths_in_scope(&self, scope: &str) -> Vec<String> {
        let entries = &self.index.entries;
        if scope == "." {
            entries.keys().cloned().collect()
        } else {
            // '0' directly follows '/', so this range is exactly the directory.
            let below = entries.range(format!("{scope}/")..format!("{scope}0"));
            entries
                .get_key_value(scope)
                .into_iter()
                .chain(below)
                .map(|(path, _)| path.clone())
                .collect()
        }
    }

    /// Every directory below `scope` that contains something tracked.
    fn tracked_directories(&self, scope: &str) -> HashSet<String> {
        let mut directories = HashSet::new();
        for path in self.paths_in_scope(scope) {
            let mut end = path.len();
            while let Some(slash) = path[..end].rfind('/') {
                if !directories.insert(path[..slash].to_string()) {
                    break;
                }
                end = slash;
            }
        }
        directories
    }
}

impl Repository {
    /// Add a file or directory to the staging area.
    pub fn add(&self, path: &str) -> Result<AddResult, RepoError> {
        self.add_paths(&[path])?
            .pop()
            .expect("add_paths returns one outcome per path")
    }

    /// Add several paths while loading and publishing the index only once.
    ///
    /// Paths are independent: one that fails leaves no trace in the index, the
    /// others stay staged, and the caller receives one result per input path in
    /// the original order.
    pub fn add_paths<S: AsRef<str>>(
        &self,
        paths: &[S],
    ) -> Result<Vec<Result<AddResult, RepoError>>, RepoError> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }

        // Malformed input is rejected before the index is read, so a typo never
        // triggers index recovery.
        let prepared: Vec<_> = paths
            .iter()
            .map(|path| self.prepare_add_path(path.as_ref()))
            .collect();
        if prepared.iter().all(Result::is_err) {
            return Ok(prepared
                .into_iter()
                .map(|path| Err(path.expect_err("every path was rejected")))
                .collect());
        }

        let (added, outcomes) = self.examine(prepared)?;
        self.publish_changes(added)?;
        Ok(outcomes)
    }

    fn delta_base(&self) -> Result<(Option<Hash>, Manifest), RepoError> {
        match self.head()? {
            Some(hash) => {
                let id = self.load_commit(&hash)?.manifest;
                Ok((Some(id), self.load_manifest(&id)?))
            },
            None => Ok((None, Manifest::new())),
        }
    }

    /// Read and store the content of what is to be added, without changing the
    /// index.
    #[allow(clippy::type_complexity)]
    fn examine(
        &self,
        prepared: Vec<Result<(String, PathBuf), RepoError>>,
    ) -> Result<(Vec<Added>, Vec<Result<AddResult, RepoError>>), RepoError> {
        let index = self.load_index()?;
        let (head_id, head) = self.delta_base()?;
        let mut cache = StatCache::load(self.state_dir());
        let mut added = Vec::new();
        let mut outcomes = Vec::with_capacity(prepared.len());
        for prepared in prepared {
            let outcome = prepared.and_then(|(path, full_path)| {
                let mut result = AddResult::default();
                let mut staging =
                    Staging { index: &index, head: &head, head_id, changes: BTreeMap::new() };
                self.stage_path(&mut staging, &path, &full_path, &mut cache, &mut result)?;
                added.push(Added {
                    scope:    path,
                    changes:  staging.changes,
                    failures: result.failures.clone(),
                });
                Ok(result)
            });
            outcomes.push(outcome);
        }
        cache.save();
        Ok((added, outcomes))
    }

    /// Apply what `add` found to the index as it is now.
    ///
    /// Another command may have changed the index or `HEAD` while files were
    /// being read. Every change is therefore expressed relative to the current
    /// commit again, and paths that were not added keep their current state.
    fn publish_changes(&self, added: Vec<Added>) -> Result<(), RepoError> {
        let _lock = self.lock()?;
        let conflicts = match self.operation()? {
            Some(operation) => operation.conflicts,
            None => BTreeMap::new(),
        };
        // Staging a conflicting file is how its conflict is settled.
        let resolved: Vec<&str> = conflicts
            .keys()
            .map(String::as_str)
            .filter(|path| added.iter().any(|added| added.settles(path)))
            .collect();
        let changes: Vec<(String, Change)> =
            added.into_iter().flat_map(|added| added.changes).collect();
        if !changes.is_empty() {
            let mut index = self.load_index()?;
            let head = self.head_tree()?;
            for (path, change) in changes {
                let committed = head.get(&path);
                match change {
                    Change::Present(mut entry) => {
                        entry.status = staged_status(committed, &entry);
                        index.stage(entry);
                    },
                    Change::Repaired(mut entry) => {
                        entry.status = match staged_status(committed, &entry) {
                            FileStatus::Unchanged => FileStatus::Modified,
                            status => status,
                        };
                        index.stage(entry);
                    },
                    Change::Gone => match committed {
                        Some(committed) => index.stage(IndexEntry {
                            status: FileStatus::Deleted,
                            ..IndexEntry::from_manifest_entry(committed)
                        }),
                        None => {
                            index.unstage(&path);
                        },
                    },
                }
            }
            self.save_index(&index)?;
        }
        self.mark_resolved(resolved)
    }

    /// The tracked files as they are in the working tree now, stored but not
    /// staged.
    pub(crate) fn snapshot_tracked(&self) -> Result<Manifest, RepoError> {
        let index = self.load_index()?;
        let (head_id, head) = self.delta_base()?;
        let mut cache = StatCache::load(self.state_dir());
        let mut result = AddResult::default();
        let mut staging = Staging { index: &index, head: &head, head_id, changes: BTreeMap::new() };
        for path in staging.paths_in_scope(".") {
            if staging.get(&path).is_none() || self.is_left_out(&path)? {
                continue;
            }
            if self.is_gone(&path)? {
                staging.record(&path, Change::Gone);
                continue;
            }
            let full_path = self.resolve_worktree_path(&path)?;
            if !fs::symlink_metadata(&full_path)?.is_file() {
                return Err(RepoError::InvalidPath {
                    path,
                    reason: "it is no longer a regular file".to_string(),
                });
            }
            self.stage_file(&mut staging, &path, &full_path, &mut cache, &mut result)?;
        }
        cache.save();

        let mut tree = staged_tree(&index);
        for (path, change) in staging.changes {
            match change {
                Change::Present(entry) | Change::Repaired(entry) => {
                    tree.add(entry.to_manifest_entry())
                },
                Change::Gone => {
                    tree.remove(&path);
                },
            }
        }
        Ok(tree)
    }

    fn prepare_add_path(&self, path: &str) -> Result<(String, PathBuf), RepoError> {
        // Store repository-relative paths with `/` on every platform so
        // manifests and commit hashes match across Windows and Unix.
        let path = crate::util::normalize_repo_input_path(path)
            .map_err(|reason| RepoError::InvalidPath { path: path.to_string(), reason })?;
        let full_path = if path == "." {
            self.work_dir().to_path_buf()
        } else {
            self.resolve_worktree_path(&path)?
        };
        Ok((path, full_path))
    }

    /// Bring the staged state of one file or directory up to date.
    fn stage_path(
        &self,
        staging: &mut Staging<'_>,
        path: &str,
        full_path: &Path,
        cache: &mut StatCache,
        result: &mut AddResult,
    ) -> Result<(), RepoError> {
        let metadata = match fs::symlink_metadata(full_path) {
            Ok(metadata) => metadata,
            Err(error) if is_missing(&error) => {
                if self.stage_missing(staging, path, result) {
                    return Ok(());
                }
                return Err(RepoError::FileNotFound(path.to_string()));
            },
            Err(error) => return Err(error.into()),
        };

        // Ignore rules keep new files out. They never hide a tracked file.
        let ignored = if metadata.is_dir() {
            self.ignore().is_directory_ignored(path)
        } else {
            self.ignore().is_ignored_str(path)
        };
        if ignored && staging.paths_in_scope(path).is_empty() {
            return Err(RepoError::FileIgnored(path.to_string()));
        }

        if metadata.is_file() {
            self.stage_file(staging, path, full_path, cache, result)?;
            // Anything recorded below a folder of this name is gone.
            self.stage_missing(staging, path, result);
            return Ok(());
        }
        if !metadata.is_dir() {
            return Err(RepoError::InvalidPath {
                path:   path.to_string(),
                reason: "only regular files and directories can be added".to_string(),
            });
        }
        self.stage_directory(staging, path, full_path, cache, result)
    }

    /// Stage everything below a directory.
    ///
    /// A problem with one file does not keep the others from being staged. It
    /// is reported in [`AddResult::failures`], and the file keeps the version
    /// it had in the index.
    fn stage_directory(
        &self,
        staging: &mut Staging<'_>,
        path: &str,
        full_path: &Path,
        cache: &mut StatCache,
        result: &mut AddResult,
    ) -> Result<(), RepoError> {
        let tracked = staging.tracked_directories(path);
        let walker = WalkDir::new(full_path)
            .into_iter()
            .filter_entry(|entry| self.should_visit(&tracked, entry));
        for entry in walker {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    // An unreadable directory must not look like deletions.
                    let place = error.path().unwrap_or(full_path);
                    let vanished = error.io_error().is_some_and(is_missing);
                    if !vanished {
                        result.failures.push(AddFailure {
                            path:   self.display_path(place),
                            reason: match error.io_error() {
                                Some(error) => error.to_string(),
                                None => error.to_string(),
                            },
                        });
                    }
                    continue;
                },
            };
            if entry.file_type().is_dir() {
                continue;
            }
            match self.stage_found(staging, &entry, cache, result) {
                Ok(()) => {},
                Err(error) if concerns_one_file(&error) => {
                    let vanished = matches!(&error, RepoError::Io(error) if is_missing(error));
                    if !vanished {
                        result.failures.push(AddFailure {
                            path:   self.display_path(entry.path()),
                            reason: error.to_string(),
                        });
                    }
                },
                Err(error) => return Err(error),
            }
        }

        // Adding a directory reconciles everything tracked below it: files that
        // disappeared become staged deletions.
        self.stage_missing(staging, path, result);
        Ok(())
    }

    /// Stage one entry found while walking a directory.
    fn stage_found(
        &self,
        staging: &mut Staging<'_>,
        entry: &walkdir::DirEntry,
        cache: &mut StatCache,
        result: &mut AddResult,
    ) -> Result<(), RepoError> {
        let path = self.repo_path(entry.path())?;
        let is_tracked = staging.get(&path).is_some();
        if crate::util::metadata_component(&path).is_some()
            || (!is_tracked && self.ignore().is_ignored_str(&path))
        {
            result.files_ignored += 1;
            return Ok(());
        }
        crate::util::validate_repo_relative_path(&path)
            .map_err(|reason| RepoError::InvalidPath { path: path.clone(), reason })?;
        // Symlink versioning is not supported yet. Skip them, but count them so
        // the user is warned rather than silently losing links.
        if entry.file_type().is_symlink() {
            result.symlinks_skipped += 1;
            return Ok(());
        }
        if entry.file_type().is_file() {
            self.stage_file(staging, &path, entry.path(), cache, result)?;
        }
        Ok(())
    }

    /// A path for messages. It may not be usable as a path again.
    fn display_path(&self, full_path: &Path) -> String {
        let relative = full_path.strip_prefix(self.work_dir()).unwrap_or(full_path);
        match crate::util::normalize_separators(&relative.to_string_lossy()) {
            path if path.is_empty() => ".".to_string(),
            path => path,
        }
    }

    /// Skip ignored directories unless something below them is tracked.
    fn should_visit(&self, tracked: &HashSet<String>, entry: &walkdir::DirEntry) -> bool {
        if entry.depth() == 0 || !entry.file_type().is_dir() {
            return true;
        }
        match self.repo_path(entry.path()) {
            Ok(path) => {
                self.ignore().should_descend_into(&path)
                    || (crate::util::metadata_component(&path).is_none() && tracked.contains(&path))
            },
            // Let the loop report the problem.
            Err(_) => true,
        }
    }

    /// Stage the deletion of tracked files under `scope` that no longer exist.
    /// Returns whether anything tracked was missing.
    fn stage_missing(
        &self,
        staging: &mut Staging<'_>,
        scope: &str,
        result: &mut AddResult,
    ) -> bool {
        let mut matched = false;
        for path in staging.paths_in_scope(scope) {
            // Repository metadata recorded by older versions stops being
            // tracked. If a path cannot be examined, it is not known to be
            // gone.
            let is_gone = crate::util::metadata_component(&path).is_some()
                || (!self.is_sparse_excluded(&path) && self.is_gone(&path).unwrap_or(false));
            if !is_gone {
                continue;
            }
            matched = true;
            if staging.get(&path).is_none() {
                // Its deletion is already staged.
                continue;
            }
            if staging.head.contains(&path) {
                result.files_deleted += 1;
                result.files_staged += 1;
            } else {
                // It was never committed, so there is nothing to delete.
                result.files_unstaged += 1;
            }
            staging.record(&path, Change::Gone);
        }
        matched
    }

    /// Record the current content and mode of one regular file.
    fn stage_file(
        &self,
        staging: &mut Staging<'_>,
        path: &str,
        full_path: &Path,
        cache: &mut StatCache,
        result: &mut AddResult,
    ) -> Result<(), RepoError> {
        let before = fs::metadata(full_path)?;
        let previous = staging.get(path);
        let raw_mode = raw_mode(&before, previous);

        // Fast path: the file provably has not changed since it was recorded.
        if let Some(previous) = previous {
            if cache.lookup(path, &before) == Some(previous.content_hash)
                && self.check_structure(&previous.to_manifest_entry()).is_ok()
            {
                let entry = IndexEntry { mode: raw_mode, ..previous.clone() };
                finish_staging(staging, entry, result);
                return Ok(());
            }
        }

        let mut compact = match (staging.head_id, staging.head.get(path)) {
            (Some(id), Some(base)) => self.try_delta(id, base, full_path, before.len(), result)?,
            _ => None,
        };
        if compact.is_none() && before.len() >= super::delta::LARGE_ORIGINAL {
            compact = Some(self.store_large(path, full_path, before.len(), result)?);
        }
        let stored = match compact {
            Some(entry) => StoredContent {
                content_hash: entry.content_hash,
                size:         entry.size,
                chunks:       entry.chunks,
                mp4_metadata: entry.mp4_metadata,
                storage:      entry.storage,
                git_oid:      entry.git_oid,
            },
            None => self.store_content(path, full_path, &before, result)?,
        };
        let after = fs::metadata(full_path)?;
        ensure_unchanged(path, &before, &after, stored.size)?;
        cache.remember(path, &after, stored.content_hash);

        let entry = IndexEntry {
            path:           path.to_string(),
            content_hash:   stored.content_hash,
            size:           stored.size,
            mtime:          Fingerprint::of(&after).modified_seconds(),
            mode:           raw_mode,
            file_type:      FileType::Regular,
            symlink_target: String::new(),
            chunks:         stored.chunks,
            status:         FileStatus::Added,
            mp4_metadata:   stored.mp4_metadata,
            storage:        stored.storage,
            git_oid:        stored.git_oid,
        };

        // Identical bytes keep the representation they already have, so adding
        // an untouched file never produces a new manifest. The exception is a
        // representation that cannot be restored, which older versions could
        // record: replacing it with a sound one is how a user repairs it.
        if let Some(previous) = staging
            .get(path)
            .filter(|previous| previous.content_hash == entry.content_hash)
        {
            let is_sound = same_representation(previous, &entry)
                || self
                    .materialize(&previous.to_manifest_entry(), &mut VerifyOnly)
                    .is_ok();
            if is_sound {
                let entry = IndexEntry { mode: raw_mode, ..previous.clone() };
                finish_staging(staging, entry, result);
            } else {
                staging.record(path, Change::Repaired(entry));
                result.files_staged += 1;
            }
            return Ok(());
        }
        finish_staging(staging, entry, result);
        Ok(())
    }

    /// Write one file's content to the object store.
    fn store_content(
        &self,
        path: &str,
        full_path: &Path,
        metadata: &Metadata,
        result: &mut AddResult,
    ) -> Result<StoredContent, RepoError> {
        if is_isobmff_name(full_path) {
            if let Some(stored) = self.store_mp4(path, full_path, result)? {
                return Ok(stored);
            }
            return self.store_chunked(path, full_path, result);
        }

        // Extension/filename classification avoids reading whole files just to
        // choose a storage engine. Unknown paths peek a small prefix.
        let classifier = self.file_classifier();
        let mut strategy = classifier.classify(full_path, None);
        let is_unknown = full_path.extension().is_none();
        if metadata.len() > 0 && (strategy == StorageStrategy::GitText || is_unknown) {
            let mut sample = Vec::with_capacity(8192);
            File::open(full_path)?.take(8192).read_to_end(&mut sample)?;
            if strategy == StorageStrategy::DitsChunk {
                strategy = classifier.classify(full_path, Some(&sample));
            }
            // Some names are used for text and for media: `.ts` is TypeScript
            // or an MPEG transport stream.
            if sample.contains(&0) {
                strategy = StorageStrategy::DitsChunk;
            }
        }

        match strategy {
            StorageStrategy::GitText if metadata.len() <= MAX_GIT_TEXT_BYTES => {
                let data = fs::read(full_path)?;
                let oid = self.text_engine()?.store_blob(&data)?;
                result.new_bytes += data.len() as u64;
                Ok(StoredContent {
                    content_hash: Hasher::hash(&data),
                    size:         data.len() as u64,
                    chunks:       Vec::new(),
                    mp4_metadata: None,
                    storage:      StorageStrategy::GitText,
                    git_oid:      Some(oid.to_string()),
                })
            },
            _ => self.store_chunked(path, full_path, result),
        }
    }

    /// Store a file as one sequence of content-defined chunks.
    fn store_chunked(
        &self,
        path: &str,
        full_path: &Path,
        result: &mut AddResult,
    ) -> Result<StoredContent, RepoError> {
        let summary = self.store_chunks(path, File::open(full_path)?, result)?;
        Ok(StoredContent {
            content_hash: summary.content_hash,
            size:         summary.size,
            chunks:       summary.chunk_refs,
            mp4_metadata: None,
            storage:      StorageStrategy::DitsChunk,
            git_oid:      None,
        })
    }

    fn store_chunks(
        &self,
        path: &str,
        reader: impl Read,
        result: &mut AddResult,
    ) -> Result<StreamChunkSummary, RepoError> {
        // A full disk concerns the repository, an unreadable sector only this
        // file. The two must stay distinguishable.
        let mut store_error = None;
        let summary = stream_chunk_reader(reader, &self.chunker_config()?, |chunk| {
            let size = chunk.size() as u64;
            match self.objects().store_chunk(chunk) {
                Ok(true) => {
                    result.new_chunks += 1;
                    result.new_bytes += size;
                    Ok(())
                },
                Ok(false) => {
                    result.dedup_chunks += 1;
                    result.dedup_bytes += size;
                    Ok(())
                },
                Err(error) => {
                    let message = error.to_string();
                    store_error = Some(error);
                    Err(ChunkStreamError::Chunker(message))
                },
            }
        });
        if let Some(error) = store_error {
            return Err(error.into());
        }
        summary.map_err(|error| RepoError::StreamingIngest {
            path:    path.to_string(),
            message: error.to_string(),
        })
    }

    /// Store an MP4/MOV as structural atoms plus chunked media.
    ///
    /// Returns `None` when the file cannot be parsed or when the parts would
    /// not reassemble into exactly the same bytes. The caller then stores it as
    /// an ordinary file, which every Dits version restores correctly.
    fn store_mp4(
        &self,
        path: &str,
        full_path: &Path,
        result: &mut AddResult,
    ) -> Result<Option<StoredContent>, RepoError> {
        let Ok(structure) = Mp4Parser::parse(full_path) else {
            return Ok(None);
        };
        let structural_bytes = structure
            .file_size
            .saturating_sub(structure.mdat.data_length);
        if structural_bytes > MAX_STRUCTURE_BYTES {
            return Ok(None);
        }
        let Ok(parsed) = Deconstructor::deconstruct_parsed(full_path, structure) else {
            return Ok(None);
        };

        let media = parsed.mdat_data_offset..parsed.mdat_data_offset + parsed.mdat_data_size;
        let file_size = parsed.structure.file_size;
        let (parts, mut metadata) = mp4_parts(parsed);
        if !reassembles_exactly(&parts, &metadata, full_path, media.start, file_size)? {
            return Ok(None);
        }

        let mut store_blob = |bytes: &[u8]| -> Result<Hash, RepoError> {
            let (hash, was_new) = self.objects().store_blob(bytes)?;
            if was_new {
                result.new_bytes += bytes.len() as u64;
            } else {
                result.dedup_bytes += bytes.len() as u64;
            }
            Ok(hash)
        };
        metadata.ftyp_hash = Some(store_blob(&parts.ftyp)?);
        metadata.moov_hash = Some(store_blob(&parts.moov)?);
        for (kind, bytes) in parts.others {
            let (hash, inline_data) = if bytes.len() < INLINE_ATOM_BYTES {
                (None, Some(bytes))
            } else {
                (Some(store_blob(&bytes)?), None)
            };
            metadata
                .other_atoms
                .push(StoredAtom { atom_type: kind, hash, inline_data });
        }

        // One sequential pass hashes the whole file and chunks the media in it.
        let mut hasher = Hasher::new();
        let mut file = File::open(full_path)?;
        let before = hash_exactly(&mut file, media.start, &mut hasher)?;
        let summary = self.store_chunks(
            path,
            HashingReader { inner: (&mut file).take(metadata.mdat_size), hasher: &mut hasher },
            result,
        )?;
        let after = hash_exactly(&mut file, u64::MAX, &mut hasher)?;

        Ok(Some(StoredContent {
            content_hash: hasher.finalize(),
            size:         before + summary.size + after,
            chunks:       summary.chunk_refs,
            mp4_metadata: Some(metadata),
            storage:      StorageStrategy::DitsChunk,
            git_oid:      None,
        }))
    }
}

/// What one `add` argument found.
struct Added {
    scope:    String,
    changes:  BTreeMap<String, Change>,
    failures: Vec<AddFailure>,
}

impl Added {
    /// Whether adding this argument decided what to do about `path`.
    fn settles(&self, path: &str) -> bool {
        path_is_within(path, &self.scope)
            && !self
                .failures
                .iter()
                .any(|failure| path_is_within(path, &failure.path))
    }
}

/// Give an entry its status relative to the commit and record it if that
/// changes anything.
fn finish_staging(staging: &mut Staging<'_>, mut entry: IndexEntry, result: &mut AddResult) {
    entry.status = staged_status(staging.head.get(&entry.path), &entry);
    let already_staged = staging.get(&entry.path).is_some_and(|previous| {
        previous.content_hash == entry.content_hash
            && previous.manifest_mode() == entry.manifest_mode()
            && previous.status == entry.status
    });
    if !already_staged {
        if entry.status != FileStatus::Unchanged {
            result.files_staged += 1;
        }
        let path = entry.path.clone();
        staging.record(&path, Change::Present(entry));
    }
}

/// Refuse a file that was written to while it was being read. What was read may
/// be a mixture of two versions that never existed.
fn ensure_unchanged(
    path: &str,
    before: &Metadata,
    after: &Metadata,
    bytes_read: u64,
) -> Result<(), RepoError> {
    let (expected, actual) = (Fingerprint::of(before), Fingerprint::of(after));
    if expected == actual && bytes_read == expected.size() {
        return Ok(());
    }
    Err(RepoError::SourceMutated {
        path:           path.to_string(),
        expected_size:  expected.size(),
        expected_mtime: expected.modified_seconds(),
        actual_size:    after.len(),
        actual_mtime:   actual.modified_seconds(),
    })
}

/// Whether an error means that nothing exists at a path.
fn is_missing(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
}

/// Whether an error is about the file being read and not about the repository.
fn concerns_one_file(error: &RepoError) -> bool {
    matches!(
        error,
        RepoError::Io(_)
            | RepoError::InvalidPath { .. }
            | RepoError::SourceMutated { .. }
            | RepoError::StreamingIngest { .. }
    )
}

fn mp4_parts(parsed: crate::mp4::DeconstructedMp4) -> (Mp4Parts, Mp4Metadata) {
    let table_offsets = |start: u64, count: u32| (start - parsed.structure.moov.start, count);
    let metadata = Mp4Metadata {
        ftyp_hash:             None,
        moov_hash:             None,
        moov_size:             parsed.moov_data.len() as u64,
        mdat_size:             parsed.mdat_data_size,
        needs_offset_patching: parsed.has_normalized_offsets(),
        stco_offsets:          parsed
            .structure
            .stco_locations
            .iter()
            .map(|table| table_offsets(table.data_offset, table.entry_count))
            .collect(),
        co64_offsets:          parsed
            .structure
            .co64_locations
            .iter()
            .map(|table| table_offsets(table.data_offset, table.entry_count))
            .collect(),
        atom_order:            parsed
            .structure
            .atoms
            .iter()
            .map(|atom| atom.atom_type.as_fourcc())
            .collect(),
        other_atoms:           Vec::new(),
    };
    let parts = Mp4Parts {
        ftyp:   parsed.ftyp_data,
        moov:   parsed.moov_data,
        others: parsed
            .other_atoms
            .into_iter()
            .map(|(kind, bytes)| (kind.as_fourcc(), bytes))
            .collect(),
    };
    (parts, metadata)
}

/// Exercise the same layout algorithm as storage while keeping media out of
/// memory. Compare every reconstructed header and atom against its original
/// position, and hash the exact media range streamed between those atoms.
pub fn roundtrip_mp4(path: &Path, sink: &mut dyn io::Write) -> Result<(Hash, u64), RepoError> {
    use super::recipe::invalid;
    let info = fs::symlink_metadata(path)?;
    if !info.is_file() {
        return Err(invalid("expected an ordinary MP4 file"));
    }
    let stamp = Fingerprint::of(&info);
    let parsed = Deconstructor::deconstruct(path).map_err(|e| invalid(e.to_string()))?;
    let at = parsed.mdat_data_offset;
    let form = match parsed.mdat_header.as_slice() {
        [0, 0, 0, 0, _, _, _, _] => MdatHeader::ToEndOfFile,
        header if header.len() == 16 => MdatHeader::Extended,
        _ => MdatHeader::Canonical,
    };
    let (parts, metadata) = mp4_parts(parsed);
    let segments = parts
        .segments(&metadata, form)
        .map_err(|e| invalid(e.to_string()))?;
    let mut source = File::open(path)?;
    let mut hasher = Hasher::new();
    let mut pos = 0;
    let mut buffer = vec![0; 1 << 20];
    for segment in segments {
        let size = segment.len();
        if matches!(&segment, Segment::Media { .. }) && at != pos {
            return Err(invalid("media offset changed during reconstruction"));
        }
        let mut done = 0;
        while done < size {
            let n = (size - done).min(buffer.len() as u64) as usize;
            source.read_exact(&mut buffer[..n])?;
            let bytes = match &segment {
                Segment::Literal(bytes) => &bytes[done as usize..done as usize + n],
                Segment::Media { .. } => &buffer[..n],
            };
            if bytes != &buffer[..n] {
                return Err(invalid("reconstructed bytes differ from MP4 input"));
            }
            sink.write_all(bytes)?;
            hasher.update(bytes);
            done += n as u64;
        }
        pos += size;
    }
    if pos != info.len()
        || source.read(&mut [0u8; 1])? != 0
        || Fingerprint::of(&source.metadata()?) != stamp
        || Fingerprint::of(&fs::symlink_metadata(path)?) != stamp
    {
        return Err(invalid("source changed during MP4 comparison"));
    }
    sink.flush()?;
    Ok((hasher.finalize(), pos))
}

/// Prove that restoring the parts yields the original file.
///
/// The structural bytes are compared directly. The media payload does not need
/// to be: it is stored as content-addressed chunks of the very range compared
/// here, so only its position and length can be wrong.
fn reassembles_exactly(
    parts: &Mp4Parts,
    metadata: &Mp4Metadata,
    full_path: &Path,
    media_start: u64,
    file_size: u64,
) -> io::Result<bool> {
    if !parts.readable_by_type_lookup() {
        return Ok(false);
    }
    let Ok(segments) = parts.segments(metadata, MdatHeader::Canonical) else {
        return Ok(false);
    };
    if segments.iter().map(Segment::len).sum::<u64>() != file_size {
        return Ok(false);
    }

    let mut file = File::open(full_path)?;
    let mut position = 0u64;
    for segment in &segments {
        match segment {
            Segment::Literal(expected) => {
                file.seek(SeekFrom::Start(position))?;
                let mut actual = vec![0u8; expected.len()];
                file.read_exact(&mut actual)?;
                if &actual != expected {
                    return Ok(false);
                }
            },
            Segment::Media { .. } if position != media_start => return Ok(false),
            Segment::Media { .. } => {},
        }
        position += segment.len();
    }
    Ok(true)
}

/// Feeds everything read through it into a hash.
struct HashingReader<'a, R> {
    inner:  R,
    hasher: &'a mut Hasher,
}

impl<R: Read> Read for HashingReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.hasher.update(&buffer[..count]);
        Ok(count)
    }
}

/// Hash up to `limit` bytes from the current position.
fn hash_exactly(file: &mut File, limit: u64, hasher: &mut Hasher) -> io::Result<u64> {
    io::copy(&mut HashingReader { inner: file.take(limit), hasher }, &mut io::sink())
}

/// Whether two entries store the same bytes in the same way.
fn same_representation(left: &IndexEntry, right: &IndexEntry) -> bool {
    let form = |entry: &IndexEntry| {
        serde_json::to_value((&entry.chunks, &entry.mp4_metadata, &entry.storage, &entry.git_oid))
            .expect("index entries always serialize")
    };
    form(left) == form(right)
}

/// The mode recorded for a file.
///
/// Platforms without Unix permissions cannot observe the executable bit, so
/// they keep whatever was recorded before instead of silently clearing it.
fn raw_mode(metadata: &Metadata, previous: Option<&IndexEntry>) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = previous;
        metadata.permissions().mode()
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        previous.map_or(0o100_644, |entry| entry.mode)
    }
}

/// Whether a name belongs to the ISO base media family (MP4, MOV, …), whose
/// structure can be versioned separately from its media payload.
fn is_isobmff_name(path: &Path) -> bool {
    const EXTENSIONS: [&str; 11] =
        ["mp4", "m4v", "mov", "m4a", "m4b", "m4p", "3gp", "3g2", "mj2", "mqv", "f4v"];
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            EXTENSIONS
                .iter()
                .any(|known| known.eq_ignore_ascii_case(extension))
        })
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn a_file_that_changed_while_it_was_read_is_refused() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("take.mov");
        fs::write(&path, b"first").unwrap();
        let before = fs::metadata(&path).unwrap();
        ensure_unchanged("take.mov", &before, &before, 5).unwrap();

        // Fewer bytes than the file is supposed to have.
        assert!(matches!(
            ensure_unchanged("take.mov", &before, &before, 4),
            Err(RepoError::SourceMutated { expected_size: 5, .. })
        ));

        StatCache::wait_until_settled(&before);
        fs::write(&path, b"other").unwrap();
        let after = fs::metadata(&path).unwrap();
        assert!(matches!(
            ensure_unchanged("take.mov", &before, &after, 5),
            Err(RepoError::SourceMutated { .. })
        ));
    }

    #[test]
    fn a_commit_made_while_files_are_read_is_not_undone() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let write = |name: &str, content: &str| fs::write(temp.path().join(name), content).unwrap();
        write("kept.txt", "one");
        write("edited.txt", "one");
        write("removed.txt", "one");
        repo.add(".").unwrap();
        repo.commit("first").unwrap();

        write("edited.txt", "two");
        write("new.txt", "new");
        fs::remove_file(temp.path().join("removed.txt")).unwrap();
        let paths = ["edited.txt", "new.txt", "removed.txt"];
        let prepared = paths
            .iter()
            .map(|path| repo.prepare_add_path(path))
            .collect();
        let (added, _) = repo.examine(prepared).unwrap();

        // Meanwhile another process commits exactly one of these changes, and a
        // change to a file that is not being added.
        let other = Repository::open(temp.path()).unwrap();
        write("kept.txt", "two");
        other.add("kept.txt").unwrap();
        other.add("edited.txt").unwrap();
        let second = other.commit("second").unwrap();

        repo.publish_changes(added).unwrap();

        let index = repo.load_index().unwrap();
        assert_eq!(index.base_commit, Some(second.hash));
        let status = |path: &str| index.get(path).map(|entry| entry.status);
        assert_eq!(status("kept.txt"), Some(FileStatus::Unchanged));
        assert_eq!(status("edited.txt"), Some(FileStatus::Unchanged));
        assert_eq!(status("new.txt"), Some(FileStatus::Added));
        assert_eq!(status("removed.txt"), Some(FileStatus::Deleted));
        assert_eq!(index.get("kept.txt").unwrap().content_hash, Hasher::hash(b"two"));
    }

    #[test]
    fn problems_with_the_repository_are_not_blamed_on_a_file() {
        let full = io::Error::new(io::ErrorKind::StorageFull, "disk full");
        let store = RepoError::Object(crate::store::ObjectError::Io(full));
        assert!(!concerns_one_file(&store));
        let unreadable = io::Error::new(io::ErrorKind::PermissionDenied, "denied");
        assert!(concerns_one_file(&RepoError::Io(unreadable)));
    }
}
