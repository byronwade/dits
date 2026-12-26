//! Git text engine wrapper for libgit2 (Phase 3.6 Hybrid Storage).
//!
//! This module provides Git-quality text file handling:
//! - SHA-1 content-addressed blob storage
//! - Line-based diff (via `similar` crate)
//! - 3-way merge (via libgit2)
//! - Blame/annotate support (planned)

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, Once, PoisonError},
};

use git2::{MergeFileInput, MergeFileOptions, ObjectType, Odb, Oid, Repository as GitRepo};
use similar::{ChangeTag, TextDiff};
use thiserror::Error;

/// Errors from the Git text engine.
#[derive(Debug, Error)]
pub enum GitEngineError {
    #[error("Git error: {0}")]
    Git(#[from] git2::Error),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Git object store not initialized")]
    NotInitialized,

    #[error("Blob not found: {0}")]
    BlobNotFound(String),

    #[error("Invalid OID: {0}")]
    InvalidOid(String),

    #[error("Content is not valid UTF-8")]
    InvalidUtf8,
}

/// Result type for Git engine operations.
pub type GitResult<T> = Result<T, GitEngineError>;

/// Git text engine for handling text files with libgit2.
///
/// Provides Git-quality operations for text files:
/// - Store/retrieve blobs (via libgit2)
/// - Compute line-based diffs (via similar crate)
/// - Perform 3-way merge (via libgit2)
/// - Generate blame information (planned)
pub struct GitTextEngine {
    /// Path to .dits/objects/git
    git_dir: PathBuf,
    /// libgit2 repository handle.
    ///
    /// libgit2 handles may move between threads but not be used by two at once.
    /// The mutex lets media files be restored in parallel through the same
    /// `Repository` while text blobs, which are small, take turns.
    repo:    Mutex<GitRepo>,
}

/// Directories that Git requires even when they are empty.
const REQUIRED_DIRECTORIES: [&str; 4] = ["objects/info", "objects/pack", "refs/heads", "refs/tags"];

/// Make libgit2 behave the same on every machine.
///
/// The embedded store belongs to Dits and is only used for blobs. A broken
/// global Git configuration must not affect it. Neither must the account that
/// owns the folder: shared storage is normal for media teams, and none of the
/// features that the ownership check protects against are used here.
fn isolate_libgit2() {
    static ISOLATED: Once = Once::new();
    ISOLATED.call_once(|| {
        use git2::{opts, ConfigLevel};
        let levels =
            [ConfigLevel::ProgramData, ConfigLevel::System, ConfigLevel::XDG, ConfigLevel::Global];
        // SAFETY: libgit2 only requires that no other thread is using it while
        // global options change. Dits reaches libgit2 only through this module,
        // and everything that does not need an open repository waits for this
        // call first.
        unsafe {
            for level in levels {
                let _ = opts::set_search_path(level, "");
            }
            let _ = opts::set_verify_owner_validation(false);
        }
    });
}

impl GitTextEngine {
    fn directory(dits_dir: &Path) -> PathBuf {
        dits_dir.join("objects").join("git")
    }

    /// Initialize a new Git object store within the Dits repository.
    ///
    /// Creates `.dits/objects/git/` as a bare Git repository.
    pub fn init(dits_dir: &Path) -> GitResult<Self> {
        isolate_libgit2();
        let git_dir = Self::directory(dits_dir);
        fs::create_dir_all(&git_dir)?;
        let repo = GitRepo::init_bare(&git_dir)?;
        Self::prepare_for_writing(git_dir, repo)
    }

    /// Open an existing Git object store.
    pub fn open(dits_dir: &Path) -> GitResult<Self> {
        isolate_libgit2();
        let git_dir = Self::directory(dits_dir);
        if !git_dir.exists() {
            return Err(GitEngineError::NotInitialized);
        }
        let repo = GitRepo::open_bare(&git_dir).or_else(|error| {
            // Tools that copy files only leave out empty directories, and Git
            // does not recognize a store without them.
            if git_dir.join("HEAD").is_file() {
                for directory in REQUIRED_DIRECTORIES {
                    let _ = fs::create_dir_all(git_dir.join(directory));
                }
            }
            GitRepo::open_bare(&git_dir).map_err(|_| error)
        })?;
        Self::prepare_for_writing(git_dir, repo)
    }

