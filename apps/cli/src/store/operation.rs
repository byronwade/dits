//! Merge, cherry-pick, and rebase, including the state between "it stopped at a
//! conflict" and "it is finished".
//!
//! All three combine recorded trees and create commits. None of that needs file
//! content, so a whole sequence is computed inside the object store first and
//! the working tree is updated once, at the end or where the sequence stops.
//! Rebasing fifty commits that each touched a terabyte file therefore writes
//! that file at most once.
//!
//! When a decision is needed, everything required to finish or undo the
//! operation is saved in `operation.json` *before* the working tree changes.
//! The file is working state of one checkout. It never becomes part of a
//! commit.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::{
    atomic::replace_file,
    materialize::{ContentSink, StagedFile},
    repository::{CheckoutResult, RepoError, Repository},
    stat_cache::StatCache,
    tree_merge::{ConflictKind, MergeLabels, TreeConflict, TreeMerge},
    worktree::{same_version, Discard, OverwritePolicy, Transition},
};
use crate::core::{
    Author, Commit, FileMode, FileStatus, Hash, Index, IndexEntry, Manifest, ManifestEntry,
};

const OPERATION_FILE: &str = "operation.json";
const OPERATION_VERSION: u32 = 1;

/// Operations that can stop and wait for a decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OperationKind {
    /// Combine another branch with the current one.
    Merge,
    /// Repeat individual commits on the current branch.
    CherryPick,
    /// Repeat the current branch's commits on top of another commit.
    Rebase,
}

impl OperationKind {
    /// The command that starts, continues, and aborts it.
    pub fn command(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::CherryPick => "cherry-pick",
            Self::Rebase => "rebase",
        }
    }
}

/// An operation waiting for conflicts to be resolved.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Operation {
    version:       u32,
    /// What is being done.
    pub kind:      OperationKind,
    /// Branch that was checked out when it began.
    pub branch:    Option<String>,
    /// Commit that was checked out when it began. Aborting returns here.
    pub start:     Hash,
    /// The commit being combined with `HEAD`, until its result is committed.
    pub applying:  Option<Hash>,
    /// Message for the resulting commit.
    pub message:   String,
    /// Commits to apply afterwards, oldest first.
    pub remaining: VecDeque<Hash>,
    /// Tree that was placed in the working tree when the operation stopped.
    pub tree:      Hash,
    /// Paths that still need a decision.
    pub conflicts: BTreeMap<String, TreeConflict>,
    /// Paths that needed a decision and got one.
    resolved:      BTreeSet<String>,
}

/// How an operation ended.
#[derive(Debug)]
pub enum Outcome {
    /// Everything was already included.
    UpToDate,
    /// The current branch simply moved forward.
    FastForward {
        /// The commit it moved to.
        commit:   Hash,
        /// What changed in the working tree.
        checkout: CheckoutResult,
    },
    /// The operation finished.
    Finished(Applied),
    /// A decision is needed. See [`Repository::operation`].
    Stopped {
        /// The state to resolve, continue, or abort.
        operation: Box<Operation>,
        /// What was completed before it stopped.
        applied:   Applied,
    },
}

/// Commits created by an operation.
#[derive(Debug, Default)]
pub struct Applied {
    /// New commits, oldest first.
    pub commits:  Vec<Commit>,
    /// Commits left out because their changes were already present.
    pub skipped:  Vec<Hash>,
    /// What changed in the working tree.
    pub checkout: CheckoutResult,
}

/// Which side of a conflict to keep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// The version that was already checked out.
    Ours,
    /// The version being merged in.
    Theirs,
}

/// A cherry-pick or rebase that can run without further decisions for now.
struct Sequence {
    kind:      OperationKind,
    branch:    Option<String>,
    start:     Hash,
    remaining: VecDeque<Hash>,
}

