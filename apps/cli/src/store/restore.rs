//! Bringing recorded versions back: single files (`restore`) and whole states
//! (`reset`).
//!
//! Unlike switching branches, these operations exist to discard local changes.
//! They still refuse to touch anything they were not asked about, and they
//! check that every version they are about to write is available before they
//! start.

use std::collections::{BTreeMap, BTreeSet};

use super::{
    repository::{CheckoutResult, RepoError, Repository},
    stat_cache::StatCache,
    worktree::{
        relative_to, Discard, OverwriteConflict, OverwriteReason, PathState, Plan, Transition,
    },
};
use crate::{
    core::{Hash, Index, IndexEntry, Manifest},
    util::{metadata_component, normalize_repo_input_path, path_is_within},
};

/// Which files to restore, from where, and what to update.
#[derive(Clone, Copy, Debug)]
pub struct RestoreRequest<'a> {
    /// Files, or folders with everything recorded below them.
    pub paths:    &'a [String],
    /// The commit to take them from. Without one, the staged version is used
    /// for the working tree and the version in `HEAD` for the index.
    pub source:   Option<Hash>,
    /// Update the staged versions.
    pub staged:   bool,
    /// Update the files in the working tree.
    pub worktree: bool,
}

/// What a restore changed.
#[derive(Debug, Default)]
pub struct RestoreResult {
    /// Files written to the working tree.
    pub restored: Vec<String>,
    /// Paths whose staged version changed.
    pub unstaged: Vec<String>,
}

/// How much of the current state a reset replaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetMode {
    /// Only the position of the current branch. Everything that was in the
    /// abandoned commits becomes a staged change.
    Soft,
    /// Also the index. Files stay as they are and differ from the commit.
    Mixed,
    /// Also the files.
    Hard,
}

impl Repository {
    /// Replace the staged or working-tree versions of some files with recorded
    /// ones. Local changes to these files are discarded.
    pub fn restore_paths(&self, request: &RestoreRequest<'_>) -> Result<RestoreResult, RepoError> {
        let _lock = self.lock()?;
        let index = self.load_index()?;
        let source = match request.source {
            Some(commit) => self.manifest_of(&commit)?,
            None if request.staged => self.head_tree()?,
            None => staged_tree(&index),
        };

        let mut selected = BTreeSet::new();
        for spec in request.paths {
            let scope = normalize_repo_input_path(spec)
                .map_err(|reason| RepoError::InvalidPath { path: spec.clone(), reason })?;
            let staged = request.staged.then_some(&index.entries);
            let matching: Vec<&String> = source
                .entries
                .keys()
                .chain(staged.into_iter().flat_map(BTreeMap::keys))
                .filter(|path| path_is_within(path, &scope))
                .collect();
            if matching.is_empty() {
                return Err(RepoError::FileNotFound(spec.clone()));
            }
            selected.extend(matching);
        }

        let mut result = RestoreResult::default();
        if request.worktree {
            result.restored = self.restore_files(&source, &selected)?;
        }
        if request.staged {
            result.unstaged = self.restore_staged(index.clone(), &source, &selected)?;
        }
        Ok(result)
    }

    fn restore_files(
        &self,
        source: &Manifest,
        selected: &BTreeSet<&String>,
    ) -> Result<Vec<String>, RepoError> {
        let mut cache = StatCache::load(self.state_dir());
        let mut plan = Plan::default();
        let mut conflicts = Vec::new();
        for path in selected {
            let Some(entry) = source.get(path) else {
                continue;
            };
            if metadata_component(path).is_some() {
                return Err(RepoError::InvalidPath {
                    path:   path.to_string(),
                    reason: "repository metadata is never written".to_string(),
                });
            }
            match self.path_state(path, &entry.into(), &mut cache)? {
                PathState::Clean => continue,
                PathState::ModeChanged => plan.chmods.push((path, entry)),
                PathState::Missing | PathState::Modified => plan.writes.push((path, entry)),
                PathState::Obstructed => {
                    // A link in place of the file is replaced. A folder is only
                    // removed if it holds nothing.
                    if self.obstruction_clears(path, true, &BTreeSet::new())? {
                        plan.writes.push((path, entry));
                    } else {
                        conflicts.push(OverwriteConflict {
                            path:   path.to_string(),
                            reason: OverwriteReason::Obstructed,
                        });
                    }
                },
            }
            self.check_restorable(entry)?;
        }
        if !conflicts.is_empty() {
            return Err(RepoError::WouldOverwrite(conflicts));
        }
        self.apply(&plan, &mut cache)?;
        cache.save();
        let mut restored: Vec<String> = plan
            .writes
            .iter()
            .chain(&plan.chmods)
            .map(|(path, _)| path.to_string())
            .collect();
        restored.sort();
        Ok(restored)
    }

    fn restore_staged(
        &self,
        mut index: Index,
        source: &Manifest,
        selected: &BTreeSet<&String>,
    ) -> Result<Vec<String>, RepoError> {
        let state = |index: &Index, path: &str| {
            index
                .get(path)
                .map(|entry| (entry.status, entry.content_hash, entry.manifest_mode()))
        };
        let before = index.clone();
        for path in selected {
            match source.get(path) {
                Some(entry) => index.stage(IndexEntry::from_manifest_entry(entry)),
                None => {
                    index.unstage(path);
                },
            }
        }
        let index = relative_to(index, &self.head_tree()?);
        let changed: Vec<String> = selected
            .iter()
            .filter(|path| state(&before, path) != state(&index, path))
            .map(|path| path.to_string())
            .collect();
        if !changed.is_empty() {
            self.save_index(&index)?;
        }
        Ok(changed)
    }

    /// Move the current branch to `commit`, replacing as much of the current
    /// state as `mode` says.
    ///
    /// A hard reset keeps files that no commit has ever contained: they become
    /// untracked instead of being deleted.
    pub fn reset(
        &self,
        commit: &Hash,
        mode: ResetMode,
        action: &str,
    ) -> Result<CheckoutResult, RepoError> {
        let _lock = self.lock()?;
        let target = self.manifest_of(commit)?;
        let step = self.operation()?.filter(|step| step.applying.is_some());
        let result = match mode {
            ResetMode::Soft => {
                if let Some(step) = step {
                    return Err(RepoError::OperationInProgress(step.kind));
                }
                CheckoutResult::default()
            },
            ResetMode::Mixed => {
                self.save_index(&Self::index_for(&target, Some(*commit)))?;
                CheckoutResult::default()
            },
            ResetMode::Hard => {
                // A merge that stopped has already placed files of the other
                // side, which are recorded there and can go.
                let placed = match &step {
                    Some(step) => self.objects().load_manifest(&step.tree)?,
                    None => self.head_tree()?,
                };
                self.transition(&Transition {
                    from:    &placed,
                    to:      &target,
                    head:    (Some(*commit), &target),
                    discard: Discard::Everything,
                    inspect: &BTreeSet::new(),
                })?
            },
        };
        self.move_head(commit, action)?;
        if mode != ResetMode::Soft {
            self.end_step()?;
        }
        Ok(result)
    }
}

/// The tree that a commit of `index` records.
pub(crate) fn staged_tree(index: &Index) -> Manifest {
    let mut tree = Manifest::new();
    for entry in index.entries.values() {
        if entry.status != crate::core::FileStatus::Deleted {
            tree.add(entry.to_manifest_entry());
        }
    }
    tree
}
