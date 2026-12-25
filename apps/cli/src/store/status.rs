//! Comparing the working tree, the index, and the current commit.
//!
//! Like Git, status answers two independent questions for every tracked file:
//! what would a commit record (index against `HEAD`), and what has not been
//! staged yet (working tree against index). A file edited again after `dits
//! add` therefore shows up on both sides instead of hiding the newer edit.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use walkdir::WalkDir;

use super::{
    repository::{RepoError, Repository, Status},
    stat_cache::StatCache,
    worktree::PathState,
};
use crate::core::{FileStatus, Hash, Index, Manifest};

impl Repository {
    /// Get repository status.
    ///
    /// Files whose filesystem metadata has not changed since they were last
    /// hashed are not read, so the cost follows the number of files and the
    /// size of recent changes, not the size of the media.
    pub fn status(&self) -> Result<Status, RepoError> {
        let index = self.load_index()?;
        let head = self.head_tree()?;
        let mut cache = StatCache::load(self.state_dir());

        let mut status = Status { branch: self.refs().current_branch()?, ..Default::default() };
        if let Some(operation) = self.operation()? {
            status.operation = Some(operation.kind);
            status.conflicts = operation
                .conflicts
                .into_iter()
                .map(|(path, conflict)| (path, conflict.kind))
                .collect();
        }
        let untracked = self.untracked_files(&index, &mut status.leftovers)?;
        self.staged_changes(&index, &head, &mut status);
        self.unstaged_changes(&index, untracked, &mut cache, &mut status)?;

        cache.retain(|path| index.get(path).is_some());
        cache.save();
        Ok(status)
    }

    /// Whether `path` is a tracked file or a folder that contains one.
    pub fn is_tracked(&self, path: &str) -> Result<bool, RepoError> {
        let index = self.load_index_read_only()?;
        Ok(index
            .entries
            .keys()
            .any(|tracked| crate::util::path_is_within(tracked, path)))
    }

    /// Tracked paths whose files differ from the versions in `tree`. That
    /// includes missing files and tracked files that `tree` does not contain.
    pub fn changed_files(&self, tree: &Manifest) -> Result<Vec<String>, RepoError> {
        let index = self.load_index_read_only()?;
        let mut cache = StatCache::load(self.state_dir());
        let mut paths: BTreeSet<&String> = tree.entries.keys().collect();
        paths.extend(
            index
                .entries
                .iter()
                .filter(|(_, entry)| entry.status != FileStatus::Deleted)
                .map(|(path, _)| path),
        );
        let mut changed = Vec::new();
        for path in paths {
            if self.is_left_out(path)? {
                continue;
            }
            let differs = match tree.get(path) {
                None => !self.is_gone(path)?,
                Some(_) if self.is_gone(path)? => true,
                Some(entry) => {
                    self.path_state(path, &entry.into(), &mut cache)? != PathState::Clean
                },
            };
            if differs {
                changed.push(path.clone());
            }
        }
        cache.save();
        Ok(changed)
    }

    /// Files on disk that are neither tracked nor ignored, with their size.
    /// Partial files of interrupted commands are collected separately.
    fn untracked_files(
        &self,
        index: &Index,
        leftovers: &mut Vec<String>,
    ) -> Result<BTreeMap<String, u64>, RepoError> {
        let tracked = |path: &str| {
            index
                .get(path)
                .is_some_and(|entry| entry.status != FileStatus::Deleted)
        };
        let mut untracked = BTreeMap::new();
        let walker = WalkDir::new(self.work_dir())
            .into_iter()
            .filter_entry(|entry| {
                entry.depth() == 0
                    || !entry.file_type().is_dir()
                    || self
                        .repo_path(entry.path())
                        .is_ok_and(|path| self.ignore().should_descend_into(&path))
            });
        for entry in walker {
            // Files can disappear while the tree is being walked. Anything
            // tracked is examined directly below, so skipping is safe here.
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry
                .path()
                .strip_prefix(self.work_dir())
                .map(|path| crate::util::normalize_separators(&path.to_string_lossy()))
                .unwrap_or_default();
            if entry
                .file_name()
                .to_str()
                .is_some_and(super::is_temporary_name)
            {
                leftovers.push(path);
                continue;
            }
            if tracked(&path) || self.ignore().is_ignored_str(&path) {
                continue;
            }
            untracked.insert(path, entry.metadata().map_or(0, |metadata| metadata.len()));
        }
        Ok(untracked)
    }