impl Operation {
    /// Read the state in a working tree's state directory.
    pub(crate) fn load(state_dir: &Path) -> Result<Option<Self>, RepoError> {
        let data = match fs::read(state_dir.join(OPERATION_FILE)) {
            Ok(data) => data,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let operation: Self = serde_json::from_slice(&data)
            .map_err(|error| RepoError::BadOperation(error.to_string()))?;
        if operation.version != OPERATION_VERSION {
            return Err(RepoError::BadOperation(format!(
                "it was written by a different version of Dits (format {})",
                operation.version
            )));
        }
        for path in operation.conflicts.keys().chain(&operation.resolved) {
            crate::util::validate_repo_relative_path(path)
                .map_err(|reason| RepoError::InvalidPath { path: path.clone(), reason })?;
        }
        Ok(Some(operation))
    }
}

impl Repository {
    fn operation_path(&self) -> PathBuf {
        self.state_dir().join(OPERATION_FILE)
    }

    /// The operation that is waiting for a decision, if any.
    pub fn operation(&self) -> Result<Option<Operation>, RepoError> {
        Operation::load(self.state_dir())
    }

    fn save_operation(&self, operation: &Operation) -> Result<(), RepoError> {
        let json = serde_json::to_vec_pretty(operation)
            .map_err(|error| RepoError::BadOperation(error.to_string()))?;
        Ok(replace_file(self.state_dir(), &self.operation_path(), &json)?)
    }

