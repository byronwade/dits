//! Which tracked files a sparse checkout keeps in the working tree.
//!
//! Patterns live in `info/sparse-checkout` and use `.gitignore` syntax with the
//! meaning reversed: a matching file is *included*. As in Git, the last
//! matching pattern decides and `!` excludes again.
//!
//! An excluded file that is absent from the working tree is not a deletion. All
//! commands treat it as unchanged, so `add` cannot stage its removal by
//! accident. If an excluded file does exist, it is handled like any other.

use std::{fs, io, path::Path};

use crate::core::IgnoreMatcher;

/// Location of the pattern file relative to the checkout's state directory.
pub(crate) const SPARSE_FILE: &str = "info/sparse-checkout";

/// Selects the tracked files that belong in the working tree.
#[derive(Debug)]
pub(crate) struct SparseSelection {
    included: IgnoreMatcher,
}

impl SparseSelection {
    /// Load the selection, or `None` if every tracked file is checked out.
    pub(crate) fn load(state_dir: &Path) -> io::Result<Option<Self>> {
        let patterns = match fs::read_to_string(safe_join_repo_path(state_dir, SPARSE_FILE)?) {
            Ok(patterns) => patterns,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Self::parse(&patterns))
    }

    /// A file without any pattern does not restrict anything.
    pub(crate) fn parse(patterns: &str) -> Option<Self> {
        patterns
            .lines()
            .map(str::trim)
            .any(|line| !line.is_empty() && !line.starts_with('#'))
            .then(|| Self { included: IgnoreMatcher::from_patterns(patterns) })
    }

    pub(crate) fn includes(&self, path: &str) -> bool {
        self.included.is_ignored_str(path)
    }
}

use super::{
    atomic::{replace_file, sync_directory},
    stat_cache::{Fingerprint, StatCache},
    worktree::Plan,
    PathState, RepoError, Repository, VerifyOnly,
};
use crate::{core::FileStatus, util::safe_join_repo_path};

impl Repository {
    /// A working tree owns its own selection. Its index still describes the
    /// entire commit.
    pub fn sparse_patterns(&self) -> io::Result<Option<String>> {
        let path = safe_join_repo_path(self.state_dir(), SPARSE_FILE)?;
        match fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Restore newly included entries first. Publish the new selection before
    /// any removal, so a crash cannot turn an omission into a staged deletion.
    pub fn set_sparse_patterns(&mut self, patterns: Option<&str>) -> Result<(), RepoError> {
        let _guard = self.lock()?;
        self.ensure_no_operation()?;
        let path = safe_join_repo_path(self.state_dir(), SPARSE_FILE)?;
        let current = SparseSelection::load(self.state_dir())?;
        let next = match patterns {
            Some(text) => {
                let included = IgnoreMatcher::checked_patterns(text)?;
                if !text
                    .lines()
                    .map(str::trim)
                    .any(|l| !l.is_empty() && !l.starts_with('#'))
                {
                    return Err(io::Error::other(
                        "empty sparse selection. Use 'sparse-checkout disable' to include all \
                         files",
                    )
                    .into());
                }
                Some(SparseSelection { included })
            },
            None => None,
        };
        let index = self.load_index_read_only()?;
        let tree = super::restore::staged_tree(&index);
        let mut include = Plan::default();
        let mut remove = Vec::new();
        let mut dirty = Vec::new();
        let mut cache = StatCache::load(self.state_dir());
        for (name, entry) in tree.iter() {
            let excluded = next.as_ref().is_some_and(|s| !s.includes(name));
            let formerly_excluded = current.as_ref().is_some_and(|s| !s.includes(name));
            if !excluded && !formerly_excluded {
                continue;
            }
            if crate::util::metadata_component(name).is_some() {
                return Err(RepoError::InvalidPath {
                    path:   name.clone(),
                    reason: "repository metadata is protected".into(),
                });
            }
            let full = self.resolve_worktree_path(name)?;
            if self.is_gone(name)? {
                if !excluded {
                    self.check_restorable(entry)?;
                    include.writes.push((name, entry));
                } else if !formerly_excluded {
                    dirty.push(name.clone());
                }
            } else if excluded {
                let before = Fingerprint::of(&fs::symlink_metadata(&full)?);
                if index
                    .get(name)
                    .is_some_and(|e| e.status != FileStatus::Unchanged)
                    || self.path_state(name, &entry.into(), &mut cache)? != PathState::Clean
                {
                    dirty.push(name.clone());
                    continue;
                }
                self.materialize(entry, &mut VerifyOnly)?;
                remove.push((name, before));
            }
        }
        if !dirty.is_empty() {
            return Err(RepoError::UncommittedChanges(dirty));
        }
        self.apply(&include, &mut cache)?;
        if let Some(text) = patterns {
            fs::create_dir_all(path.parent().unwrap())?;
            replace_file(self.state_dir(), &path, text.as_bytes())?;
        } else if path.try_exists()? {
            fs::remove_file(&path)?;
            sync_directory(path.parent().unwrap());
        }
        self.sparse = next;
        for (name, expected) in remove {
            let full = self.resolve_worktree_path(name)?;
            if Fingerprint::of(&fs::symlink_metadata(full)?) != expected {
                return Err(RepoError::UncommittedChanges(vec![name.clone()]));
            }
            self.remove_tracked_file(name)?;
            cache.forget(name);
        }
        cache.save();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_are_included_recursively() {
        let selection = SparseSelection::parse("/src/\n/media/scene 1/\n").unwrap();
        for path in ["src/main.rs", "src/deep/er/file", "media/scene 1/take.mov"] {
            assert!(selection.includes(path), "{path}");
        }
        for path in ["README", "srcs/a", "other/src/a", "media/scene 2/take.mov"] {
            assert!(!selection.includes(path), "{path}");
        }
    }

    #[test]
    fn the_last_matching_pattern_decides() {
        let selection = SparseSelection::parse("*\n!*.mov\n/hero.mov\n").unwrap();
        assert!(selection.includes("notes.txt"));
        assert!(!selection.includes("day1/a.mov"));
        assert!(selection.includes("hero.mov"));
    }

    #[test]
    fn an_empty_pattern_file_selects_everything() {
        assert!(SparseSelection::parse("\n# nothing here\n").is_none());
    }
}