    /// Open an existing Git object store without changing anything on disk.
    pub fn open_read_only(dits_dir: &Path) -> GitResult<Self> {
        isolate_libgit2();
        let git_dir = Self::directory(dits_dir);
        let objects = git_dir.join("objects");
        if !objects.is_dir() {
            return Err(GitEngineError::NotInitialized);
        }
        let repo = GitRepo::open_bare(&git_dir).or_else(|_| {
            // Reading blobs needs nothing but the object directory.
            let database = Odb::new()?;
            database.add_disk_alternate(&objects.to_string_lossy())?;
            GitRepo::from_odb(database)
        })?;
        Ok(Self { git_dir, repo: Mutex::new(repo) })
    }

    fn prepare_for_writing(git_dir: PathBuf, repo: GitRepo) -> GitResult<Self> {
        // On Linux `ObjectStore::flush` covers this directory as well.
        // Elsewhere Git itself has to make sure that a blob survives a power
        // loss.
        if cfg!(not(any(target_os = "linux", target_os = "android"))) {
            let mut config = repo.config()?;
            if !config.get_bool("core.fsyncobjectfiles").unwrap_or(false) {
                config.set_bool("core.fsyncobjectfiles", true)?;
            }
        }
        Ok(Self { git_dir, repo: Mutex::new(repo) })
    }

    /// Check if the Git object store exists.
    pub fn exists(dits_dir: &Path) -> bool {
        Self::directory(dits_dir).exists()
    }

    /// Get the path to the Git object store.
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    fn repo(&self) -> MutexGuard<'_, GitRepo> {
        self.repo.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // ===== Blob Operations =====

    /// Store content as a Git blob and return its OID.
    pub fn store_blob(&self, content: &[u8]) -> GitResult<Oid> {
        Ok(self.repo().blob(content)?)
    }

    /// Read a blob by its OID.
    pub fn read_blob(&self, oid: Oid) -> GitResult<Vec<u8>> {
        let repo = self.repo();
        let (size, kind) = repo.odb()?.read_header(oid)?;
        if kind != git2::ObjectType::Blob || size > 32 << 20 {
            return Err(GitEngineError::InvalidOid(oid.to_string()));
        }
        let blob = repo.find_blob(oid)?;
        if git2::Oid::hash_object(git2::ObjectType::Blob, blob.content())? != oid {
            return Err(GitEngineError::InvalidOid(oid.to_string()));
        }
        Ok(blob.content().to_vec())
    }

    /// Read a blob as a string (UTF-8).
    pub fn read_blob_str(&self, oid: Oid) -> GitResult<String> {
        let content = self.read_blob(oid)?;
        String::from_utf8(content).map_err(|_| GitEngineError::InvalidUtf8)
    }

    /// Check if a blob exists.
    pub fn has_blob(&self, oid: Oid) -> bool {
        self.repo().odb().is_ok_and(|db| db.exists(oid))
    }

    /// Parse an OID from a hex string.
    pub fn parse_oid(hex: &str) -> GitResult<Oid> {
        Oid::from_str(hex).map_err(|_| GitEngineError::InvalidOid(hex.to_string()))
    }

    // ===== Diff Operations (using `similar` crate) =====

    /// Compute a line-based diff between two texts.
    ///
    /// Returns the diff in unified format.
    pub fn diff_text(old: &str, new: &str, context_lines: usize) -> DiffResult {
        let diff = TextDiff::from_lines(old, new);

        let mut hunks = Vec::new();
        let mut stats = DiffStats::default();

        for group in diff.grouped_ops(context_lines) {
            if group.is_empty() {
                continue;
            }

            let first_op = &group[0];

            let old_start = first_op.old_range().start as u32 + 1;
            let new_start = first_op.new_range().start as u32 + 1;

            let mut old_lines = 0u32;
            let mut new_lines = 0u32;
            let mut lines = Vec::new();

            for op in &group {
                for change in diff.iter_changes(op) {
                    let line_type = match change.tag() {
                        ChangeTag::Equal => {
                            old_lines += 1;
                            new_lines += 1;
                            DiffLineType::Context
                        },
                        ChangeTag::Insert => {
                            new_lines += 1;
                            stats.additions += 1;
                            DiffLineType::Addition
                        },
                        ChangeTag::Delete => {
                            old_lines += 1;
                            stats.deletions += 1;
                            DiffLineType::Deletion
                        },
                    };

                    lines.push(DiffLine {
                        line_type,
                        content: change.value().to_string(),
                        old_lineno: change.old_index().map(|i| i as u32 + 1),
                        new_lineno: change.new_index().map(|i| i as u32 + 1),
                    });
                }
            }

            hunks.push(DiffHunk {
                old_start,
                old_lines,
                new_start,
                new_lines,
                header: String::new(),
                lines,
            });
        }

        DiffResult { path: String::new(), hunks, stats }
    }