    pub(crate) fn clear_operation(&self) -> Result<(), RepoError> {
        match fs::remove_file(self.operation_path()) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// Refuse to start something new while an operation is unfinished.
    pub(crate) fn ensure_no_operation(&self) -> Result<(), RepoError> {
        match self.operation()? {
            Some(operation) => Err(RepoError::OperationInProgress(operation.kind)),
            None => Ok(()),
        }
    }

    pub(crate) fn ensure_nothing_staged(&self) -> Result<(), RepoError> {
        let staged: Vec<String> = self
            .load_index()?
            .entries
            .into_iter()
            .filter(|(_, entry)| entry.status != FileStatus::Unchanged)
            .map(|(path, _)| path)
            .collect();
        if staged.is_empty() {
            Ok(())
        } else {
            Err(RepoError::UncommittedChanges(staged))
        }
    }

    // ---------------------------------------------------------------- history

    /// Every commit reachable from `start`, including itself.
    pub fn ancestors(&self, start: &Hash) -> Result<HashSet<Hash>, RepoError> {
        let mut seen = HashSet::from([*start]);
        let mut queue = vec![*start];
        while let Some(hash) = queue.pop() {
            for parent in self.objects().load_commit(&hash)?.all_parents() {
                if seen.insert(parent) {
                    queue.push(parent);
                }
            }
        }
        Ok(seen)
    }

    /// The best common ancestors of two commits: those that are not themselves
    /// ancestors of another common ancestor. There can be several after
    /// branches were merged into each other in both directions.
    pub fn merge_bases(&self, left: &Hash, right: &Hash) -> Result<Vec<Hash>, RepoError> {
        let left = self.ancestors(left)?;
        let common: BTreeSet<Hash> = self
            .ancestors(right)?
            .into_iter()
            .filter(|hash| left.contains(hash))
            .collect();
        // Common ancestors are closed under "parent of", so every one that is
        // not best is the direct parent of another.
        let mut superseded = HashSet::new();
        for hash in &common {
            superseded.extend(self.objects().load_commit(hash)?.all_parents());
        }
        Ok(common
            .into_iter()
            .filter(|hash| !superseded.contains(hash))
            .collect())
    }

    /// The tree both sides started from. Several bases are merged into one;
    /// paths they disagree about are left out, which turns a doubtful automatic
    /// resolution into a conflict.
    fn base_tree(&self, bases: &[Hash]) -> Result<Manifest, RepoError> {
        let Some((first, others)) = bases.split_first() else {
            return Ok(Manifest::new());
        };
        let mut tree = self.manifest_of(first)?;
        for other in others {
            let nested = self.base_tree(&self.merge_bases(first, other)?)?;
            let labels = MergeLabels { ours: "base", theirs: "base" };
            let merge = self.merge_trees(&nested, &tree, &self.manifest_of(other)?, labels)?;
            tree = merge.tree;
            for path in merge.conflicts.keys() {
                tree.remove(path);
            }
        }
        Ok(tree)
    }

    // ------------------------------------------------------------------ merge

    /// Merge `theirs` into the current branch.
    pub fn merge(
        &self,
        theirs: &Hash,
        their_name: &str,
        message: &str,
    ) -> Result<Outcome, RepoError> {
        let _lock = self.lock()?;
        self.ensure_no_operation()?;
        let ours = self.head()?.ok_or(RepoError::NoCommits)?;
        let bases = self.merge_bases(&ours, theirs)?;
        if bases.contains(theirs) {
            return Ok(Outcome::UpToDate);
        }
        if bases.contains(&ours) {
            let checkout = self.move_worktree_to(theirs, OverwritePolicy::Preserve)?;
            self.move_head(theirs, &format!("merge {their_name}: fast-forward"))?;
            return Ok(Outcome::FastForward { commit: *theirs, checkout });
        }
        self.ensure_nothing_staged()?;

        let branch = self.current_branch()?;
        let our_tree = self.manifest_of(&ours)?;
        let labels =
            MergeLabels { ours: branch.as_deref().unwrap_or("HEAD"), theirs: their_name };
        let merge = self.merge_trees(
            &self.base_tree(&bases)?,
            &our_tree,
            &self.manifest_of(theirs)?,
            labels,
        )?;
        if !merge.conflicts.is_empty() {
            let operation = Operation {
                version: OPERATION_VERSION,
                kind: OperationKind::Merge,
                branch,
                start: ours,
                applying: Some(*theirs),
                message: message.to_string(),
                remaining: VecDeque::new(),
                tree: self.objects().store_manifest(&merge.tree)?,
                conflicts: merge.conflicts.clone(),
                resolved: BTreeSet::new(),
            };
            let checkout = self.stop_at(&operation, &merge, &our_tree, (ours, &our_tree))?;
            return Ok(Outcome::Stopped {
                operation: Box::new(operation),
                applied:   Applied { checkout, ..Applied::default() },
            });
        }

        let commit = Commit::new_merge(
            ours,
            vec![*theirs],
            self.objects().store_manifest(&merge.tree)?,
            message,
            Author::from_env(),
        );
        self.objects().store_commit(&commit)?;
        let checkout = self.transition(&Transition {
            from:    &our_tree,
            to:      &merge.tree,
            head:    (Some(commit.hash), &merge.tree),
            discard: Discard::Nothing,
            inspect: &BTreeSet::new(),
        })?;
        self.move_head(&commit.hash, &format!("merge {their_name}"))?;
        Ok(Outcome::Finished(Applied { commits: vec![commit], skipped: Vec::new(), checkout }))
    }

    /// Save the operation, then show its conflicts in the working tree.
    fn stop_at(
        &self,
        operation: &Operation,
        merge: &TreeMerge,
        from: &Manifest,
        (head, head_tree): (Hash, &Manifest),
    ) -> Result<CheckoutResult, RepoError> {
        let conflicted: BTreeSet<String> = merge.conflicts.keys().cloned().collect();
        self.save_operation(operation)?;
        let result = self.transition(&Transition {
            from,
            to: &merge.tree,
            head: (Some(head), head_tree),
            discard: Discard::Nothing,
            inspect: &conflicted,
        });
        // A refused transition has not changed anything, so there is nothing to
        // continue or abort. An interrupted one can still be aborted.
        if let Err(error) = &result {
            if !matches!(error, RepoError::TransitionInterrupted(_)) {
                self.clear_operation()?;
            }
        }
        let checkout = result?;

        for (path, conflict) in &merge.conflicts {
            if let Some(marked) = &conflict.marked {
                let executable = conflict
                    .ours
                    .as_ref()
                    .is_some_and(|entry| entry.mode == FileMode::Executable);
                let mut file = StagedFile::create(&self.resolve_worktree_path(path)?)?;
                file.append(marked)?;
                file.publish(executable)?;
            }
        }
        Ok(checkout)
    }

    // ------------------------------------------------- cherry-pick and rebase

    /// Repeat `commits` on top of the current branch.
    pub fn cherry_pick(&self, commits: &[Hash]) -> Result<Outcome, RepoError> {
        let _lock = self.lock()?;
        self.ensure_no_operation()?;
        self.ensure_nothing_staged()?;
        let start = self.head()?.ok_or(RepoError::NoCommits)?;
        self.run(
            Sequence {
                kind: OperationKind::CherryPick,
                branch: self.current_branch()?,
                start,
                remaining: commits.iter().copied().collect(),
            },
            &self.manifest_of(&start)?,
            start,
        )
    }

    /// Bring the changes of one commit into the working tree and index without
    /// committing them. Refuses, changing nothing, if there are conflicts.
    pub fn apply_commit(&self, commit: &Hash) -> Result<CheckoutResult, RepoError> {
        let _lock = self.lock()?;
        self.ensure_no_operation()?;
        self.ensure_nothing_staged()?;
        let head = self.head()?.ok_or(RepoError::NoCommits)?;
        let ours = self.manifest_of(&head)?;
        let merge = self.reapply(commit, &ours)?;
        if !merge.conflicts.is_empty() {
            return Err(RepoError::UnresolvedConflicts(merge.conflicts.into_keys().collect()));
        }
        self.transition(&Transition {
            from:    &ours,
            to:      &merge.tree,
            head:    (Some(head), &ours),
            discard: Discard::Nothing,
            inspect: &BTreeSet::new(),
        })
    }

    /// Repeat the current branch's commits that `upstream` does not contain on
    /// top of `onto`.
    pub fn rebase(&self, upstream: &Hash, onto: &Hash) -> Result<Outcome, RepoError> {
        let _lock = self.lock()?;
        self.ensure_no_operation()?;
        let start = self.head()?.ok_or(RepoError::NoCommits)?;
        let remaining = self.commits_missing_from(upstream, &start)?;
        if remaining.is_empty() && self.ancestors(onto)?.contains(&start) && *onto != start {
            // Nothing of our own: rebasing is catching up.
            let checkout = self.move_worktree_to(onto, OverwritePolicy::Preserve)?;
            self.move_head(onto, "rebase: fast-forward")?;
            return Ok(Outcome::FastForward { commit: *onto, checkout });
        }
        if remaining.is_empty() || self.is_linear_from(onto, &remaining)? {
            return Ok(Outcome::UpToDate);
        }

        // Later steps can touch files that earlier ones did not, so require a
        // clean start instead of failing somewhere in the middle.
        let status = self.status()?;
        if !status.is_clean() {
            let mut changed: Vec<String> = status
                .staged_new
                .into_iter()
                .chain(status.staged_modified)
                .chain(status.staged_deleted)
                .chain(status.staged_type_changed)
                .chain(status.staged_mode_changed)
                .chain(status.staged_renamed.into_iter().map(|(_, to)| to))
                .chain(status.modified)
                .chain(status.deleted)
                .chain(status.unstaged_renamed.into_iter().map(|(from, _)| from))
                .collect();
            changed.sort();
            changed.dedup();
            return Err(RepoError::UncommittedChanges(changed));
        }
        self.run(
            Sequence {
                kind: OperationKind::Rebase,
                branch: self.current_branch()?,
                start,
                remaining,
            },
            &self.manifest_of(&start)?,
            *onto,
        )
    }

    /// Commits reachable from `head` but not from `upstream`, parents first.
    /// Merge commits are left out: the commits they brought in are included,
    /// and repeating those reproduces the merge's effect in a straight line.
    fn commits_missing_from(
        &self,
        upstream: &Hash,
        head: &Hash,
    ) -> Result<VecDeque<Hash>, RepoError> {
        let included = self.ancestors(upstream)?;
        let mut commits: HashMap<Hash, Vec<Hash>> = HashMap::new();
        let mut order = VecDeque::new();
        // Depth-first with an explicit stack; history can be very long.
        let mut stack = vec![(*head, false)];
        while let Some((hash, parents_done)) = stack.pop() {
            if included.contains(&hash) {
                continue;
            }
            if parents_done {
                if commits[&hash].len() <= 1 {
                    order.push_back(hash);
                }
                continue;
            }
            if commits.contains_key(&hash) {
                continue;
            }
            let parents = self.objects().load_commit(&hash)?.all_parents();
            stack.push((hash, true));
            // Pushed in reverse so the first parent's history comes first.
            stack.extend(parents.iter().rev().map(|parent| (*parent, false)));
            commits.insert(hash, parents);
        }
        Ok(order)
    }

    /// Whether `commits` already form a straight line on top of `onto`.
    fn is_linear_from(&self, onto: &Hash, commits: &VecDeque<Hash>) -> Result<bool, RepoError> {
        let mut parent = *onto;
        for hash in commits {
            let commit = self.objects().load_commit(hash)?;
            if commit.parent != Some(parent) || commit.is_merge() {
                return Ok(false);
            }
            parent = *hash;
        }
        Ok(self.head()? == Some(parent))
    }

    /// Combine what `commit` changed with `tree`.
    fn reapply(&self, commit: &Hash, tree: &Manifest) -> Result<TreeMerge, RepoError> {
        let original = self.objects().load_commit(commit)?;
        let before = match &original.parent {
            Some(parent) => self.manifest_of(parent)?,
            None => Manifest::new(),
        };
        let after = self.objects().load_manifest(&original.manifest)?;
        let theirs = format!("{} ({})", original.short_hash(), summary(&original.message));
        self.merge_trees(&before, tree, &after, MergeLabels { ours: "HEAD", theirs: &theirs })
    }

    /// Apply a sequence of commits on top of `tip`, starting from a working
    /// tree that holds `worktree`.
    fn run(
        &self,
        mut sequence: Sequence,
        worktree: &Manifest,
        mut tip: Hash,
    ) -> Result<Outcome, RepoError> {
        let mut applied = Applied::default();
        let mut tree = self.manifest_of(&tip)?;
        while let Some(next) = sequence.remaining.pop_front() {
            let original = self.objects().load_commit(&next)?;
            let message = match sequence.kind {
                OperationKind::CherryPick => {
                    format!("{}\n\n(cherry picked from commit {next})", original.message)
                },
                _ => original.message.clone(),
            };
            let merge = self.reapply(&next, &tree)?;
            if !merge.conflicts.is_empty() {
                let operation = Operation {
                    version: OPERATION_VERSION,
                    kind: sequence.kind,
                    branch: sequence.branch.clone(),
                    start: sequence.start,
                    applying: Some(next),
                    message,
                    remaining: sequence.remaining,
                    tree: self.objects().store_manifest(&merge.tree)?,
                    conflicts: merge.conflicts.clone(),
                    resolved: BTreeSet::new(),
                };
                applied.checkout = self.stop_at(&operation, &merge, worktree, (tip, &tree))?;
                match operation.kind {
                    OperationKind::Rebase => {
                        self.detach_head(&tip, "rebase: stopped at a conflict")?;
                    },
                    _ => self.move_head(&tip, "cherry-pick: stopped at a conflict")?,
                }
                return Ok(Outcome::Stopped { operation: Box::new(operation), applied });
            }
            if same_tree(&merge.tree, &tree) {
                applied.skipped.push(next);
                continue;
            }
            let commit = original.reapplied(
                tip,
                self.objects().store_manifest(&merge.tree)?,
                message,
                Author::from_env(),
            );
            self.objects().store_commit(&commit)?;
            tip = commit.hash;
            tree = merge.tree;
            applied.commits.push(commit);
        }

        applied.checkout = self.transition(&Transition {
            from:    worktree,
            to:      &tree,
            head:    (Some(tip), &tree),
            discard: Discard::Nothing,
            inspect: &BTreeSet::new(),
        })?;
        match (&sequence.branch, sequence.kind) {
            (Some(branch), OperationKind::Rebase) => {
                self.move_branch(branch, &tip, "rebase: finished")?;
                self.attach_head(branch, "rebase: finished")?;
            },
            (_, kind) => self.move_head(&tip, &format!("{}: finished", kind.command()))?,
        }
        self.clear_operation()?;
        Ok(Outcome::Finished(applied))
    }

    // --------------------------------------------- continue, skip, and abort

    fn unfinished(&self, kind: OperationKind) -> Result<Operation, RepoError> {
        match self.operation()? {
            Some(operation) if operation.kind == kind => Ok(operation),
            Some(operation) => Err(RepoError::OperationInProgress(operation.kind)),
            None => Err(RepoError::NoOperation(kind)),
        }
    }

    /// Commit the resolved conflicts and carry on.
    pub fn continue_operation(&self, kind: OperationKind) -> Result<Outcome, RepoError> {
        let _lock = self.lock()?;
        let operation = self.unfinished(kind)?;
        let mut before = Applied::default();
        if let Some(applying) = operation.applying {
            match self.commit(&operation.message) {
                Ok(commit) => before.commits.push(commit),
                // The resolution kept our version of everything.
                Err(RepoError::NothingToCommit) => {
                    before.skipped.push(applying);
                    self.clear_operation()?;
                },
                Err(error) => return Err(error),
            }
        }
        if kind == OperationKind::Merge {
            return Ok(Outcome::Finished(before));
        }
        self.resume(operation, before)
    }

    /// Leave out the commit that conflicted and carry on with the next one.
    pub fn skip_commit(&self, kind: OperationKind) -> Result<Outcome, RepoError> {
        let _lock = self.lock()?;
        let operation = self.unfinished(kind)?;
        let head = self.head()?.ok_or(RepoError::NoCommits)?;
        self.undo(&operation, &head)?;
        let skipped = operation.applying.into_iter().collect();
        self.resume(operation, Applied { skipped, ..Applied::default() })
    }

    fn resume(&self, operation: Operation, before: Applied) -> Result<Outcome, RepoError> {
        let tip = self.head()?.ok_or(RepoError::NoCommits)?;
        let sequence = Sequence {
            kind:      operation.kind,
            branch:    operation.branch,
            start:     operation.start,
            remaining: operation.remaining,
        };
        let join = |applied: Applied| Applied {
            commits:  before.commits.into_iter().chain(applied.commits).collect(),
            skipped:  before.skipped.into_iter().chain(applied.skipped).collect(),
            checkout: applied.checkout,
        };
        Ok(match self.run(sequence, &self.manifest_of(&tip)?, tip)? {
            Outcome::Finished(applied) => Outcome::Finished(join(applied)),
            Outcome::Stopped { operation, applied } => {
                Outcome::Stopped { operation, applied: join(applied) }
            },
            other => other,
        })
    }

    /// Return to the state before the operation began.
    ///
    /// Only files the operation itself changed are reset. Local edits to other
    /// files, which it tolerated when it started, are kept.
    pub fn abort_operation(&self, kind: OperationKind) -> Result<CheckoutResult, RepoError> {
        let _lock = self.lock()?;
        let operation = self.unfinished(kind)?;
        let result = self.undo(&operation, &operation.start)?;
        let action = format!("{}: aborted", kind.command());
        match &operation.branch {
            Some(branch) => {
                self.move_branch(branch, &operation.start, &action)?;
                self.attach_head(branch, &action)?;
            },
            None => self.detach_head(&operation.start, &action)?,
        }
        self.clear_operation()?;
        Ok(result)
    }

    /// Take the operation's own changes out of the working tree again.
    fn undo(&self, operation: &Operation, target: &Hash) -> Result<CheckoutResult, RepoError> {
        let placed = if operation.applying.is_some() {
            self.objects().load_manifest(&operation.tree)?
        } else {
            self.head_tree()?
        };
        let target_tree = self.manifest_of(target)?;
        let mut touched: BTreeSet<String> = placed
            .entries
            .keys()
            .chain(target_tree.entries.keys())
            .filter(|path| match (placed.get(path), target_tree.get(path)) {
                (Some(left), Some(right)) => !same_version(left, right),
                _ => true,
            })
            .cloned()
            .collect();
        touched.extend(operation.conflicts.keys().cloned());
        touched.extend(operation.resolved.iter().cloned());
        self.transition(&Transition {
            from:    &placed,
            to:      &target_tree,
            head:    (Some(*target), &target_tree),
            discard: Discard::Only(&touched),
            inspect: &BTreeSet::new(),
        })
    }

    // -------------------------------------------------------------- conflicts

    /// Note that the user staged a decision for these conflicting paths.
    pub(crate) fn mark_resolved<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), RepoError> {
        let Some(mut operation) = self.operation()? else {
            return Ok(());
        };
        let mut changed = false;
        for path in paths {
            if operation.conflicts.remove(path).is_some() {
                operation.resolved.insert(path.to_string());
                changed = true;
            }
        }
        if changed {
            self.save_operation(&operation)?;
        }
        Ok(())
    }

