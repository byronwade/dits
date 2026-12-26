//! Repository operations - high-level API for working with a Dits repository.
//!
//! ## Phase 3.6: Hybrid Storage
//!
//! The repository now supports hybrid storage:
//! - Text files → libgit2 (line diff, 3-way merge, blame)
//! - Binary files → Dits CDC (chunking, deduplication)
//! - NLE projects → Hybrid (Git for metadata, Dits for payload)
//!
//! Files are automatically classified by the `FileClassifier`.

use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use thiserror::Error;

use super::{
    atomic::replace_file,
    operation::OperationKind,
    reflog::set_aside,
    refs::validate_new_ref_name,
    repo_lock::{LockSlot, RepoLock},
    restore::staged_tree,
    sparse::SparseSelection,
    stat_cache::Fingerprint,
    tree_merge::ConflictKind,
    worktree::{relative_to, ConflictList, OverwriteConflict, OverwritePolicy, Transition},
};
use crate::{
    config::Config,
    core::{
        Author, ChunkerConfig, Commit, FileClassifier, FileStatus, Hash, IgnoreMatcher, Index,
        IndexEntry, Manifest,
    },
    security::KeyStore,
    store::{GitTextEngine, ObjectStore, RefStore},
};

/// Index metadata should remain tiny compared with tracked content. This cap
/// bounds both the enclosing JSON/legacy-bincode file and bincode's declared
/// collection allocations while still allowing very large working sets.
const MAX_INDEX_FILE_SIZE: u64 = 256 * 1024 * 1024;

/// Repository errors.
#[derive(Debug, Error)]
pub enum RepoError {
    #[error("Not a Dits repository (or any parent): {0}")]
    NotARepository(PathBuf),

    #[error("Repository already exists: {0}")]
    AlreadyExists(PathBuf),

    #[error("Nothing to commit")]
    NothingToCommit,

    #[error("File not found: {0}")]
    FileNotFound(String),

    #[error("File is ignored: {0}")]
    FileIgnored(String),

    #[error("Invalid repository path '{path}': {reason}")]
    InvalidPath { path: String, reason: String },

    #[error("IO error: {0}")]
    Io(#[from] io::Error),

    #[error("Object error: {0}")]
    Object(#[from] super::objects::ObjectError),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Configuration error: {0}")]
    Config(#[from] crate::config::ConfigError),

    #[error("Index error: {0}")]
    IndexError(String),

    #[error("Invalid hash: {0}")]
    InvalidHash(#[from] hex::FromHexError),

    #[error("Git engine error: {0}")]
    GitEngine(#[from] super::git_engine::GitEngineError),

    #[error(
        "Repository encryption is disabled in this alpha because it does not yet cover every \
         storage engine and metadata path. No repository data was read or written."
    )]
    EncryptionUnsupported,

    #[error(
        "Source file '{path}' changed during ingest (expected size {expected_size}, mtime \
         {expected_mtime}; observed size {actual_size}, mtime {actual_mtime}). Re-run the add \
         after the writer finishes."
    )]
    SourceMutated {
        path:           String,
        expected_size:  u64,
        expected_mtime: i64,
        actual_size:    u64,
        actual_mtime:   i64,
    },

    #[error("Streaming ingest failed for '{path}': {message}")]
    StreamingIngest { path: String, message: String },

    #[error("'{path}' cannot be restored exactly: {reason}")]
    Unrestorable { path: String, reason: String },

    #[error("{}", ConflictList(.0))]
    WouldOverwrite(Vec<OverwriteConflict>),

    #[error(
        "{0}\nThe working tree is partly updated. Resolve any pending recovery first and run the \
         same command again to continue."
    )]
    TransitionInterrupted(Box<RepoError>),

    #[error("the working tree at {} is not usable: {reason}", .path.display())]
    BrokenWorktree { path: PathBuf, reason: String },

    #[error("there are no commits yet")]
    NoCommits,

    #[error("'{0}' does not name a commit")]
    UnknownRevision(String),

    #[error("'{0}' is not enough to tell these commits apart:{}", hashes(.1))]
    AmbiguousRevision(String, Vec<Hash>),

    #[error("a branch named '{0}' already exists")]
    BranchExists(String),

    #[error("a tag named '{0}' already exists")]
    TagExists(String),

    #[error("branch '{branch}' is in use by the working tree at {}", .path.display())]
    BranchInUse { branch: String, path: PathBuf },

    #[error(
        "branch '{0}' has commits that no other branch contains. Deleting it would leave them \
         without a name."
    )]
    NotMerged(String),

    #[error("there is no stash@{{{0}}}")]
    NoSuchStash(usize),

    #[error(
        "the stashed changes conflict with newer commits, so nothing was changed and the stash was \
         kept. Conflicting files:{}",
        listing(.0)
    )]
    StashConflicts(Vec<String>),

    #[error("the text store in .dits/objects/git cannot be used: {0}")]
    TextStoreUnavailable(String),

    #[error("commit or stash these changes first:{}", listing(.0))]
    UncommittedChanges(Vec<String>),

    #[error(
        "a {cmd} is in progress. Finish it with \"dits {cmd} --continue\" or undo it with \"dits {cmd} \
         --abort\".",
        cmd = .0.command()
    )]
    OperationInProgress(OperationKind),

    #[error("no {} is in progress", .0.command())]
    NoOperation(OperationKind),

    #[error("the saved state of an unfinished operation cannot be used: {0}")]
    BadOperation(String),

    #[error("there are no conflicts to resolve")]
    NoConflicts,

    #[error("these files still have conflicts:{}", listing(.0))]
    UnresolvedConflicts(Vec<String>),

    #[error(
        "another Dits command is changing this repository. Wait for it to finish and try again."
    )]
    Locked,
}

/// Paths on separate lines, shortened if there are many.
fn listing(paths: &[String]) -> String {
    const LISTED: usize = 10;
    let mut text: String = paths
        .iter()
        .take(LISTED)
        .map(|path| format!("\n    {path}"))
        .collect();
    if paths.len() > LISTED {
        text.push_str(&format!("\n    … and {} more", paths.len() - LISTED));
    }
    text
}

fn hashes(hashes: &[Hash]) -> String {
    hashes
        .iter()
        .map(|hash| format!("\n    {}", hash.short()))
        .collect()
}

/// Cached index with metadata for performance optimization.
#[derive(Clone)]
struct CachedIndex {
    /// The index data.
    index:       Index,
    /// Identity of the index file the data was read from.
    fingerprint: Fingerprint,
}

#[derive(Debug)]
enum IndexTextDecodeError {
    Utf8(std::str::Utf8Error),
    Json(serde_json::Error),
}

#[derive(Debug)]
struct IndexDecodeError {
    bincode: bincode::Error,
    text:    IndexTextDecodeError,
}

impl std::fmt::Display for IndexDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.text {
            IndexTextDecodeError::Utf8(error) => write!(
                f,
                "index is neither valid bincode ({}) nor UTF-8 JSON ({})",
                self.bincode, error
            ),
            IndexTextDecodeError::Json(error) => write!(
                f,
                "index is neither valid bincode ({}) nor valid JSON ({})",
                self.bincode, error
            ),
        }
    }
}

/// A Dits repository.
pub struct Repository {
    /// Working directory (where files are).
    work_dir:          PathBuf,
    /// .dits directory, shared by all working trees.
    dits_dir:          PathBuf,
    /// Where this working tree keeps its own `HEAD`, index, and unfinished
    /// operation. The same as `dits_dir` for the main working tree.
    state_dir:         PathBuf,
    /// Object store (for binary/chunked files).
    objects:           ObjectStore,
    /// Reference store.
    refs:              RefStore,
    /// Ignore pattern matcher.
    ignore:            IgnoreMatcher,
    /// Repository configuration.
    config:            Config,
    /// Git text engine for text files (Phase 3.6), or why it is unavailable.
    git_engine:        Result<GitTextEngine, String>,
    /// File classifier for storage strategy selection (Phase 3.6).
    file_classifier:   FileClassifier,
    /// Cached index for performance (Phase 6 optimization).
    index_cache:       Mutex<Option<CachedIndex>>,
    /// Exclusive access for operations that change the repository.
    lock_slot:         Arc<LockSlot>,
    /// Tracked files that belong in the working tree, if restricted.
    pub(super) sparse: Option<SparseSelection>,
}