    /// Compute diff between two blobs.
    pub fn diff_blobs(
        &self,
        old_oid: Oid,
        new_oid: Oid,
        context_lines: usize,
    ) -> GitResult<DiffResult> {
        let old_content = self.read_blob_str(old_oid)?;
        let new_content = self.read_blob_str(new_oid)?;

        Ok(Self::diff_text(&old_content, &new_content, context_lines))
    }

    // ===== Merge Operations (using libgit2) =====

    /// Perform a 3-way merge with conflict markers.
    ///
    /// This is Git's own merge algorithm: both versions are aligned with the
    /// common ancestor by diffing, so inserted or deleted lines do not disturb
    /// unrelated edits further down. Line endings and a missing final newline
    /// are preserved. As in Git, edits to touching lines are reported as a
    /// conflict rather than combined.
    ///
    /// If there are conflicts, the content contains conflict markers
    /// (`<<<<<<<`, `=======`, `>>>>>>>`).
    pub fn merge_text(
        base: impl AsRef<[u8]>,
        ours: impl AsRef<[u8]>,
        theirs: impl AsRef<[u8]>,
        ours_label: &str,
        theirs_label: &str,
    ) -> GitResult<MergeResult> {
        // This works without a repository, but `git2::merge_file` does not
        // initialize the library itself.
        isolate_libgit2();
        let (base, ours, theirs) = (base.as_ref(), ours.as_ref(), theirs.as_ref());
        // If at most one side changed there is nothing to combine. Answering
        // here also covers an empty result, which the libgit2 binding cannot
        // represent safely.
        if ours == theirs || theirs == base {
            return Ok(MergeResult::Clean { content: ours.to_vec() });
        }
        if ours == base {
            return Ok(MergeResult::Clean { content: theirs.to_vec() });
        }

        // Labels become C strings, which cannot contain NUL.
        let label = |label: &str| label.replace('\0', "");
        let mut options = MergeFileOptions::new();
        options
            .our_label(label(ours_label))
            .their_label(label(theirs_label));

        let (mut base_input, mut ours_input, mut theirs_input) =
            (MergeFileInput::new(), MergeFileInput::new(), MergeFileInput::new());
        base_input.content(base);
        ours_input.content(ours);
        theirs_input.content(theirs);
        let merged = git2::merge_file(&base_input, &ours_input, &theirs_input, Some(&mut options))?;

        let content = merged.content().to_vec();
        if merged.is_automergeable() {
            return Ok(MergeResult::Clean { content });
        }
        let marker_count = content
            .split(|byte| *byte == b'\n')
            .filter(|line| line.starts_with(b"<<<<<<< "))
            .count();
        Ok(MergeResult::Conflict { content, marker_count })
    }

    /// Merge two blobs with a common ancestor.
    pub fn merge_blobs(
        &self,
        ancestor_oid: Option<Oid>,
        ours_oid: Oid,
        theirs_oid: Oid,
        ours_label: &str,
        theirs_label: &str,
    ) -> GitResult<MergeResult> {
        let base = ancestor_oid
            .map(|oid| self.read_blob(oid))
            .transpose()?
            .unwrap_or_default();
        let ours = self.read_blob(ours_oid)?;
        let theirs = self.read_blob(theirs_oid)?;

        Self::merge_text(base, ours, theirs, ours_label, theirs_label)
    }

    // ===== Blame Operations =====

    /// Get blame information for content.
    ///
    /// Note: Full blame requires commit history. This returns a placeholder.
    pub fn blame_content(content: &str, path: &str) -> BlameResult {
        let lines: Vec<BlameLine> = content
            .lines()
            .enumerate()
            .map(|(i, _)| BlameLine {
                line_number:  i + 1,
                commit_hash:  "0000000".to_string(),
                author_name:  "Unknown".to_string(),
                author_email: String::new(),
                timestamp:    0,
            })
            .collect();

        BlameResult { path: path.to_string(), lines }
    }

    // ===== Statistics =====