    /// Settle conflicts by taking one side's version, in the working tree and
    /// in the index. Returns the settled paths.
    pub fn resolve_conflicts(
        &self,
        paths: &[String],
        side: Side,
    ) -> Result<Vec<String>, RepoError> {
        let _lock = self.lock()?;
        let operation = self.operation()?.ok_or(RepoError::NoConflicts)?;
        let mut chosen = Vec::new();
        for spec in paths {
            let spec = crate::util::normalize_repo_input_path(spec)
                .map_err(|reason| RepoError::InvalidPath { path: spec.clone(), reason })?;
            let before = chosen.len();
            for (path, conflict) in &operation.conflicts {
                if crate::util::path_is_within(path, &spec) {
                    let version = match side {
                        Side::Ours => &conflict.ours,
                        Side::Theirs => &conflict.theirs,
                    };
                    if conflict.kind == ConflictKind::FileAndDirectory && version.is_some() {
                        return Err(RepoError::InvalidPath {
                            path:   path.clone(),
                            reason: "a file and a directory compete for this path; move one of \
                                     them first"
                                .to_string(),
                        });
                    }
                    chosen.push((path.clone(), version.clone()));
                }
            }
            if chosen.len() == before {
                return Err(RepoError::FileNotFound(format!("{spec} (no unresolved conflict)")));
            }
        }

        for (_, version) in &chosen {
            if let Some(entry) = version {
                self.check_restorable(entry)?;
            }
        }
        let head_tree = self.head_tree()?;
        let mut index = self.load_index()?;
        let mut cache = StatCache::load(self.state_dir());
        for (path, version) in &chosen {
            match version {
                Some(entry) => {
                    self.write_tracked_file(path, entry)?;
                    index.stage(IndexEntry::from_manifest_entry(entry));
                },
                None => {
                    self.remove_tracked_file(path)?;
                    index.unstage(path);
                },
            }
            cache.forget(path);
        }
        let index: Index = super::worktree::relative_to(index, &head_tree);
        self.save_index(&index)?;
        cache.save();
        self.mark_resolved(chosen.iter().map(|(path, _)| path.as_str()))?;
        Ok(chosen.into_iter().map(|(path, _)| path).collect())
    }