impl Repository {
    /// Initialize a new repository.
    pub fn init(path: &Path) -> Result<Self, RepoError> {
        let work_dir = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let dits_dir = work_dir.join(".dits");

        if dits_dir.exists() {
            return Err(RepoError::AlreadyExists(work_dir));
        }

        // Create .dits directory structure
        fs::create_dir_all(&dits_dir)?;

        let objects = ObjectStore::new(&dits_dir);
        objects.init()?;

        let refs = RefStore::new(&dits_dir);
        refs.init()?;

        // Create empty index
        replace_file(&dits_dir, &dits_dir.join("index"), Index::new().to_json().as_bytes())?;

        // Initialize ignore matcher
        let ignore = IgnoreMatcher::new(&work_dir);

        // Load config (or default)
        let config = Self::load_config(&dits_dir)?;

        // Phase 3.6: Initialize Git text engine
        let git_engine = GitTextEngine::init(&dits_dir)?;

        // Phase 3.6: Initialize file classifier
        let file_classifier = FileClassifier::new();

        Ok(Self {
            work_dir,
            state_dir: dits_dir.clone(),
            dits_dir,
            objects,
            refs,
            ignore,
            config,
            git_engine: Ok(git_engine),
            file_classifier,
            index_cache: Mutex::new(None),
            lock_slot: Arc::default(),
            sparse: None,
        })
    }

    /// Open an existing repository.
    pub fn open(path: &Path) -> Result<Self, RepoError> {
        Self::open_internal(path, true)
    }

    /// Open a repository without creating a missing embedded Git store.
    ///
    /// Integrity reports and fail-closed commands use this path so a diagnostic
    /// or rejected operation cannot mutate an older repository merely by
    /// opening it.
    pub fn open_read_only(path: &Path) -> Result<Self, RepoError> {
        Self::open_internal(path, false)
    }

    fn open_internal(path: &Path, initialize_missing_git: bool) -> Result<Self, RepoError> {
        let work_dir = Self::find_repo_root(path)?;
        let (dits_dir, state_dir) = Self::metadata_directories(&work_dir)?;

        // Fail before loading configuration or initializing storage for
        // repositories created with the early encryption experiment. That
        // implementation did not cover embedded Git blobs or all metadata,
        // and silently opening without a key could write plaintext into a
        // repository the user believed was protected.
        let keystore = KeyStore::new(&dits_dir);
        if keystore.exists() {
            return Err(RepoError::EncryptionUnsupported);
        }

        // Initialize ignore matcher
        let ignore = IgnoreMatcher::new(&work_dir);

        // Repository behavior is driven only by the repository-local file.
        // Global CLI preferences are selected explicitly by their consumers;
        // inheriting chunking parameters would make object boundaries depend on
        // the machine that opened the repository.
        let config = Self::load_config(&dits_dir)?;

        // Phase 3.6: Open or initialize Git text engine. Media can be used
        // without it, so a problem is only reported once text is involved.
        let git_engine = if !initialize_missing_git {
            GitTextEngine::open_read_only(&dits_dir)
        } else if GitTextEngine::exists(&dits_dir) {
            GitTextEngine::open(&dits_dir)
        } else {
            // Initialize for existing repos that don't have it yet
            GitTextEngine::init(&dits_dir)
        }
        .map_err(|error| error.to_string());

        // Phase 3.6: Initialize file classifier
        let file_classifier = FileClassifier::new();

        let objects = ObjectStore::new(&dits_dir);

        Ok(Self {
            work_dir: work_dir.clone(),
            objects,
            refs: RefStore::for_worktree(&dits_dir, &state_dir),
            ignore,
            config,
            git_engine,
            file_classifier,
            index_cache: Mutex::new(None),
            lock_slot: Arc::default(),
            sparse: SparseSelection::load(&state_dir)?,
            dits_dir,
            state_dir,
        })
    }

    /// Nested checkout during a linked-tree operation must keep the
    /// repository-wide guard already held by the registering handle.
    pub(super) fn linked_while_locked(&self, path: &Path) -> Result<Self, RepoError> {
        let mut linked = Self::open_read_only(path)?;
        if linked.dits_dir() != self.dits_dir() {
            return Err(RepoError::BrokenWorktree {
                path:   path.to_path_buf(),
                reason: "linked to another repository".into(),
            });
        }
        linked.lock_slot = Arc::clone(&self.lock_slot);
        Ok(linked)
    }

    /// Locate the shared metadata and this working tree's own state.
    ///
    /// In a linked working tree `.dits` is a file naming its state directory,
    /// `<repository>/.dits/worktrees/<name>`. That directory must name the
    /// working tree in turn. Otherwise a copied or crafted `.dits` file could
    /// make commands operate on an unrelated repository.
    fn metadata_directories(work_dir: &Path) -> Result<(PathBuf, PathBuf), RepoError> {
        let marker = work_dir.join(".dits");
        if marker.symlink_metadata()?.is_symlink() {
            return Err(RepoError::BrokenWorktree {
                path:   work_dir.to_path_buf(),
                reason: "the .dits marker is a symbolic link".into(),
            });
        }
        if marker.is_dir() {
            return Ok((marker.clone(), marker));
        }
        let broken = |reason: &str| RepoError::BrokenWorktree {
            path:   work_dir.to_path_buf(),
            reason: reason.to_string(),
        };
        let link = super::linked::read_pointer(&marker)?;
        let state_dir = link
            .trim()
            .strip_prefix("gitdir:")
            .map(|path| work_dir.join(path.trim()))
            .ok_or_else(|| broken("its .dits file does not name a repository"))?
            .canonicalize()
            .map_err(|_| broken("the repository it belongs to is missing"))?;
        let dits_dir = state_dir
            .parent()
            .filter(|parent| parent.file_name().is_some_and(|name| name == "worktrees"))
            .and_then(Path::parent)
            .filter(|dits_dir| dits_dir.join("objects").is_dir())
            .ok_or_else(|| broken("its .dits file does not point into a repository"))?
            .to_path_buf();
        let registered = super::linked::read_pointer(&state_dir.join("gitdir"))
            .ok()
            .and_then(|back| PathBuf::from(back.trim()).canonicalize().ok());
        if registered != marker.canonicalize().ok() {
            return Err(broken("the repository knows this working tree under another path"));
        }
        Ok((dits_dir, state_dir))
    }

    /// Load the repository-local configuration, or defaults when no file
    /// exists. Malformed configuration is an error rather than a reason to
    /// silently change chunking behavior.
    fn load_config(dits_dir: &Path) -> Result<Config, RepoError> {
        Ok(Config::load(&dits_dir.join("config.toml"))?)
    }

    /// Find the repository root by searching up from the given path.
    fn find_repo_root(path: &Path) -> Result<PathBuf, RepoError> {
        let mut current = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());