    /// Get statistics about the Git object store.
    pub fn stats(&self) -> GitResult<GitStoreStats> {
        let repo = self.repo();
        let odb = repo.odb()?;
        let mut blob_count = 0;
        let mut total_size = 0u64;

        odb.foreach(|oid| {
            if let Ok(obj) = odb.read(*oid) {
                if obj.kind() == ObjectType::Blob {
                    blob_count += 1;
                    total_size += obj.len() as u64;
                }
            }
            true
        })?;

        Ok(GitStoreStats { blob_count, total_size })
    }
}

// ===== Data Structures =====

/// Result of a diff operation.
#[derive(Debug, Clone)]
pub struct DiffResult {
    /// File path
    pub path:  String,
    /// Diff hunks
    pub hunks: Vec<DiffHunk>,
    /// Statistics
    pub stats: DiffStats,
}

impl DiffResult {
    /// Format as unified diff.
    pub fn to_unified(&self, old_path: &str, new_path: &str) -> String {
        let mut output = String::new();

        output.push_str(&format!("--- a/{}\n", old_path));
        output.push_str(&format!("+++ b/{}\n", new_path));

        for hunk in &self.hunks {
            output.push_str(&format!(
                "@@ -{},{} +{},{} @@\n",
                hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines
            ));

            for line in &hunk.lines {
                let prefix = match line.line_type {
                    DiffLineType::Context => ' ',
                    DiffLineType::Addition => '+',
                    DiffLineType::Deletion => '-',
                    DiffLineType::NoNewline => '\\',
                };
                output.push(prefix);
                output.push_str(&line.content);
                if !line.content.ends_with('\n') {
                    output.push('\n');
                }
            }
        }

        output
    }
}

/// A diff hunk (contiguous change region).
#[derive(Debug, Clone)]
pub struct DiffHunk {
    /// Starting line in old file
    pub old_start: u32,
    /// Number of lines in old file
    pub old_lines: u32,
    /// Starting line in new file
    pub new_start: u32,
    /// Number of lines in new file
    pub new_lines: u32,
    /// Hunk header (e.g., function name)
    pub header:    String,
    /// Lines in this hunk
    pub lines:     Vec<DiffLine>,
}

/// A single diff line.
#[derive(Debug, Clone)]
pub struct DiffLine {
    /// Type of line change
    pub line_type:  DiffLineType,
    /// Line content (includes newline)
    pub content:    String,
    /// Line number in old file (None for additions)
    pub old_lineno: Option<u32>,
    /// Line number in new file (None for deletions)
    pub new_lineno: Option<u32>,
}

/// Type of diff line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineType {
    /// Unchanged context line
    Context,
    /// Added line
    Addition,
    /// Deleted line
    Deletion,
    /// No newline at end of file marker
    NoNewline,
}

/// Diff statistics.
#[derive(Debug, Clone, Default)]
pub struct DiffStats {
    /// Lines added
    pub additions: u32,
    /// Lines deleted
    pub deletions: u32,
}

/// Result of a merge operation.
#[derive(Debug, Clone)]
pub enum MergeResult {
    /// Clean merge (no conflicts)
    Clean { content: Vec<u8> },
    /// Merge with conflicts (contains conflict markers)
    Conflict { content: Vec<u8>, marker_count: usize },
}

impl MergeResult {
    /// Check if merge was clean.
    pub fn is_clean(&self) -> bool {
        matches!(self, MergeResult::Clean { .. })
    }

    /// Check if merge has conflicts.
    pub fn is_conflict(&self) -> bool {
        matches!(self, MergeResult::Conflict { .. })
    }

    /// Get the merged content (may contain conflict markers).
    pub fn content(&self) -> &[u8] {
        match self {
            MergeResult::Clean { content } => content,
            MergeResult::Conflict { content, .. } => content,
        }
    }

    /// Get the content as a string (if valid UTF-8).
    pub fn content_str(&self) -> Option<&str> {
        std::str::from_utf8(self.content()).ok()
    }
}

/// Result of blame operation.
#[derive(Debug, Clone)]
pub struct BlameResult {
    /// File path
    pub path:  String,
    /// Blame information per line
    pub lines: Vec<BlameLine>,
}

/// Blame information for a single line.
#[derive(Debug, Clone)]
pub struct BlameLine {
    /// Line number (1-indexed)
    pub line_number:  usize,
    /// Commit hash (short form)
    pub commit_hash:  String,
    /// Author name
    pub author_name:  String,
    /// Author email
    pub author_email: String,
    /// Commit timestamp (Unix epoch)
    pub timestamp:    i64,
}

