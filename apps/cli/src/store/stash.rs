//! Setting local changes aside and bringing them back.
//!
//! A stash records two complete trees: what was staged and what the tracked
//! files contained. Nothing in the working tree is touched before both are
//! stored, so an interrupted `stash push` cannot lose anything. Bringing
//! changes back is a three-way merge with the commit they were based on, which
//! lets them be applied on top of a different commit.

use std::{collections::BTreeSet, fs, io, path::PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{
    atomic::replace_file,
    repository::{CheckoutResult, RepoError, Repository},
    restore::staged_tree,
    tree_merge::MergeLabels,
    worktree::{relative_to, same_version, Discard, Transition},
};
use crate::core::{Hash, Manifest, ManifestEntry};

/// Changes that were set aside.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StashEntry {
    /// Unique identifier for this stash.
    pub id:                u64,
    /// When the stash was created.
    pub timestamp:         DateTime<Utc>,
    /// User-provided message (optional).
    pub message:           Option<String>,
    /// The commit HEAD was at when stash was created.
    pub base_commit:       Option<Hash>,
    /// The branch that was active when stash was created.
    pub branch:            Option<String>,
    /// Manifest hash for the stashed index state.
    pub index_manifest:    Hash,
    /// Manifest hash for the stashed working tree state.
    pub worktree_manifest: Hash,
    /// Whether the manifests are complete trees. Versions before 0.2 recorded
    /// only the files that they noticed had changed.
    #[serde(default)]
    pub complete:          bool,
}

/// All stashes of a repository, newest first.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StashList {
    pub entries: Vec<StashEntry>,
    /// Next ID to assign.
    pub next_id: u64,
}

/// The complete trees that a stash stands for.
pub struct StashedTrees {
    /// The commit the changes were based on.
    pub base:     Manifest,
    /// What was staged.
    pub index:    Manifest,
    /// What the tracked files contained.
    pub worktree: Manifest,
}

impl Repository {
    fn stash_path(&self) -> PathBuf {
        self.dits_dir().join("stash.json")
    }