        loop {
            if current.join(".dits").exists() {
                return Ok(current);
            }

            match current.parent() {
                Some(parent) => current = parent.to_path_buf(),
                None => return Err(RepoError::NotARepository(path.to_path_buf())),
            }
        }
    }

    /// Take exclusive access for an operation that changes the repository.
    ///
    /// Commands that read state, decide, and write it back hold the returned
    /// guard for the whole sequence. Nested calls on the same `Repository`
    /// share it.
    pub fn lock(&self) -> Result<Arc<RepoLock>, RepoError> {
        let guard = self.recovery_lock()?;
        self.check_updates()?;
        Ok(guard)
    }

    pub(super) fn recovery_lock(&self) -> Result<Arc<RepoLock>, RepoError> {
        self.lock_slot.acquire(&self.dits_dir)
    }

    pub(crate) fn ignore(&self) -> &IgnoreMatcher {
        &self.ignore
    }

    pub(crate) fn file_classifier(&self) -> &FileClassifier {
        &self.file_classifier
    }

    pub(crate) fn chunker_config(&self) -> Result<ChunkerConfig, RepoError> {
        Ok(self.config.chunking.to_chunker_config()?)
    }

    /// Get the working directory path.
    pub fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    /// Get the .dits directory path.
    pub fn dits_dir(&self) -> &Path {
        &self.dits_dir
    }

    /// Directory holding this working tree's `HEAD`, index, and unfinished
    /// operation. Everything shared between working trees is in
    /// [`Repository::dits_dir`].
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Whether a sparse checkout leaves `path` out of the working tree.
    pub(crate) fn is_sparse_excluded(&self, path: &str) -> bool {
        self.sparse
            .as_ref()
            .is_some_and(|selection| !selection.includes(path))
    }

    /// Get the repository root (same as work_dir).
    pub fn root(&self) -> &Path {
        &self.work_dir
    }

    /// Get a reference to the object store.
    pub fn objects(&self) -> &ObjectStore {
        &self.objects
    }

    /// Get a reference to the ref store.
    pub fn refs(&self) -> &RefStore {
        &self.refs
    }

    // ========== Public API for VFS/Mount ==========

    /// Get the current HEAD commit hash.
    pub fn head(&self) -> Result<Option<Hash>, RepoError> {
        Ok(self.refs.resolve_head()?)
    }

    /// Load a commit by hash.
    pub fn load_commit(&self, hash: &Hash) -> Result<Commit, RepoError> {
        Ok(self.objects.load_commit(hash)?)
    }

    /// Load a manifest by hash.
    pub fn load_manifest(&self, hash: &Hash) -> Result<Manifest, RepoError> {
        Ok(self.objects.load_manifest(hash)?)
    }

    /// Consume self and return the ObjectStore for use in VFS.
    pub fn into_object_store(self) -> ObjectStore {
        self.objects
    }

    // ========== Index Operations ==========

    /// Load the index, reusing the in-memory copy while the file is unchanged.
    ///
    /// Supports the current JSON representation and legacy bincode indexes. A
    /// missing or damaged index is rebuilt from `HEAD`. Starting from an empty
    /// one instead would make the next commit delete every tracked file.
    ///
    /// The index stores what is staged relative to one commit. If `HEAD` has
    /// moved since, for example by a soft reset or because a command was killed
    /// between its last two steps, the staged state is derived again.
    pub fn load_index(&self) -> Result<Index, RepoError> {
        let index = self.load_recorded_index()?;
        if index.base_commit == self.refs.resolve_head()? {
            return Ok(index);
        }
        self.index_on_head(index)
    }

    /// Express an index relative to the current commit.
    fn index_on_head(&self, index: Index) -> Result<Index, RepoError> {
        let base_commit = self.refs.resolve_head()?;
        Ok(relative_to(Index { base_commit, ..index }, &self.head_tree()?))
    }

    fn load_recorded_index(&self) -> Result<Index, RepoError> {
        let index_path = self.state_dir.join("index");
        let metadata = match fs::metadata(&index_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return self.index_from_head();
            },
            Err(error) => return Err(error.into()),
        };

        let fingerprint = Fingerprint::of(&metadata);
        if let Ok(cache) = self.index_cache.lock() {
            if let Some(cached) = cache
                .as_ref()
                .filter(|cached| cached.fingerprint == fingerprint)
            {
                return Ok(cached.index.clone());
            }
        }

        let index = match Self::decode_index_bytes(&Self::read_index_bytes(&index_path)?) {
            Ok(index) => index,
            Err(error) => {
                let backup_path = set_aside(&self.dits_dir, &index_path, "index")?;
                eprintln!(
                    "Warning: the index is damaged ({error}). It was moved to {} and rebuilt from \
                     HEAD; staged changes need to be added again.",
                    backup_path.display()
                );
                return self.index_from_head();
            },
        };
        Self::validate_index_paths(&index)?;

        if let Ok(mut cache) = self.index_cache.lock() {
            *cache = Some(CachedIndex { index: index.clone(), fingerprint });
        }
        Ok(index)
    }

    fn index_from_head(&self) -> Result<Index, RepoError> {
        let head = self.refs.resolve_head()?;
        Ok(Self::index_for(&self.head_tree()?, head))
    }

    /// Load the index without repairing, renaming, or caching it.
    ///
    /// Read-only diagnostics use this path because `load_index` intentionally
    /// recovers from malformed data by moving the index aside. A command that
    /// promises not to change repository metadata must instead surface the
    /// corruption as an error and leave the original bytes in place.
    pub fn load_index_read_only(&self) -> Result<Index, RepoError> {
        match Self::read_index(&self.state_dir.join("index"))? {
            Some(index) if index.base_commit == self.refs.resolve_head()? => Ok(index),
            Some(index) => self.index_on_head(index),
            None => self.index_from_head(),
        }
    }

    /// Read an index file as it is. `None` if it does not exist.
    pub(crate) fn read_index(index_path: &Path) -> Result<Option<Index>, RepoError> {
        if !index_path.exists() {
            return Ok(None);
        }
        let data = Self::read_index_bytes(index_path)?;
        let index = Self::decode_index_bytes(&data)
            .map_err(|error| RepoError::IndexError(error.to_string()))?;
        Self::validate_index_paths(&index)?;
        Ok(Some(index))
    }

    /// Publish a new index. Readers see either the old or the new one.
    pub fn save_index(&self, index: &Index) -> Result<(), RepoError> {
        Self::validate_index_paths(index)?;
        let index_path = self.state_dir.join("index");
        let json = index.to_json();
        if json.len() as u64 > MAX_INDEX_FILE_SIZE {
            return Err(RepoError::IndexError(format!(
                "index is {} bytes; maximum supported size is {} bytes",
                json.len(),
                MAX_INDEX_FILE_SIZE
            )));
        }
        // The index must not outlive the objects it names.
        self.objects.flush()?;
        replace_file(&self.dits_dir, &index_path, json.as_bytes())?;

        if let Ok(mut cache) = self.index_cache.lock() {
            *cache = Some(CachedIndex {
                index:       index.clone(),
                fingerprint: Fingerprint::of(&fs::metadata(&index_path)?),
            });
        }
        Ok(())
    }

    fn read_index_bytes(index_path: &Path) -> Result<Vec<u8>, RepoError> {
        let file_size = index_path.metadata()?.len();
        if file_size > MAX_INDEX_FILE_SIZE {
            return Err(RepoError::IndexError(format!(
                "index is {file_size} bytes; maximum supported size is {MAX_INDEX_FILE_SIZE} bytes"
            )));
        }

        let data = fs::read(index_path)?;
        if data.len() as u64 > MAX_INDEX_FILE_SIZE {
            return Err(RepoError::IndexError(format!(
                "index grew beyond the maximum supported size of {MAX_INDEX_FILE_SIZE} bytes \
                 while being read"
            )));
        }
        Ok(data)
    }

    fn index_bytes_look_like_json(data: &[u8]) -> bool {
        data.iter()
            .copied()
            .find(|byte| !byte.is_ascii_whitespace())
            .is_some_and(|byte| matches!(byte, b'{' | b'['))
    }

    fn decode_json_index(data: &[u8]) -> Result<Index, IndexTextDecodeError> {
        let json = std::str::from_utf8(data).map_err(IndexTextDecodeError::Utf8)?;
        Index::from_json(json).map_err(IndexTextDecodeError::Json)
    }

    fn decode_bincode_index(data: &[u8]) -> Result<Index, bincode::Error> {
        crate::util::deserialize_bincode_with_limit::<Index>(data, MAX_INDEX_FILE_SIZE)
    }

    fn decode_index_bytes(data: &[u8]) -> Result<Index, IndexDecodeError> {
        if Self::index_bytes_look_like_json(data) {
            let text = match Self::decode_json_index(data) {
                Ok(index) => return Ok(index),
                Err(error) => error,
            };
            let bincode = match Self::decode_bincode_index(data) {
                Ok(index) => return Ok(index),
                Err(error) => error,
            };
            Err(IndexDecodeError { bincode, text })
        } else {
            let bincode = match Self::decode_bincode_index(data) {
                Ok(index) => return Ok(index),
                Err(error) => error,
            };
            let text = match Self::decode_json_index(data) {
                Ok(index) => return Ok(index),
                Err(error) => error,
            };
            Err(IndexDecodeError { bincode, text })
        }
    }

    fn validate_index_paths(index: &Index) -> Result<(), RepoError> {
        for (path, entry) in &index.entries {
            crate::util::validate_repo_relative_path(path)
                .map_err(|reason| RepoError::InvalidPath { path: path.clone(), reason })?;
            if path != &entry.path {
                return Err(RepoError::IndexError(format!(
                    "index key '{}' does not match embedded path '{}'",
                    path, entry.path
                )));
            }
        }
        Ok(())
    }

    // ========== Commit Operations ==========

    /// Create a commit from staged changes.
    ///
    /// After a merge, cherry-pick, or rebase stopped at a conflict, this
    /// records its result: with both parents for a merge, and with the original
    /// author for a repeated commit.
    pub fn commit(&self, message: &str) -> Result<Commit, RepoError> {
        let _lock = self.lock()?;
        let index = self.load_index()?;
        let operation = self.commit_context()?;
        // A merge is worth recording even if it kept our version of everything.
        let merging = operation
            .as_ref()
            .filter(|operation| operation.kind == OperationKind::Merge)
            .and_then(|operation| operation.applying);
        if merging.is_none()
            && index
                .entries
                .values()
                .all(|entry| entry.status == FileStatus::Unchanged)
        {
            return Err(RepoError::NothingToCommit);
        }

        // A commit is a promise that its files can come back. Check it while
        // the originals are still in the working tree.
        for entry in index.entries.values() {
            if !matches!(entry.status, FileStatus::Unchanged | FileStatus::Deleted) {
                self.materialize(&entry.to_manifest_entry(), &mut super::VerifyOnly)?;
            }
        }
        let manifest = staged_tree(&index);
        let manifest_hash = self.objects.store_manifest(&manifest)?;

        let parent = self.refs.resolve_head()?;
        let unchanged = match parent {
            Some(parent) => self.objects.load_commit(&parent)?.manifest == manifest_hash,
            None => false,
        };
        if unchanged && merging.is_none() {
            self.save_index(&Self::index_for(&manifest, parent))?;
            return Err(RepoError::NothingToCommit);
        }

        let author = Author::from_env();
        let repeated = operation.as_ref().and_then(|operation| operation.applying);
        let commit =
            match (parent, merging, repeated) {
                (Some(ours), Some(theirs), _) => {
                    Commit::new_merge(ours, vec![theirs], manifest_hash, message, author)
                },
                (Some(parent), None, Some(original)) => self
                    .objects
                    .load_commit(&original)?
                    .reapplied(parent, manifest_hash, message, author),
                _ => Commit::new(parent, manifest_hash, message, author),
            };
        self.objects.store_commit(&commit)?;
        let kind = match (parent, merging) {
            (None, _) => "commit (initial)",
            (_, Some(_)) => "commit (merge)",
            _ => "commit",
        };
        let summary = message.lines().next().unwrap_or("");
        self.move_head(&commit.hash, &format!("{kind}: {summary}"))?;
        self.save_index(&Self::index_for(&manifest, Some(commit.hash)))?;
        self.end_step()?;
        Ok(commit)
    }

    /// The tree that a commit would record now.
    pub fn staged(&self) -> Result<Manifest, RepoError> {
        Ok(staged_tree(&self.load_index_read_only()?))
    }

    /// The index of a working tree with no staged changes.
    pub(crate) fn index_for(tree: &Manifest, base_commit: Option<Hash>) -> Index {
        Index {
            entries: tree
                .iter()
                .map(|(path, entry)| (path.clone(), IndexEntry::from_manifest_entry(entry)))
                .collect(),
            base_commit,
        }
    }

    // ========== Checkout Operations ==========

    /// Check out a commit, detaching `HEAD`.
    ///
    /// Refuses to overwrite uncommitted work; see [`OverwritePolicy`].
    pub fn checkout(&self, hash: &Hash) -> Result<CheckoutResult, RepoError> {
        self.checkout_with(hash, OverwritePolicy::Preserve)
    }

    /// Check out a commit, detaching `HEAD`, with an explicit policy for local
    /// changes.
    pub fn checkout_with(
        &self,
        hash: &Hash,
        policy: OverwritePolicy,
    ) -> Result<CheckoutResult, RepoError> {
        let _lock = self.lock()?;
        self.ensure_no_operation()?;
        let result = self.move_worktree_to(hash, policy)?;
        self.detach_head(hash, &format!("checkout: moving to {}", hash.short()))?;
        Ok(result)
    }

    /// Check out a branch.
    pub fn checkout_branch(&self, branch: &str) -> Result<CheckoutResult, RepoError> {
        self.checkout_branch_with(branch, OverwritePolicy::Preserve)
    }

    /// Check out a branch with an explicit policy for local changes.
    pub fn checkout_branch_with(
        &self,
        branch: &str,
        policy: OverwritePolicy,
    ) -> Result<CheckoutResult, RepoError> {
        let _lock = self.lock()?;
        self.ensure_no_operation()?;
        self.ensure_branch_is_free(branch)?;
        // Before the first commit the current branch has no commit yet.
        if self.refs.current_branch()?.as_deref() == Some(branch) && self.head()?.is_none() {
            return Ok(CheckoutResult::default());
        }
        let hash = self
            .refs
            .get_branch(branch)?
            .ok_or_else(|| RepoError::UnknownRevision(branch.to_string()))?;
        let result = self.move_worktree_to(&hash, policy)?;
        self.attach_head(branch, &format!("checkout: moving to {branch}"))?;
        Ok(result)
    }

    /// Bring the working tree back to the current commit. `HEAD` does not move,
    /// and with [`OverwritePolicy::Preserve`] only missing files return.
    pub fn checkout_head(&self, policy: OverwritePolicy) -> Result<CheckoutResult, RepoError> {
        let _lock = self.lock()?;
        self.ensure_no_operation()?;
        let head = self.head()?.ok_or(RepoError::NoCommits)?;
        self.move_worktree_to(&head, policy)
    }

    /// Update the working tree and index to a commit without moving `HEAD`.
    pub fn move_worktree_to(
        &self,
        hash: &Hash,
        policy: OverwritePolicy,
    ) -> Result<CheckoutResult, RepoError> {
        let target = self.manifest_of(hash)?;
        self.transition(&Transition {
            from:    &self.head_tree()?,
            to:      &target,
            head:    (Some(*hash), &target),
            discard: policy.into(),
            inspect: &BTreeSet::new(),
        })
    }

    // ========== Branch Operations ==========

    /// Get current branch name (None if detached HEAD).
    pub fn current_branch(&self) -> Result<Option<String>, RepoError> {
        Ok(self.refs.current_branch()?)
    }

    // ========== Accessor Methods for Extensions ==========

    /// Get reference to the Git engine (for extensions like sparse checkout).
    pub fn git_engine(&self) -> Option<&GitTextEngine> {
        self.git_engine.as_ref().ok()
    }

    /// The store for text files, or the reason why it cannot be used.
    pub(crate) fn text_engine(&self) -> Result<&GitTextEngine, RepoError> {
        self.git_engine
            .as_ref()
            .map_err(|reason| RepoError::TextStoreUnavailable(reason.clone()))
    }

    /// Resolve a canonical manifest/index path beneath the working tree.
    /// Existing symlink ancestors are rejected to keep reads and writes inside
    /// the repository.
    pub fn resolve_worktree_path(&self, path: &str) -> Result<PathBuf, RepoError> {
        crate::util::safe_join_repo_path(&self.work_dir, path).map_err(|error| {
            RepoError::InvalidPath { path: path.to_string(), reason: error.to_string() }
        })
    }

    /// List all branches.
    pub fn list_branches(&self) -> Result<Vec<String>, RepoError> {
        Ok(self.refs.list_branches()?)
    }

    /// Create a new branch at HEAD.
    pub fn create_branch(&self, name: &str) -> Result<(), RepoError> {
        let head = self.refs.resolve_head()?.ok_or(RepoError::NoCommits)?;
        self.create_branch_at(name, &head)
    }

    /// Create a new branch at `commit`. An existing branch is never moved.
    pub fn create_branch_at(&self, name: &str, commit: &Hash) -> Result<(), RepoError> {
        validate_new_ref_name(name)?;
        let _lock = self.lock()?;
        if self.branch_exists(name)? {
            return Err(RepoError::BranchExists(name.to_string()));
        }
        self.move_branch(name, commit, &format!("branch: created at {}", commit.short()))
    }

    /// Name a commit. An existing tag is never moved.
    pub fn create_tag(&self, name: &str, commit: &Hash) -> Result<(), RepoError> {
        validate_new_ref_name(name)?;
        let _lock = self.lock()?;
        if self.refs.get_tag(name)?.is_some() {
            return Err(RepoError::TagExists(name.to_string()));
        }
        Ok(self.refs.set_tag(name, commit)?)
    }

    /// Delete a branch whose commits are all contained in another branch or in
    /// `HEAD`. Returns whether it existed.
    pub fn delete_merged_branch(&self, name: &str) -> Result<bool, RepoError> {
        let _lock = self.lock()?;
        let Some(tip) = self.refs.get_branch(name)? else {
            return Ok(false);
        };
        let mut others: Vec<Hash> = self.head()?.into_iter().collect();
        for branch in self.refs.list_branches()? {
            if branch != name {
                others.extend(self.refs.get_branch(&branch)?);
            }
        }
        if self.is_contained(&tip, &others)? {
            self.delete_branch(name)
        } else {
            Err(RepoError::NotMerged(name.to_string()))
        }
    }

    /// Whether a branch or tag contains `commit`, so that it cannot get lost.
    pub fn is_named(&self, commit: &Hash) -> Result<bool, RepoError> {
        let mut names = Vec::new();
        for branch in self.refs.list_branches()? {
            names.extend(self.refs.get_branch(&branch)?);
        }
        for tag in self.refs.list_tags()? {
            names.extend(self.refs.get_tag(&tag)?);
        }
        self.is_contained(commit, &names)
    }

    /// Whether `commit` is one of `tips` or an ancestor of one.
    fn is_contained(&self, commit: &Hash, tips: &[Hash]) -> Result<bool, RepoError> {
        for ancestor in self.history(tips)? {
            if ancestor?.hash == *commit {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Make an existing branch point somewhere else, and return where it
    /// pointed. A branch that is checked out has to be moved with a reset
    /// instead.
    pub fn redirect_branch(&self, name: &str, commit: &Hash) -> Result<Hash, RepoError> {
        let _lock = self.lock()?;
        let previous = self
            .refs
            .get_branch(name)?
            .ok_or_else(|| RepoError::UnknownRevision(name.to_string()))?;
        if let Some(path) = self.branch_user(name)? {
            return Err(RepoError::BranchInUse { branch: name.to_string(), path });
        }
        self.move_branch(name, commit, &format!("branch: moved to {}", commit.short()))?;
        Ok(previous)
    }

    /// Delete a branch even if that leaves its commits without a name. Returns
    /// whether it existed.
    pub fn delete_branch(&self, name: &str) -> Result<bool, RepoError> {
        let _lock = self.lock()?;
        if let Some(path) = self.branch_user(name)? {
            return Err(RepoError::BranchInUse { branch: name.to_string(), path });
        }
        Ok(self.refs.delete_branch(name)?)
    }

    /// The working tree that has `name` as its current branch.
    pub fn branch_user(&self, name: &str) -> Result<Option<PathBuf>, RepoError> {
        for (path, state_dir) in self.working_trees()? {
            let refs = RefStore::for_worktree(&self.dits_dir, &state_dir);
            // A damaged linked working tree must not block the others.
            if refs
                .current_branch()
                .is_ok_and(|branch| branch.as_deref() == Some(name))
            {
                return Ok(Some(path));
            }
        }
        Ok(None)
    }

    /// Two working trees on one branch would each undo the other's commits.
    fn ensure_branch_is_free(&self, name: &str) -> Result<(), RepoError> {
        match self.branch_user(name)? {
            Some(path) if path != self.work_dir => {
                Err(RepoError::BranchInUse { branch: name.to_string(), path })
            },
            _ => Ok(()),
        }
    }

    /// All working trees of this repository with the directory that holds their
    /// state, the main one first.
    pub fn working_trees(&self) -> Result<Vec<(PathBuf, PathBuf)>, RepoError> {
        let main = self
            .dits_dir
            .parent()
            .expect(".dits lies in the main working tree")
            .to_path_buf();
        let mut trees = vec![(main, self.dits_dir.clone())];
        let folder = self.dits_dir.join("worktrees");
        match folder.symlink_metadata() {
            Ok(metadata) if !metadata.is_dir() => {
                return Err(RepoError::BrokenWorktree {
                    path:   folder,
                    reason: "invalid worktrees directory".into(),
                })
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(trees),
            Err(e) => return Err(e.into()),
            _ => {},
        }
        let linked = match fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(trees),
            Err(error) => return Err(error.into()),
        };
        for entry in linked {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let state_dir = entry.path();
            if let Ok(marker) = super::linked::read_pointer(&state_dir.join("gitdir")) {
                let path = Path::new(marker.trim())
                    .parent()
                    .unwrap_or(Path::new(""))
                    .to_path_buf();
                trees.push((path, state_dir));
            }
        }
        trees[1..].sort();
        Ok(trees)
    }

    /// Check if a branch exists.
    pub fn branch_exists(&self, name: &str) -> Result<bool, RepoError> {
        Ok(self.refs.get_branch(name)?.is_some())
    }

    // ========== Stats ==========

    /// Get repository statistics.
    pub fn stats(&self) -> Result<RepoStats, RepoError> {
        let (chunks, manifests, commits) = self.objects.count_objects()?;
        let storage_size = self.objects.total_size()?;

        Ok(RepoStats {
            chunk_count:    chunks,
            manifest_count: manifests,
            commit_count:   commits,
            storage_bytes:  storage_size,
        })
    }

    // ========== Phase 4: Advanced Stats ==========

    /// Get detailed file stats for all files in a commit.
    pub fn file_stats_for_commit(&self, commit_hash: &Hash) -> Result<Vec<FileStats>, RepoError> {
        let commit = self.objects.load_commit(commit_hash)?;
        let manifest = self.objects.load_manifest(&commit.manifest)?;

        let mut result = Vec::new();

        for (path, entry) in manifest.iter() {
            let chunk_hashes: Vec<Hash> = entry.chunks.iter().map(|c| c.hash).collect();

            result.push(FileStats {
                path: path.clone(),
                manifest_hash: commit.manifest,
                content_hash: entry.content_hash,
                file_size: entry.size,
                chunk_count: entry.chunks.len(),
                chunk_hashes,
                is_mp4: entry.mp4_metadata.is_some(),
            });
        }

        Ok(result)
    }

    /// Compute comprehensive repo stats for a commit including deduplication
    /// metrics.
    pub fn compute_repo_dedup_stats(
        &self,
        commit_hash: &Hash,
    ) -> Result<RepoDedupStats, RepoError> {
        let commit = self.objects.load_commit(commit_hash)?;
        let manifest = self.objects.load_manifest(&commit.manifest)?;

        let mut logical_size: u64 = 0;
        let mut unique_chunks: std::collections::HashSet<Hash> = std::collections::HashSet::new();
        let mut file_count = 0;

        for (_path, entry) in manifest.iter() {
            logical_size += entry.size;
            file_count += 1;
            for chunk_ref in &entry.chunks {
                unique_chunks.insert(chunk_ref.hash);
            }
        }

        // Calculate physical size by summing unique chunk sizes
        let mut physical_size: u64 = 0;
        for chunk_hash in &unique_chunks {
            match self.objects.chunk_size(chunk_hash) {
                Ok(size) => physical_size += size,
                Err(_) => {
                    // Chunk might not exist yet (during add), skip
                },
            }
        }

        let saved_bytes = logical_size.saturating_sub(physical_size);
        let dedup_ratio = if logical_size > 0 {
            physical_size as f64 / logical_size as f64
        } else {
            1.0
        };
        // Use saturating_sub to avoid underflow panic if physical > logical
        // (shouldn't happen but be safe)
        let savings_percentage = if logical_size > 0 {
            (saved_bytes as f64 / logical_size as f64) * 100.0
        } else {
            0.0
        };

        Ok(RepoDedupStats {
            commit_hash: *commit_hash,
            file_count,
            logical_size,
            unique_chunk_count: unique_chunks.len(),
            physical_size,
            saved_bytes,
            dedup_ratio,
            savings_percentage,
        })
    }

    /// Compute dedup stats for a specific file in a commit.
    pub fn compute_file_dedup_stats(
        &self,
        commit_hash: &Hash,
        target_path: &str,
    ) -> Result<FileDedupStats, RepoError> {
        let commit = self.objects.load_commit(commit_hash)?;
        let manifest = self.objects.load_manifest(&commit.manifest)?;

        // Build a map of chunk -> usage count across all files
        let mut all_chunk_counts: std::collections::HashMap<Hash, u64> =
            std::collections::HashMap::new();
        for (_path, entry) in manifest.iter() {
            for chunk_ref in &entry.chunks {
                *all_chunk_counts.entry(chunk_ref.hash).or_insert(0) += 1;
            }
        }

        // Find the target file
        let target_entry = manifest
            .get(target_path)
            .ok_or_else(|| RepoError::FileNotFound(target_path.to_string()))?;

        let chunk_count = target_entry.chunks.len();
        let mut shared_chunk_count = 0usize;
        let mut unique_chunk_count = 0usize;
        let mut estimated_unique_bytes: u64 = 0;
        let mut chunk_hashes = Vec::new();

        for chunk_ref in &target_entry.chunks {
            chunk_hashes.push(chunk_ref.hash);
            if let Some(count) = all_chunk_counts.get(&chunk_ref.hash) {
                if *count > 1 {
                    shared_chunk_count += 1;
                } else {
                    unique_chunk_count += 1;
                    // Add to unique bytes estimate
                    if let Ok(size) = self.objects.chunk_size(&chunk_ref.hash) {
                        estimated_unique_bytes += size;
                    }
                }
            }
        }

        Ok(FileDedupStats {
            path: target_path.to_string(),
            manifest_hash: commit.manifest,
            content_hash: target_entry.content_hash,
            logical_size: target_entry.size,
            chunk_count,
            shared_chunk_count,
            unique_chunk_count,
            estimated_unique_bytes,
            chunk_hashes,
            is_mp4: target_entry.mp4_metadata.is_some(),
        })
    }

    /// List all files in the current HEAD commit.
    pub fn list_files(&self) -> Result<Vec<String>, RepoError> {
        let head = self.refs.resolve_head()?;
        match head {
            Some(hash) => {
                let commit = self.objects.load_commit(&hash)?;
                let manifest = self.objects.load_manifest(&commit.manifest)?;
                Ok(manifest.iter().map(|(path, _)| path.clone()).collect())
            },
            None => Ok(Vec::new()),
        }
    }
}

/// A file that could not be added.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddFailure {
    /// Path relative to the repository. Characters that are not valid Unicode
    /// are replaced.
    pub path:   String,
    /// Why the file was skipped.
    pub reason: String,
}

/// Result of an add operation.
#[derive(Debug, Default)]
pub struct AddResult {
    pub files_staged:     usize,
    pub recipe_files:     usize,
    pub recipe_bytes:     u64,
    /// Tracked files whose deletion was staged.
    pub files_deleted:    usize,
    /// Newly staged files removed from the index after disappearing before a
    /// commit.
    pub files_unstaged:   usize,
    pub files_ignored:    usize,
    /// Symbolic links encountered during a directory add. Symlink versioning is
    /// not supported yet, so these are skipped — but reported so it is
    /// never silent.
    pub symlinks_skipped: usize,
    pub new_chunks:       usize,
    pub new_bytes:        u64,
    pub dedup_chunks:     usize,
    pub dedup_bytes:      u64,
    /// Files below an added directory that were skipped because they could not
    /// be read or recorded. Everything else was staged.
    pub failures:         Vec<AddFailure>,
}

impl AddResult {
    /// Add the counts of another result.
    pub fn include(&mut self, other: &Self) {
        self.files_staged += other.files_staged;
        self.recipe_files += other.recipe_files;
        self.recipe_bytes += other.recipe_bytes;
        self.files_deleted += other.files_deleted;
        self.files_unstaged += other.files_unstaged;
        self.files_ignored += other.files_ignored;
        self.symlinks_skipped += other.symlinks_skipped;
        self.new_chunks += other.new_chunks;
        self.new_bytes += other.new_bytes;
        self.dedup_chunks += other.dedup_chunks;
        self.dedup_bytes += other.dedup_bytes;
        self.failures.extend(other.failures.iter().cloned());
    }

    /// Calculate dedup ratio.
    pub fn dedup_ratio(&self) -> f64 {
        let total = self.new_bytes + self.dedup_bytes;
        if total == 0 {
            1.0
        } else {
            total as f64 / self.new_bytes as f64
        }
    }
}

/// Repository status.
#[derive(Debug, Default)]
pub struct Status {
    pub branch:              Option<String>,
    pub staged_new:          Vec<String>,
    pub staged_modified:     Vec<String>,
    pub staged_deleted:      Vec<String>,
    pub staged_renamed:      Vec<(String, String)>, // (old_path, new_path)
    pub staged_type_changed: Vec<String>,
    pub staged_mode_changed: Vec<String>,
    pub modified:            Vec<String>,
    pub deleted:             Vec<String>,
    pub untracked:           Vec<String>,
    pub unstaged_renamed:    Vec<(String, String)>, // (old_path, new_path)
    /// The unfinished merge, cherry-pick, or rebase, if there is one.
    pub operation:           Option<OperationKind>,
    /// Paths it could not combine and that still need a decision.
    pub conflicts:           Vec<(String, ConflictKind)>,
    /// Partial files left in the working tree by an interrupted command.
    pub leftovers:           Vec<String>,
}

impl Status {
    /// Check if there are any changes.
    pub fn is_clean(&self) -> bool {
        self.staged_new.is_empty()
            && self.staged_modified.is_empty()
            && self.staged_deleted.is_empty()
            && self.staged_renamed.is_empty()
            && self.staged_type_changed.is_empty()
            && self.staged_mode_changed.is_empty()
            && self.modified.is_empty()
            && self.deleted.is_empty()
            && self.unstaged_renamed.is_empty()
            && self.conflicts.is_empty()
    }

    /// Check if there are staged changes.
    pub fn has_staged(&self) -> bool {
        !self.staged_new.is_empty()
            || !self.staged_modified.is_empty()
            || !self.staged_deleted.is_empty()
            || !self.staged_renamed.is_empty()
            || !self.staged_type_changed.is_empty()
            || !self.staged_mode_changed.is_empty()
    }
}

/// Result of a checkout operation.
#[derive(Debug, Default)]
pub struct CheckoutResult {
    /// Files written because their content or existence differed.
    pub files_restored: usize,
    /// Total size of the files written.
    pub bytes_restored: u64,
    /// Files changed without replacing their inode.
    pub files_patched:  usize,
    /// Application bytes written to files updated in place, excluding journals.
    pub bytes_patched:  u64,
    /// Tracked files deleted because the target does not contain them.
    pub files_removed:  usize,
}

/// Repository statistics.
#[derive(Debug, Default)]
pub struct RepoStats {
    pub chunk_count:    usize,
    pub manifest_count: usize,
    pub commit_count:   usize,
    pub storage_bytes:  u64,
}

// ========== Phase 4: Advanced Stats Structures ==========

/// Statistics for a single file in a commit.
#[derive(Debug, Clone)]
pub struct FileStats {
    /// File path relative to repo root.
    pub path:          String,
    /// Hash of the manifest containing this file.
    pub manifest_hash: Hash,
    /// Content hash of the file.
    pub content_hash:  Hash,
    /// Logical file size in bytes.
    pub file_size:     u64,
    /// Number of chunks.
    pub chunk_count:   usize,
    /// List of chunk hashes.
    pub chunk_hashes:  Vec<Hash>,
    /// Whether this is an MP4 file with special handling.
    pub is_mp4:        bool,
}

/// Comprehensive repository deduplication statistics.
#[derive(Debug, Clone)]
pub struct RepoDedupStats {
    /// Commit hash these stats are for.
    pub commit_hash:        Hash,
    /// Number of files in the commit.
    pub file_count:         usize,
    /// Total logical size of all files (sum of file sizes).
    pub logical_size:       u64,
    /// Number of unique chunks.
    pub unique_chunk_count: usize,
    /// Physical storage size (sum of unique chunk sizes).
    pub physical_size:      u64,
    /// Bytes saved through deduplication.
    pub saved_bytes:        u64,
    /// Deduplication ratio (physical / logical). Lower is better.
    pub dedup_ratio:        f64,
    /// Percentage of storage saved. Higher is better.
    pub savings_percentage: f64,
}

/// Deduplication statistics for a single file.
#[derive(Debug, Clone)]
pub struct FileDedupStats {
    /// File path.
    pub path:                   String,
    /// Manifest hash.
    pub manifest_hash:          Hash,
    /// Content hash.
    pub content_hash:           Hash,
    /// Logical file size.
    pub logical_size:           u64,
    /// Total number of chunks.
    pub chunk_count:            usize,
    /// Chunks shared with other files in the repo.
    pub shared_chunk_count:     usize,
    /// Chunks unique to this file.
    pub unique_chunk_count:     usize,
    /// Estimated unique physical size (size of unique chunks).
    pub estimated_unique_bytes: u64,
    /// List of all chunk hashes for this file.
    pub chunk_hashes:           Vec<Hash>,
    /// Whether this is an MP4 file.
    pub is_mp4:                 bool,
}

impl FileDedupStats {
    /// Calculate the percentage of chunks that are shared.
    pub fn shared_percentage(&self) -> f64 {
        if self.chunk_count > 0 {
            (self.shared_chunk_count as f64 / self.chunk_count as f64) * 100.0
        } else {
            0.0
        }
    }

    /// Calculate the percentage of chunks that are unique.
    pub fn unique_percentage(&self) -> f64 {
        if self.chunk_count > 0 {
            (self.unique_chunk_count as f64 / self.chunk_count as f64) * 100.0
        } else {
            0.0
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn test_init_repository() {
        let temp = tempdir().unwrap();
        let _repo = Repository::init(temp.path()).unwrap();

        assert!(temp.path().join(".dits").exists());
        assert!(temp.path().join(".dits/objects").exists());
        assert!(temp.path().join(".dits/refs").exists());
        assert!(temp.path().join(".dits/index").exists());
    }

    #[test]
    fn test_index_decoder_dispatches_current_json_and_legacy_bincode() {
        let mut index = Index::new();
        index.base_commit = Some(Hash::ZERO);

        let json = format!(" \n{}", index.to_json());
        assert!(Repository::index_bytes_look_like_json(json.as_bytes()));
        let decoded_json = Repository::decode_index_bytes(json.as_bytes()).unwrap();
        assert_eq!(decoded_json.base_commit, Some(Hash::ZERO));

        let legacy = bincode::serialize(&index).unwrap();
        assert!(!Repository::index_bytes_look_like_json(&legacy));
        let decoded_legacy = Repository::decode_index_bytes(&legacy).unwrap();
        assert_eq!(decoded_legacy.base_commit, Some(Hash::ZERO));

        assert!(Repository::decode_index_bytes(b"{not valid JSON").is_err());
    }

    #[test]
    fn test_open_rejects_malformed_local_config_without_rewriting_it() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let config_path = repo.dits_dir().join("config.toml");
        let malformed = b"[chunking\ntarget_size = nope\n";
        fs::write(&config_path, malformed).unwrap();
        drop(repo);

        assert!(matches!(Repository::open(temp.path()), Err(RepoError::Config(_))));
        assert_eq!(fs::read(config_path).unwrap(), malformed);
    }

    #[test]
    fn test_add_and_commit() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();

        // Create a test file
        let test_file = temp.path().join("test.txt");
        fs::write(&test_file, b"hello world").unwrap();

        // Add file
        let result = repo.add("test.txt").unwrap();
        assert_eq!(result.files_staged, 1);

        // Commit
        let commit = repo.commit("Initial commit").unwrap();
        assert!(!commit.hash.is_zero());

        // Check log
        let log = repo.log(10).unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].message, "Initial commit");
    }

    #[test]
    fn test_add_paths_keeps_successes_when_another_path_fails() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        fs::write(temp.path().join("first.txt"), b"first").unwrap();
        fs::write(temp.path().join("second.txt"), b"second").unwrap();

        let outcomes = repo
            .add_paths(&["first.txt", "missing.txt", "second.txt"])
            .unwrap();
        assert_eq!(outcomes.len(), 3);
        assert!(outcomes[0].is_ok());
        assert!(matches!(
            &outcomes[1],
            Err(RepoError::FileNotFound(path)) if path == "missing.txt"
        ));
        assert!(outcomes[2].is_ok());

        let index = repo.load_index().unwrap();
        assert!(index.get("first.txt").is_some());
        assert!(index.get("second.txt").is_some());
        assert!(index.get("missing.txt").is_none());
    }

    #[test]
    fn test_commit_rejects_unchanged_and_reverted_snapshots() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let file = temp.path().join("note.txt");

        fs::write(&file, b"original").unwrap();
        repo.add("note.txt").unwrap();
        let base = repo.commit("base").unwrap();

        assert!(matches!(repo.commit("duplicate"), Err(RepoError::NothingToCommit)));

        fs::write(&file, b"changed").unwrap();
        repo.add("note.txt").unwrap();
        fs::write(&file, b"original").unwrap();
        repo.add("note.txt").unwrap();

        assert!(matches!(repo.commit("reverted"), Err(RepoError::NothingToCommit)));
        assert_eq!(repo.log(10).unwrap().len(), 1);

        let index = repo.load_index().unwrap();
        assert_eq!(index.base_commit, Some(base.hash));
        assert_eq!(index.get("note.txt").unwrap().status, FileStatus::Unchanged);
        assert!(repo.status().unwrap().is_clean());
    }

    #[test]
    fn test_readding_changed_new_file_preserves_added_status() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let file = temp.path().join("new.bin");

        fs::write(&file, b"first version").unwrap();
        repo.add("new.bin").unwrap();
        fs::write(&file, b"second version").unwrap();
        repo.add("new.bin").unwrap();

        let index = repo.load_index().unwrap();
        assert_eq!(index.get("new.bin").unwrap().status, FileStatus::Added);
        let status = repo.status().unwrap();
        assert!(status.staged_new.contains(&"new.bin".to_string()));
        assert!(!status.staged_modified.contains(&"new.bin".to_string()));
    }

    #[test]
    fn test_stage_and_commit_tracked_deletion() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let file = temp.path().join("remove-me.txt");

        fs::write(&file, b"tracked").unwrap();
        repo.add("remove-me.txt").unwrap();
        repo.commit("base").unwrap();
        fs::remove_file(&file).unwrap();

        let status = repo.status().unwrap();
        assert!(status.deleted.contains(&"remove-me.txt".to_string()));

        let add = repo.add("remove-me.txt").unwrap();
        assert_eq!(add.files_deleted, 1);
        assert!(repo
            .status()
            .unwrap()
            .staged_deleted
            .contains(&"remove-me.txt".to_string()));

        let staged_once = repo.load_index().unwrap().to_json();
        let repeated = repo.add("remove-me.txt").unwrap();
        assert_eq!(repeated.files_staged, 0);
        assert_eq!(repeated.files_deleted, 0);
        assert_eq!(repo.load_index().unwrap().to_json(), staged_once);

        let deletion = repo.commit("remove tracked file").unwrap();
        let manifest = repo.load_manifest(&deletion.manifest).unwrap();
        assert!(!manifest.contains("remove-me.txt"));
        assert!(!repo
            .load_index()
            .unwrap()
            .entries
            .contains_key("remove-me.txt"));
    }

    #[test]
    fn test_restoring_deleted_staged_content_compares_against_base_commit() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let file = temp.path().join("tracked.bin");

        fs::write(&file, b"base bytes").unwrap();
        repo.add("tracked.bin").unwrap();
        repo.commit("base").unwrap();

        fs::write(&file, b"staged modification").unwrap();
        repo.add("tracked.bin").unwrap();
        fs::remove_file(&file).unwrap();
        repo.add("tracked.bin").unwrap();

        // The Deleted entry retains the staged-modification bytes. Restoring
        // those bytes must recover Modified, not claim they equal HEAD.
        fs::write(&file, b"staged modification").unwrap();
        repo.add("tracked.bin").unwrap();
        assert_eq!(
            repo.load_index()
                .unwrap()
                .get("tracked.bin")
                .unwrap()
                .status,
            FileStatus::Modified
        );

        // Restoring the actual base bytes cancels the staged change.
        fs::remove_file(&file).unwrap();
        repo.add("tracked.bin").unwrap();
        fs::write(&file, b"base bytes").unwrap();
        repo.add("tracked.bin").unwrap();
        assert_eq!(
            repo.load_index()
                .unwrap()
                .get("tracked.bin")
                .unwrap()
                .status,
            FileStatus::Unchanged
        );
        assert!(repo.status().unwrap().is_clean());
    }

    #[test]
    fn test_vanished_new_file_is_removed_from_index() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let file = temp.path().join("temporary.txt");

        fs::write(&file, b"temporary").unwrap();
        repo.add("temporary.txt").unwrap();
        fs::remove_file(&file).unwrap();

        let add = repo.add("temporary.txt").unwrap();
        assert_eq!(add.files_unstaged, 1);
        assert!(repo.load_index().unwrap().is_empty());
        assert!(matches!(repo.commit("nothing"), Err(RepoError::NothingToCommit)));
    }

    #[test]
    fn test_unstaged_rename_candidates_are_consumed_once() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let content = b"identical content";

        fs::write(temp.path().join("first.bin"), content).unwrap();
        fs::write(temp.path().join("second.bin"), content).unwrap();
        repo.add("first.bin").unwrap();
        repo.add("second.bin").unwrap();
        repo.commit("two identical files").unwrap();

        fs::remove_file(temp.path().join("first.bin")).unwrap();
        fs::remove_file(temp.path().join("second.bin")).unwrap();
        fs::write(temp.path().join("replacement.bin"), content).unwrap();

        let status = repo.status().unwrap();
        assert_eq!(status.unstaged_renamed.len(), 1);
        assert_eq!(status.unstaged_renamed[0].1, "replacement.bin");
        assert_eq!(status.deleted.len(), 1);
        assert!(!status.untracked.contains(&"replacement.bin".to_string()));

        let accounted_sources: std::collections::HashSet<_> = status
            .unstaged_renamed
            .iter()
            .map(|(old_path, _)| old_path.as_str())
            .chain(status.deleted.iter().map(String::as_str))
            .collect();
        assert_eq!(accounted_sources, std::collections::HashSet::from(["first.bin", "second.bin"]));
    }

    #[test]
    fn test_add_and_checkout() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();

        // Create and commit a file
        let test_file = temp.path().join("test.txt");
        fs::write(&test_file, b"original content").unwrap();
        repo.add("test.txt").unwrap();
        let commit1 = repo.commit("First commit").unwrap();

        // Modify the file
        fs::write(&test_file, b"modified content").unwrap();

        // The edit is kept unless the caller asks for it to be discarded.
        repo.checkout(&commit1.hash).unwrap();
        assert_eq!(fs::read(&test_file).unwrap(), b"modified content");

        let result = repo
            .checkout_with(&commit1.hash, OverwritePolicy::Discard)
            .unwrap();
        assert_eq!(result.files_restored, 1);
        assert_eq!(fs::read(&test_file).unwrap(), b"original content");
    }

    #[test]
    fn test_failed_streaming_checkout_keeps_existing_file() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let file = temp.path().join("large.bin");
        let content: Vec<u8> = (0..300_000).map(|i| (i % 251) as u8).collect();

        fs::write(&file, &content).unwrap();
        repo.add("large.bin").unwrap();
        let commit = repo.commit("chunked file").unwrap();
        let manifest = repo.objects.load_manifest(&commit.manifest).unwrap();
        let entry = manifest.get("large.bin").unwrap();
        assert!(entry.chunks.len() > 1);

        let missing = entry.chunks.last().unwrap().hash.to_hex();
        let missing_path = repo
            .dits_dir
            .join("objects/chunks")
            .join(&missing[..2])
            .join(&missing[2..]);
        fs::remove_file(missing_path).unwrap();
        fs::write(&file, b"keep existing bytes").unwrap();

        assert!(repo
            .checkout_with(&commit.hash, OverwritePolicy::Discard)
            .is_err());
        assert_eq!(fs::read(&file).unwrap(), b"keep existing bytes");
        assert!(!fs::read_dir(temp.path())
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| crate::store::is_temporary_name(&entry.file_name().to_string_lossy())));
    }

    #[test]
    fn test_add_rejects_paths_outside_the_repository() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();

        for invalid in ["../outside.txt", "/tmp/outside.txt", "C:/outside.txt", ".dits/HEAD"] {
            assert!(matches!(repo.add(invalid), Err(RepoError::InvalidPath { .. })));
        }
    }

    #[test]
    fn test_read_only_open_does_not_initialize_missing_git_store() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let git_dir = repo.dits_dir().join("objects/git");
        fs::remove_dir_all(&git_dir).unwrap();

        let read_only = Repository::open_read_only(temp.path()).unwrap();
        assert!(read_only.git_engine().is_none());
        assert!(!git_dir.exists());

        let normal = Repository::open(temp.path()).unwrap();
        assert!(normal.git_engine().is_some());
        assert!(git_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_checkout_rejects_symlink_parent_escape() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        fs::create_dir(temp.path().join("media")).unwrap();
        fs::write(temp.path().join("media/shot.bin"), b"inside").unwrap();
        repo.add("media/shot.bin").unwrap();
        let commit = repo.commit("safe snapshot").unwrap();

        fs::remove_file(temp.path().join("media/shot.bin")).unwrap();
        fs::remove_dir(temp.path().join("media")).unwrap();
        symlink(outside.path(), temp.path().join("media")).unwrap();

        for policy in [OverwritePolicy::Preserve, OverwritePolicy::Discard] {
            // The file counts as changed. Its replacement is never followed.
            let _ = repo.checkout_with(&commit.hash, policy);
            assert!(!outside.path().join("shot.bin").exists());
        }
        assert!(matches!(
            repo.checkout_with(&commit.hash, OverwritePolicy::Discard),
            Err(RepoError::WouldOverwrite(_))
        ));
    }

    #[test]
    fn test_deduplication() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();

        // Create two identical files
        let content = vec![0u8; 100_000]; // 100KB of zeros
        fs::write(temp.path().join("file1.bin"), &content).unwrap();
        fs::write(temp.path().join("file2.bin"), &content).unwrap();

        // Add first file
        let result1 = repo.add("file1.bin").unwrap();
        assert!(result1.new_chunks > 0);

        // Add second file (should be deduplicated)
        let result2 = repo.add("file2.bin").unwrap();
        assert_eq!(result2.new_chunks, 0); // All chunks already exist
        assert!(result2.dedup_chunks > 0);
    }

    #[test]
    fn test_status() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();

        // Initially clean with untracked files after adding one
        fs::write(temp.path().join("untracked.txt"), b"test").unwrap();

        let status = repo.status().unwrap();
        assert!(status.untracked.contains(&"untracked.txt".to_string()));

        // Stage file
        repo.add("untracked.txt").unwrap();

        let status = repo.status().unwrap();
        assert!(status.staged_new.contains(&"untracked.txt".to_string()));
        assert!(!status.untracked.contains(&"untracked.txt".to_string()));
    }

    #[test]
    fn test_status_pruning_preserves_negated_file_in_ignored_directory() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join(".ditsignore"), "ignored/\n!ignored/keep.txt\n").unwrap();
        fs::create_dir(temp.path().join("ignored")).unwrap();
        fs::write(temp.path().join("ignored/keep.txt"), b"keep").unwrap();
        fs::write(temp.path().join("ignored/drop.txt"), b"drop").unwrap();
        let repo = Repository::init(temp.path()).unwrap();

        let status = repo.status().unwrap();
        assert!(status.untracked.contains(&"ignored/keep.txt".to_string()));
        assert!(!status.untracked.contains(&"ignored/drop.txt".to_string()));
    }

    // ========== Phase 4 Tests ==========

    #[test]
    fn test_file_stats_for_commit() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();

        // Create and commit binary files (.bin uses Dits chunking)
        fs::write(temp.path().join("file1.bin"), b"hello world").unwrap();
        fs::write(temp.path().join("file2.bin"), b"goodbye world").unwrap();

        repo.add("file1.bin").unwrap();
        repo.add("file2.bin").unwrap();
        let commit = repo.commit("Test commit").unwrap();

        // Get file stats
        let stats = repo.file_stats_for_commit(&commit.hash).unwrap();

        assert_eq!(stats.len(), 2);

        let file1_stats = stats.iter().find(|s| s.path == "file1.bin").unwrap();
        assert_eq!(file1_stats.file_size, 11); // "hello world" is 11 bytes
        assert!(file1_stats.chunk_count > 0);
        assert!(!file1_stats.is_mp4);

        let file2_stats = stats.iter().find(|s| s.path == "file2.bin").unwrap();
        assert_eq!(file2_stats.file_size, 13); // "goodbye world" is 13 bytes
    }

    #[test]
    fn test_compute_repo_dedup_stats() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();

        // Create two files with identical content (should dedup)
        let content = vec![42u8; 100_000]; // 100KB
        fs::write(temp.path().join("file1.bin"), &content).unwrap();
        fs::write(temp.path().join("file2.bin"), &content).unwrap();

        repo.add("file1.bin").unwrap();
        repo.add("file2.bin").unwrap();
        let commit = repo.commit("Test commit").unwrap();

        // Get repo dedup stats
        let stats = repo.compute_repo_dedup_stats(&commit.hash).unwrap();

        assert_eq!(stats.file_count, 2);
        assert_eq!(stats.logical_size, 200_000); // 2 * 100KB
                                                 // Physical size should be
                                                 // ~100KB due to dedup
        assert!(stats.physical_size < stats.logical_size);
        assert!(stats.savings_percentage > 40.0); // Should save at least 40%
        assert!(stats.dedup_ratio < 0.6); // Ratio should be less than 0.6
    }

    #[test]
    fn test_compute_file_dedup_stats() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();

        // Create two files with identical content
        let content = vec![42u8; 100_000]; // 100KB
        fs::write(temp.path().join("file1.bin"), &content).unwrap();
        fs::write(temp.path().join("file2.bin"), &content).unwrap();

        repo.add("file1.bin").unwrap();
        repo.add("file2.bin").unwrap();
        let commit = repo.commit("Test commit").unwrap();

        // Get file dedup stats for file1
        let stats = repo
            .compute_file_dedup_stats(&commit.hash, "file1.bin")
            .unwrap();

        assert_eq!(stats.path, "file1.bin");
        assert_eq!(stats.logical_size, 100_000);
        assert!(stats.chunk_count > 0);
        // All chunks should be shared with file2
        assert_eq!(stats.shared_chunk_count, stats.chunk_count);
        assert_eq!(stats.unique_chunk_count, 0);
        assert!(stats.shared_percentage() > 99.0);
    }

    #[test]
    fn test_compute_file_dedup_stats_unique() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();

        // Create two files with different content
        let content1 = vec![42u8; 100_000];
        let content2 = vec![99u8; 100_000];
        fs::write(temp.path().join("file1.bin"), &content1).unwrap();
        fs::write(temp.path().join("file2.bin"), &content2).unwrap();

        repo.add("file1.bin").unwrap();
        repo.add("file2.bin").unwrap();
        let commit = repo.commit("Test commit").unwrap();

        // Get file dedup stats for file1
        let stats = repo
            .compute_file_dedup_stats(&commit.hash, "file1.bin")
            .unwrap();

        // All chunks should be unique (no sharing)
        assert_eq!(stats.shared_chunk_count, 0);
        assert_eq!(stats.unique_chunk_count, stats.chunk_count);
        assert!(stats.unique_percentage() > 99.0);
    }

    #[test]
    fn test_repo_dedup_stats_single_file() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();

        // Create a single binary file (.bin uses Dits chunking)
        fs::write(temp.path().join("test.bin"), b"hello world").unwrap();

        repo.add("test.bin").unwrap();
        let commit = repo.commit("Test commit").unwrap();

        // Get repo stats
        let stats = repo.compute_repo_dedup_stats(&commit.hash).unwrap();

        assert_eq!(stats.file_count, 1);
        assert_eq!(stats.logical_size, 11);
        // With a single small file, physical and logical should be equal
        assert_eq!(stats.physical_size, stats.logical_size);
        assert_eq!(stats.saved_bytes, 0);
    }

    #[test]
    fn test_streaming_ingest_round_trips_large_binary() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let path = temp.path().join("large.bin");
        let content: Vec<u8> = (0..2_500_000).map(|i| (i % 251) as u8).collect();
        fs::write(&path, &content).unwrap();

        let result = repo.add("large.bin").unwrap();
        assert_eq!(result.files_staged, 1);
        assert!(result.new_chunks + result.dedup_chunks > 1);

        let commit = repo.commit("streamed binary").unwrap();
        fs::remove_file(&path).unwrap();
        let checkout = repo.checkout(&commit.hash).unwrap();
        assert_eq!(checkout.files_restored, 1);
        assert_eq!(fs::read(&path).unwrap(), content);
    }

    #[test]
    fn test_save_index_is_atomic_for_readers() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        fs::write(temp.path().join("a.bin"), b"aaa").unwrap();
        repo.add("a.bin").unwrap();

        let index = repo.load_index().unwrap();
        repo.save_index(&index).unwrap();

        let on_disk = fs::read_to_string(repo.dits_dir().join("index")).unwrap();
        assert!(on_disk.contains("a.bin"));
        assert!(!fs::read_dir(repo.dits_dir())
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().contains("index.")
                && entry.file_name().to_string_lossy().ends_with(".tmp")));
    }
}