/// Statistics about the Git object store.
#[derive(Debug, Clone)]
pub struct GitStoreStats {
    /// Number of blobs stored
    pub blob_count: usize,
    /// Total size of all blobs
    pub total_size: u64,
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn create_test_engine() -> (TempDir, GitTextEngine) {
        let temp = TempDir::new().unwrap();
        let dits_dir = temp.path().join(".dits");
        fs::create_dir_all(&dits_dir).unwrap();
        let engine = GitTextEngine::init(&dits_dir).unwrap();
        (temp, engine)
    }

    #[test]
    fn test_store_and_read_blob() {
        let (_temp, engine) = create_test_engine();

        let content = b"Hello, World!\n";
        let oid = engine.store_blob(content).unwrap();

        assert!(engine.has_blob(oid));

        let read_back = engine.read_blob(oid).unwrap();
        assert_eq!(read_back, content);
    }

    #[test]
    fn test_diff_text() {
        let old = "line1\nline2\nline3\n";
        let new = "line1\nmodified\nline3\n";

        let diff = GitTextEngine::diff_text(old, new, 3);

        assert_eq!(diff.stats.additions, 1);
        assert_eq!(diff.stats.deletions, 1);
        assert!(!diff.hunks.is_empty());
    }

    fn merge(base: &str, ours: &str, theirs: &str) -> MergeResult {
        GitTextEngine::merge_text(base, ours, theirs, "HEAD", "feature").unwrap()
    }

    #[test]
    fn test_merge_clean() {
        let result = merge(
            "line1\nline2\nline3\nline4\n",
            "line1\nline2 modified\nline3\nline4\n",
            "line1\nline2\nline3\nline4 modified\n",
        );

        assert!(result.is_clean());
        assert_eq!(result.content_str().unwrap(), "line1\nline2 modified\nline3\nline4 modified\n");
    }

    #[test]
    fn test_merge_aligns_lines_after_insertions_and_deletions() {
        // Comparing lines by position used to produce "a\nc\n\nd\n" here.
        let result = merge("a\nb\nc\n", "a\nb\nc\nd\n", "a\nc\n");
        assert!(result.is_clean());
        assert_eq!(result.content_str().unwrap(), "a\nc\nd\n");

        let result = merge("1\n2\n3\n4\n5\n", "0\n1\n2\n3\n4\n5\n", "1\n2\n3\n4\nfive\n");
        assert!(result.is_clean());
        assert_eq!(result.content_str().unwrap(), "0\n1\n2\n3\n4\nfive\n");
    }

    #[test]
    fn test_merge_preserves_line_endings_and_missing_final_newline() {
        let result = merge("a\r\nb\r\nc\r\nd", "A\r\nb\r\nc\r\nd", "a\r\nb\r\nc\r\nD");
        assert!(result.is_clean());
        assert_eq!(result.content_str().unwrap(), "A\r\nb\r\nc\r\nD");
    }

    #[test]
    fn test_merge_accepts_text_that_is_not_utf8() {
        let result = GitTextEngine::merge_text(
            b"caf\xe9\nb\nc\n",
            b"caf\xe9\nb\nC\n",
            b"Caf\xe9\nb\nc\n",
            "HEAD",
            "feature",
        )
        .unwrap();
        assert!(result.is_clean());
        assert_eq!(result.content(), b"Caf\xe9\nb\nC\n");
    }

    #[test]
    fn test_merge_can_produce_an_empty_file() {
        let result = merge("a\n", "", "a\n");
        assert!(result.is_clean());
        assert!(result.content().is_empty());
    }

    #[test]
    fn test_merge_conflict() {
        let result = merge(
            "line1\nline2\nline3\n",
            "line1\nours version\nline3\n",
            "line1\ntheirs version\nline3\n",
        );

        assert!(result.is_conflict());
        let content = result.content_str().unwrap();
        assert!(content.contains("<<<<<<< HEAD"));
        assert!(content.contains("======="));
        assert!(content.contains(">>>>>>> feature"));
        assert!(matches!(result, MergeResult::Conflict { marker_count: 1, .. }));
    }

    #[test]
    fn test_merge_reports_edits_to_touching_lines_as_a_conflict() {
        let result = merge(
            "line1\nline2\nline3\n",
            "line1\nline2 modified\nline3\n",
            "line1\nline2\nline3 modified\n",
        );
        assert!(result.is_conflict());
    }

    #[test]
    fn test_stats() {
        let (_temp, engine) = create_test_engine();

        engine.store_blob(b"content1").unwrap();
        engine.store_blob(b"content2").unwrap();
        engine.store_blob(b"content3").unwrap();

        let stats = engine.stats().unwrap();
        assert_eq!(stats.blob_count, 3);
    }
}