    /// Everything that is stashed.
    pub fn stashes(&self) -> Result<StashList, RepoError> {
        match fs::read(self.stash_path()) {
            Ok(data) => Ok(serde_json::from_slice(&data)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(StashList::default()),
            Err(error) => Err(error.into()),
        }
    }

    fn save_stashes(&self, stashes: &StashList) -> Result<(), RepoError> {
        let data = serde_json::to_vec_pretty(stashes)?;
        Ok(replace_file(self.dits_dir(), &self.stash_path(), &data)?)
    }

    /// Set all changes to tracked files aside and return to `HEAD`. Untracked
    /// files stay where they are. Returns `None` if there is nothing to stash.
    pub fn stash_push(&self, message: Option<&str>) -> Result<Option<StashEntry>, RepoError> {
        let _lock = self.lock()?;
        self.ensure_no_operation()?;
        let head = self.head()?.ok_or(RepoError::NoCommits)?;
        let head_tree = self.manifest_of(&head)?;
        let index = staged_tree(&self.load_index()?);
        let worktree = self.snapshot_tracked()?;
        if same_tree(&index, &head_tree) && same_tree(&worktree, &head_tree) {
            return Ok(None);
        }

        let mut stashes = self.stashes()?;
        let entry = StashEntry {
            id:                stashes.next_id,
            timestamp:         Utc::now(),
            message:           message.map(str::to_string),
            base_commit:       Some(head),
            branch:            self.current_branch()?,
            index_manifest:    self.objects().store_manifest(&index)?,
            worktree_manifest: self.objects().store_manifest(&worktree)?,
            complete:          true,
        };
        stashes.next_id += 1;
        stashes.entries.insert(0, entry.clone());
        self.save_stashes(&stashes)?;

        self.transition(&Transition {
            from:    &worktree,
            to:      &head_tree,
            head:    (Some(head), &head_tree),
            // The staged versions are safe in the stash. Files are only
            // replaced if they still hold what was just recorded.
            discard: Discard::Staged,
            inspect: &BTreeSet::new(),
        })?;
        Ok(Some(entry))
    }

    fn stash_at(&self, position: usize) -> Result<StashEntry, RepoError> {
        self.stashes()?
            .entries
            .into_iter()
            .nth(position)
            .ok_or(RepoError::NoSuchStash(position))
    }

    /// The trees recorded by a stash.
    pub fn stashed_trees(&self, stash: &StashEntry) -> Result<StashedTrees, RepoError> {
        let base = match &stash.base_commit {
            Some(commit) => self.manifest_of(commit)?,
            None => Manifest::new(),
        };
        let index = self.objects().load_manifest(&stash.index_manifest)?;
        let worktree = self.objects().load_manifest(&stash.worktree_manifest)?;
        if stash.complete {
            return Ok(StashedTrees { base, index, worktree });
        }
        let index = overlay(&base, &base, &index);
        let worktree = overlay(&index, &base, &worktree);
        Ok(StashedTrees { base, index, worktree })
    }

    /// Bring stashed changes back into the working tree and the index.
    ///
    /// Refuses, changing nothing, if they conflict with commits made since or
    /// with uncommitted work.
    pub fn stash_apply(&self, position: usize) -> Result<CheckoutResult, RepoError> {
        let _lock = self.lock()?;
        self.ensure_no_operation()?;
        self.ensure_nothing_staged()?;
        let stash = self.stash_at(position)?;
        let stashed = self.stashed_trees(&stash)?;
        let head = self.head()?.ok_or(RepoError::NoCommits)?;
        let head_tree = self.manifest_of(&head)?;

        let labels = MergeLabels { ours: "HEAD", theirs: "stash" };
        let files = self.merge_trees(&stashed.base, &head_tree, &stashed.worktree, labels)?;
        if !files.conflicts.is_empty() {
            return Err(RepoError::StashConflicts(files.conflicts.into_keys().collect()));
        }
        let result = self.transition(&Transition {
            from:    &head_tree,
            to:      &files.tree,
            head:    (Some(head), &head_tree),
            discard: Discard::Nothing,
            inspect: &BTreeSet::new(),
        })?;

        // Return to the same split between staged and unstaged changes. Where
        // the staged part does not fit the new commit, the file stays unstaged.
        let staged = self.merge_trees(&stashed.base, &head_tree, &stashed.index, labels)?;
        let mut tree = staged.tree;
        for path in staged.conflicts.keys() {
            match head_tree.get(path) {
                Some(entry) => tree.add(entry.clone()),
                None => {
                    tree.remove(path);
                },
            }
        }
        let index = Self::index_for(&tree, Some(head));
        self.save_index(&relative_to(index, &head_tree))?;
        Ok(result)
    }

    /// Bring stashed changes back and forget the stash.
    pub fn stash_pop(&self, position: usize) -> Result<CheckoutResult, RepoError> {
        let _lock = self.lock()?;
        let result = self.stash_apply(position)?;
        self.stash_drop(position)?;
        Ok(result)
    }

    /// Forget a stash.
    pub fn stash_drop(&self, position: usize) -> Result<StashEntry, RepoError> {
        let _lock = self.lock()?;
        let mut stashes = self.stashes()?;
        if position >= stashes.entries.len() {
            return Err(RepoError::NoSuchStash(position));
        }
        let dropped = stashes.entries.remove(position);
        self.save_stashes(&stashes)?;
        Ok(dropped)
    }

    /// Forget all stashes. Returns how many there were.
    pub fn stash_clear(&self) -> Result<usize, RepoError> {
        let _lock = self.lock()?;
        let mut stashes = self.stashes()?;
        let count = stashes.entries.len();
        if count > 0 {
            stashes.entries.clear();
            self.save_stashes(&stashes)?;
        }
        Ok(count)
    }
}

/// `tree` with the files of `changes` replaced.
///
/// Older versions dropped the mode of a stashed file and how it is stored.
/// Where the content is the one recorded in `base`, that record is complete.
fn overlay(tree: &Manifest, base: &Manifest, changes: &Manifest) -> Manifest {
    let mut result = tree.clone();
    for (path, entry) in changes.iter() {
        let entry = match base.get(path) {
            Some(known) if known.content_hash == entry.content_hash => known.clone(),
            Some(known) => ManifestEntry { mode: known.mode, ..entry.clone() },
            None => entry.clone(),
        };
        result.add(entry);
    }
    result
}

fn same_tree(left: &Manifest, right: &Manifest) -> bool {
    left.len() == right.len()
        && left.iter().all(|(path, entry)| {
            right
                .get(path)
                .is_some_and(|other| same_version(entry, other))
        })
}