    /// Index against the current commit.
    fn staged_changes(&self, index: &Index, head: &Manifest, status: &mut Status) {
        let mut added = Vec::new();
        let mut deleted = BTreeSet::new();
        for (path, entry) in &index.entries {
            match entry.status {
                FileStatus::Added => added.push((path, entry.content_hash)),
                FileStatus::Modified => status.staged_modified.push(path.clone()),
                FileStatus::Deleted => {
                    deleted.insert(path.clone());
                },
                FileStatus::TypeChanged => status.staged_type_changed.push(path.clone()),
                FileStatus::ModeChanged => status.staged_mode_changed.push(path.clone()),
                FileStatus::Renamed | FileStatus::Unchanged | FileStatus::Untracked => {},
            }
        }

        // An added file with the content of a file that is going away is a
        // rename. The old path counts as going away once it has left the
        // working tree, even if its deletion has not been staged yet.
        let mut sources: HashMap<Hash, VecDeque<&String>> = HashMap::new();
        for (path, entry) in head.iter() {
            let gone = deleted.contains(path)
                || (!self.is_sparse_excluded(path) && self.is_gone(path).unwrap_or(false));
            if gone {
                sources
                    .entry(entry.content_hash)
                    .or_default()
                    .push_back(path);
            }
        }
        for (path, content_hash) in added {
            match sources.get_mut(&content_hash).and_then(VecDeque::pop_front) {
                Some(source) => {
                    deleted.remove(source);
                    status.staged_renamed.push((source.clone(), path.clone()));
                },
                None => status.staged_new.push(path.clone()),
            }
        }
        status.staged_deleted.extend(deleted);
    }

    /// Working tree against the index.
    fn unstaged_changes(
        &self,
        index: &Index,
        mut untracked: BTreeMap<String, u64>,
        cache: &mut StatCache,
        status: &mut Status,
    ) -> Result<(), RepoError> {
        let renamed: BTreeSet<&String> = status
            .staged_renamed
            .iter()
            .map(|(source, _)| source)
            .collect();
        let mut missing = Vec::new();
        for (path, entry) in &index.entries {
            if entry.status == FileStatus::Deleted || self.is_left_out(path)? {
                continue;
            }
            if self.is_gone(path)? {
                if !renamed.contains(path) {
                    missing.push((path, entry));
                }
                continue;
            }
            match self.path_state(path, &entry.into(), cache)? {
                PathState::Clean => {},
                PathState::ModeChanged | PathState::Modified | PathState::Obstructed => {
                    status.modified.push(path.clone())
                },
                // It disappeared a moment ago.
                PathState::Missing => missing.push((path, entry)),
            }
        }

        // Only a file of the right size can be a renamed one, so untracked
        // media is not read unless something of exactly that size disappeared.
        let sizes: HashSet<u64> = missing.iter().map(|(_, entry)| entry.size).collect();
        let mut candidates: HashMap<Hash, VecDeque<String>> = HashMap::new();
        for (path, size) in &untracked {
            if !sizes.contains(size) {
                continue;
            }
            if let Ok(hash) = self
                .resolve_worktree_path(path)
                .and_then(|full_path| Ok(cache.content_hash(path, &full_path)?))
            {
                candidates.entry(hash).or_default().push_back(path.clone());
            }
        }
        for (path, entry) in missing {
            match candidates
                .get_mut(&entry.content_hash)
                .and_then(VecDeque::pop_front)
            {
                Some(target) => {
                    untracked.remove(&target);
                    status.unstaged_renamed.push((path.clone(), target));
                },
                None => status.deleted.push(path.clone()),
            }
        }
        status.untracked.extend(untracked.into_keys());
        Ok(())
    }
}