    /// What a commit made now has to record beyond the tree.
    pub(crate) fn commit_context(&self) -> Result<Option<Operation>, RepoError> {
        let Some(operation) = self.operation()? else {
            return Ok(None);
        };
        if operation.conflicts.is_empty() {
            Ok(Some(operation))
        } else {
            Err(RepoError::UnresolvedConflicts(operation.conflicts.into_keys().collect()))
        }
    }

    /// Note that the commit at which the operation stopped has been dealt with,
    /// either by committing a result or by discarding it.
    pub(crate) fn end_step(&self) -> Result<(), RepoError> {
        match self.operation()? {
            None => Ok(()),
            // A rebase still has to move its branch, even with nothing left.
            Some(mut operation)
                if operation.kind == OperationKind::Rebase || !operation.remaining.is_empty() =>
            {
                operation.applying = None;
                operation.conflicts.clear();
                operation.resolved.clear();
                self.save_operation(&operation)
            },
            Some(_) => self.clear_operation(),
        }
    }
}

fn summary(message: &str) -> &str {
    message.lines().next().unwrap_or("")
}

fn same_tree(left: &Manifest, right: &Manifest) -> bool {
    let same = |(left, right): (&ManifestEntry, &ManifestEntry)| {
        left.path == right.path && same_version(left, right)
    };
    left.len() == right.len() && left.entries.values().zip(right.entries.values()).all(same)
}
