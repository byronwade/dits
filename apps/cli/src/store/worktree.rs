//! Safe transitions between recorded trees in the working directory.
//!
//! Switching branches, merging, rebasing, resetting, and applying a stash all
//! come down to the same step: the working tree holds one recorded tree (plus
//! whatever the user is doing) and should hold another. This module is the only
//! place that performs that step, so its two guarantees apply everywhere:
//!
//! 1. **Nothing unrecorded is lost.** The complete set of changes is planned
//!    and checked before the first file is touched. If any affected path holds
//!    bytes that are not recorded, the whole transition is refused with a list
//!    of those paths, unless the caller explicitly asked to discard local
//!    changes.
//! 2. **Only differences are touched.** Files that are identical in both trees
//!    are neither read nor written, however large they are. The one exception
//!    is a tracked file that has disappeared: it is brought back, unless its
//!    deletion was staged.
//!
//! A transition that fails part-way (a full disk, a damaged object) leaves
//! complete files in their old or new versions. An interrupted in-place
//! write keeps an undo journal and blocks new writers until recovery.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    fs::{self, Metadata},
    io,
    path::{Path, PathBuf},
};

use rayon::prelude::*;

use super::{
    materialize::with_executable,
    repository::{CheckoutResult, RepoError, Repository},
    stat_cache::StatCache,
};
use crate::core::{FileMode, FileStatus, Hash, Index, IndexEntry, Manifest, ManifestEntry};

/// What to do about local changes that a transition would overwrite.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OverwritePolicy {
    /// Refuse the whole transition and report every affected path.
    #[default]
    Preserve,
    /// Replace local changes to tracked files, and untracked files that are in
    /// the way, with the target version. Files unrelated to either tree and
    /// non-empty directories are still left alone.
    Discard,
}

/// The policy for individual paths while planning.
#[derive(Clone, Copy)]
pub(crate) enum Discard<'a> {
    Nothing,
    /// Staged versions, which the caller has recorded elsewhere. Edits in the
    /// working tree are still protected.
    Staged,
    Everything,
    /// Only these paths, all of which an interrupted operation wrote itself.
    Only(&'a BTreeSet<String>),
}

impl Discard<'_> {
    /// Whether an unrecorded file at `path` may be replaced.
    fn allows(self, path: &str) -> bool {
        match self {
            Self::Nothing | Self::Staged => false,
            Self::Everything => true,
            Self::Only(paths) => paths.contains(path),
        }
    }

    /// Whether the staged version of `path` may be dropped.
    fn allows_staged(self, path: &str) -> bool {
        matches!(self, Self::Staged) || self.allows(path)
    }
}

impl From<OverwritePolicy> for Discard<'_> {
    fn from(policy: OverwritePolicy) -> Self {
        match policy {
            OverwritePolicy::Preserve => Self::Nothing,
            OverwritePolicy::Discard => Self::Everything,
        }
    }
}

/// One change of the working tree from a recorded tree to another.
pub(crate) struct Transition<'a> {
    /// What the working tree holds now, apart from local changes.
    pub(crate) from:    &'a Manifest,
    /// What it should hold.
    pub(crate) to:      &'a Manifest,
    /// The commit `HEAD` will name afterwards, with its tree. Index entries are
    /// staged or unchanged relative to it.
    pub(crate) head:    (Option<Hash>, &'a Manifest),
    /// Local changes that may be replaced.
    pub(crate) discard: Discard<'a>,
    /// Paths that must not have local changes even if both trees agree on them,
    /// because the caller is about to write to them.
    pub(crate) inspect: &'a BTreeSet<String>,
}

/// Why a path cannot be replaced without losing something.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum OverwriteReason {
    /// A tracked file has uncommitted edits.
    Modified,
    /// A staged version differs from both the current and the target commit.
    Staged,
    /// An untracked file occupies the path.
    Untracked,
    /// A directory, symbolic link, or special file is in the way.
    Obstructed,
}

/// One path that blocks a transition.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct OverwriteConflict {
    /// Repository-relative path.
    pub path:   String,
    /// What would be lost.
    pub reason: OverwriteReason,
}

/// Displays conflicts grouped by reason, listing a readable number of paths.
pub(crate) struct ConflictList<'a>(pub(crate) &'a [OverwriteConflict]);

impl fmt::Display for ConflictList<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const LISTED_PER_REASON: usize = 10;
        write!(f, "this would overwrite work that is not committed. Nothing was changed.")?;
        for (reason, heading) in [
            (OverwriteReason::Modified, "files with uncommitted edits"),
            (OverwriteReason::Staged, "files with staged changes"),
            (OverwriteReason::Untracked, "untracked files in the way"),
            (OverwriteReason::Obstructed, "paths blocked by a directory, link, or special file"),
        ] {
            let paths: Vec<_> = self
                .0
                .iter()
                .filter(|conflict| conflict.reason == reason)
                .collect();
            if paths.is_empty() {
                continue;
            }
            write!(f, "\n  {heading}:")?;
            for conflict in paths.iter().take(LISTED_PER_REASON) {
                write!(f, "\n    {}", conflict.path)?;
            }
            if paths.len() > LISTED_PER_REASON {
                write!(f, "\n    … and {} more", paths.len() - LISTED_PER_REASON)?;
            }
        }
        Ok(())
    }
}

/// How the working tree compares with a recorded version of one path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathState {
    /// Nothing exists at the path.
    Missing,
    /// Same bytes and same executable bit.
    Clean,
    /// Same bytes, different executable bit.
    ModeChanged,
    /// A regular file with different bytes.
    Modified,
    /// Something other than a regular file is at the path or above it.
    Obstructed,
}

/// The properties of a recorded file that are visible in the working tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Version {
    size:         u64,
    content_hash: Hash,
    executable:   bool,
}

impl From<&ManifestEntry> for Version {
    fn from(entry: &ManifestEntry) -> Self {
        Self {
            size:         entry.size,
            content_hash: entry.content_hash,
            executable:   entry.mode == FileMode::Executable,
        }
    }
}

impl From<&IndexEntry> for Version {
    fn from(entry: &IndexEntry) -> Self {
        Self {
            size:         entry.size,
            content_hash: entry.content_hash,
            executable:   entry.manifest_mode() == FileMode::Executable,
        }
    }
}

/// What is physically present at a repository path.
enum Occupant {
    Nothing,
    Present(PathBuf, Metadata),
    /// Something other than a directory sits where one of the path's parents
    /// should be.
    BlockedBy(String, Metadata),
}

/// A set of changes that has been checked but not applied.
#[derive(Default)]
pub(crate) struct Plan<'a> {
    removals:          Vec<&'a str>,
    pub(crate) writes: Vec<(&'a str, &'a ManifestEntry)>,
    // Only a clean tracked file is eligible for in-place checkout.
    patch_bases:       BTreeMap<&'a str, Hash>,
    pub(crate) chmods: Vec<(&'a str, &'a ManifestEntry)>,
    /// Paths whose working-tree file and index entry stay exactly as they are.
    kept:              BTreeSet<&'a str>,
}

/// Whether two entries describe the same file version, however it is stored.
pub(crate) fn same_version(left: &ManifestEntry, right: &ManifestEntry) -> bool {
    left.content_hash == right.content_hash
        && left.size == right.size
        && left.mode == right.mode
        && left.file_type == right.file_type
        && left.symlink_target == right.symlink_target
}

#[cfg(unix)]
pub(crate) fn is_executable(metadata: &Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

/// The staged version of `path`, if it differs from the commit.
fn staged_version<'a>(index: &'a Index, path: &str) -> Option<&'a IndexEntry> {
    index
        .get(path)
        .filter(|entry| entry.status != FileStatus::Unchanged)
}

/// How a staged file relates to the committed version of the same path.
pub(crate) fn staged_status(committed: Option<&ManifestEntry>, staged: &IndexEntry) -> FileStatus {
    match committed {
        None => FileStatus::Added,
        Some(committed) if committed.content_hash != staged.content_hash => FileStatus::Modified,
        Some(committed) if committed.mode != staged.manifest_mode() => FileStatus::ModeChanged,
        Some(_) => FileStatus::Unchanged,
    }
}

/// Re-derive what is staged by comparing an index with a commit's tree.
///
/// Files the index does not mention are staged deletions.
pub(crate) fn relative_to(mut index: Index, tree: &Manifest) -> Index {
    index
        .entries
        .retain(|path, entry| entry.status != FileStatus::Deleted || tree.contains(path));
    for (path, entry) in &mut index.entries {
        if entry.status != FileStatus::Deleted {
            entry.status = staged_status(tree.get(path), entry);
        }
    }
    for (path, entry) in tree.iter() {
        index
            .entries
            .entry(path.clone())
            .or_insert_with(|| IndexEntry {
                status: FileStatus::Deleted,
                ..IndexEntry::from_manifest_entry(entry)
            });
    }
    index
}

impl Repository {
    /// Compare the working-tree file at `path` with a recorded version.
    pub(crate) fn path_state(
        &self,
        path: &str,
        version: &Version,
        cache: &mut StatCache,
    ) -> Result<PathState, RepoError> {
        let (full_path, metadata) = match self.occupant(path)? {
            Occupant::Nothing => return Ok(PathState::Missing),
            Occupant::BlockedBy(..) => return Ok(PathState::Obstructed),
            Occupant::Present(full_path, metadata) => (full_path, metadata),
        };
        if !metadata.is_file() {
            return Ok(PathState::Obstructed);
        }
        if metadata.len() != version.size
            || cache.content_hash(path, &full_path)? != version.content_hash
        {
            return Ok(PathState::Modified);
        }
        #[cfg(unix)]
        if is_executable(&metadata) != version.executable {
            return Ok(PathState::ModeChanged);
        }
        Ok(PathState::Clean)
    }

    /// Whether the file at `path` may be executed. `None` if there is no file
    /// or the platform does not record it.
    pub fn is_file_executable(&self, path: &str) -> Result<Option<bool>, RepoError> {
        #[cfg(unix)]
        if let Occupant::Present(_, metadata) = self.occupant(path)? {
            return Ok(metadata.is_file().then(|| is_executable(&metadata)));
        }
        #[cfg(not(unix))]
        let _ = path;
        Ok(None)
    }

    /// Look at a path without following symbolic links anywhere along it.
    fn occupant(&self, path: &str) -> Result<Occupant, RepoError> {
        crate::util::validate_repo_relative_path(path)
            .map_err(|reason| RepoError::InvalidPath { path: path.to_string(), reason })?;
        let mut current = self.work_dir().to_path_buf();
        let mut seen = 0;
        for component in path.split('/') {
            current.push(component);
            seen += component.len();
            match fs::symlink_metadata(&current) {
                Ok(metadata) if seen == path.len() => {
                    return Ok(Occupant::Present(current, metadata))
                },
                Ok(metadata) if metadata.is_dir() => {},
                Ok(metadata) => return Ok(Occupant::BlockedBy(path[..seen].to_string(), metadata)),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Ok(Occupant::Nothing)
                },
                Err(error) => return Err(error.into()),
            }
            seen += 1; // The separator that follows this component.
        }
        Ok(Occupant::Nothing)
    }

    /// Move the working tree and index from one recorded tree to another.
    ///
    /// Local changes to files that are identical in both trees are kept, as are
    /// their staged versions. The caller updates refs and `HEAD` afterwards. If
    /// that never happens, the next command notices that the index was built
    /// for a different commit and re-derives what is staged.
    pub(crate) fn transition(
        &self,
        transition: &Transition<'_>,
    ) -> Result<CheckoutResult, RepoError> {
        let _lock = self.lock()?;
        let index = self.load_index()?;
        let mut cache = StatCache::load(self.state_dir());
        let Transition { from, to, head: (base_commit, head_tree), discard, .. } = *transition;

        let plan = self.plan_transition(&index, transition, &mut cache)?;

        // Everything needed must be available, and everything about to be
        // replaced must still be recoverable, before the first change.
        let replaced = plan
            .removals
            .iter()
            .chain(plan.writes.iter().map(|(path, _)| path))
            .filter(|path| !discard.allows(path))
            .filter_map(|path| from.get(path));
        for entry in plan.writes.iter().map(|(_, entry)| *entry).chain(replaced) {
            self.check_restorable(entry)?;
        }

        let result = self.apply(&plan, &mut cache)?;

        let mut entries = BTreeMap::new();
        for (path, entry) in to.iter() {
            let staged = staged_version(&index, path)
                .filter(|_| plan.kept.contains(path.as_str()) && !discard.allows_staged(path));
            let entry = match staged {
                Some(staged) => staged.clone(),
                None => IndexEntry::from_manifest_entry(entry),
            };
            entries.insert(path.clone(), entry);
        }
        for (path, entry) in &index.entries {
            if entry.status == FileStatus::Added
                && !from.contains(path)
                && !to.contains(path)
                && !discard.allows(path)
            {
                entries.insert(path.clone(), entry.clone());
            }
        }
        let next = Index { entries, base_commit };
        self.save_index(&relative_to(next, head_tree))?;
        cache.save();
        Ok(result)
    }

    fn plan_transition<'a>(
        &self,
        index: &Index,
        transition: &Transition<'a>,
        cache: &mut StatCache,
    ) -> Result<Plan<'a>, RepoError> {
        let Transition { from, to, discard, inspect, .. } = *transition;
        if let Some(path) = to.file_used_as_directory() {
            return Err(RepoError::InvalidPath {
                path:   path.to_string(),
                reason: "the target records both a file and a folder with this name, which older \
                         versions allowed. Its files can still be restored one by one."
                    .to_string(),
            });
        }
        let mut plan = Plan::default();
        let mut conflicts = Vec::new();
        let mut conflict = |path: &str, reason| {
            conflicts.push(OverwriteConflict { path: path.to_string(), reason });
        };

        for (path, old) in from.iter().filter(|(path, _)| !to.contains(path)) {
            let preserve = !discard.allows(path);
            if !discard.allows_staged(path)
                && staged_version(index, path).is_some_and(|staged| {
                    staged.status != FileStatus::Deleted && staged.content_hash != old.content_hash
                })
            {
                conflict(path, OverwriteReason::Staged);
                continue;
            }
            if self.is_left_out(path)? || self.is_gone(path)? {
                continue;
            }
            match self.path_state(path, &old.into(), cache)? {
                PathState::Missing => {},
                PathState::Clean | PathState::ModeChanged => plan.removals.push(path),
                PathState::Modified if preserve => conflict(path, OverwriteReason::Modified),
                PathState::Modified => plan.removals.push(path),
                // Whatever replaced the file is not ours to delete.
                PathState::Obstructed if preserve => conflict(path, OverwriteReason::Obstructed),
                PathState::Obstructed => {},
            }
        }
        let removed: BTreeSet<&str> = plan.removals.iter().copied().collect();
        let removed_folded: BTreeSet<String> =
            removed.iter().map(|path| path.to_lowercase()).collect();

        for (path, new) in to.iter() {
            let old = from.get(path);
            let preserve = !discard.allows(path);
            if self.is_left_out(path)? {
                plan.kept.insert(path);
                continue;
            }
            if preserve && !inspect.contains(path) && old.is_some_and(|old| same_version(old, new))
            {
                if staged_version(index, path).is_none() && self.is_absent(path)? {
                    plan.writes.push((path, new));
                }
                plan.kept.insert(path);
                continue;
            }
            if !discard.allows_staged(path)
                && staged_version(index, path).is_some_and(|staged| {
                    staged.status == FileStatus::Deleted || staged.content_hash != new.content_hash
                })
            {
                conflict(path, OverwriteReason::Staged);
                continue;
            }
            // On a case-insensitive filesystem `A.mov` and `a.mov` are one
            // file. Its old name is about to be removed, so the new one must be
            // written even though something already seems to be there.
            if old.is_none()
                && removed_folded.contains(&path.to_lowercase())
                && !self.exists_with_exact_case(path)?
            {
                plan.writes.push((path, new));
                continue;
            }
            match self.path_state(path, &new.into(), cache)? {
                PathState::Clean => {},
                PathState::ModeChanged => {
                    let edited_locally = old.is_some_and(|old| old.mode == new.mode);
                    if preserve && edited_locally {
                        conflict(path, OverwriteReason::Modified);
                    } else {
                        plan.chmods.push((path, new));
                    }
                },
                PathState::Missing => plan.writes.push((path, new)),
                PathState::Modified => {
                    let recorded = match old {
                        Some(old) => self.path_state(path, &old.into(), cache)? == PathState::Clean,
                        None => false,
                    };
                    if let Some(base) = old.filter(|base| recorded && base.size == new.size) {
                        plan.patch_bases.insert(path, base.content_hash);
                    }
                    if recorded || !preserve {
                        plan.writes.push((path, new));
                    } else if old.is_some() {
                        conflict(path, OverwriteReason::Modified);
                    } else {
                        conflict(path, OverwriteReason::Untracked);
                    }
                },
                PathState::Obstructed => {
                    if self.obstruction_clears(path, old.is_some() && !preserve, &removed)? {
                        plan.writes.push((path, new));
                    } else {
                        conflict(path, OverwriteReason::Obstructed);
                    }
                },
            }
        }

        if conflicts.is_empty() {
            Ok(plan)
        } else {
            conflicts.sort();
            Err(RepoError::WouldOverwrite(conflicts))
        }
    }

    /// Whether nothing at all exists at `path`.
    pub(crate) fn is_absent(&self, path: &str) -> Result<bool, RepoError> {
        Ok(matches!(self.occupant(path)?, Occupant::Nothing))
    }

    /// Whether the tracked file at `path` no longer exists because it was
    /// deleted or because its name is now used differently: by a folder, or by
    /// a file where its folder used to be.
    ///
    /// A symbolic link or special file in its place does not count. Dits cannot
    /// record those, so treating the file as deleted could lose track of
    /// content that is still there.
    pub(crate) fn is_gone(&self, path: &str) -> Result<bool, RepoError> {
        Ok(match self.occupant(path)? {
            Occupant::Nothing => true,
            Occupant::Present(_, metadata) => metadata.is_dir(),
            Occupant::BlockedBy(_, metadata) => metadata.is_file(),
        })
    }

    /// Whether the working tree intentionally lacks a file that is recorded.
    ///
    /// Repository metadata is never written, wherever a recorded tree came
    /// from. A file outside the sparse selection stays absent.
    pub(crate) fn is_left_out(&self, path: &str) -> Result<bool, RepoError> {
        Ok(crate::util::metadata_component(path).is_some()
            || (self.is_sparse_excluded(path) && self.is_absent(path)?))
    }

    /// Whether `path` exists under exactly this spelling, component by
    /// component.
    fn exists_with_exact_case(&self, path: &str) -> Result<bool, RepoError> {
        let mut directory = self.work_dir().to_path_buf();
        for component in path.split('/') {
            let listed = match fs::read_dir(&directory) {
                Ok(entries) => entries
                    .filter_map(Result::ok)
                    .any(|entry| entry.file_name() == component),
                Err(_) => false,
            };
            if !listed {
                return Ok(false);
            }
            directory.push(component);
        }
        Ok(true)
    }

    /// Whether an obstruction disappears once the planned removals are done.
    pub(crate) fn obstruction_clears(
        &self,
        path: &str,
        discard_tracked: bool,
        removed: &BTreeSet<&str>,
    ) -> Result<bool, RepoError> {
        match self.occupant(path)? {
            Occupant::Nothing => Ok(true),
            Occupant::BlockedBy(ancestor, _) => Ok(removed.contains(ancestor.as_str())),
            // A directory that only holds files being removed ends up empty.
            Occupant::Present(full_path, metadata) if metadata.is_dir() => {
                for entry in walkdir::WalkDir::new(&full_path).follow_links(false) {
                    let entry = entry.map_err(io::Error::other)?;
                    if entry.file_type().is_dir() {
                        continue;
                    }
                    let going_away = self
                        .repo_path(entry.path())
                        .is_ok_and(|path| removed.contains(path.as_str()));
                    if !going_away {
                        return Ok(false);
                    }
                }
                Ok(true)
            },
            // Unlinking a symbolic link never touches what it points to.
            Occupant::Present(_, metadata) => Ok(discard_tracked && metadata.is_symlink()),
        }
    }

    /// Repository-relative form of a path found while walking the working tree.
    pub(crate) fn repo_path(&self, full_path: &Path) -> Result<String, RepoError> {
        let relative =
            full_path
                .strip_prefix(self.work_dir())
                .map_err(|_| RepoError::InvalidPath {
                    path:   full_path.display().to_string(),
                    reason: "path is outside the working tree".to_string(),
                })?;
        let relative = relative.to_str().ok_or_else(|| RepoError::InvalidPath {
            path:   relative.display().to_string(),
            reason: "the name is not valid Unicode, so it cannot be recorded for every platform"
                .to_string(),
        })?;
        Ok(crate::util::normalize_separators(relative))
    }

    pub(crate) fn apply(
        &self,
        plan: &Plan<'_>,
        cache: &mut StatCache,
    ) -> Result<CheckoutResult, RepoError> {
        let total = plan.removals.len() + plan.writes.len() + plan.chmods.len();
        let interrupted = |error: RepoError| {
            if total <= 1 {
                error
            } else {
                RepoError::TransitionInterrupted(Box::new(error))
            }
        };

        for path in &plan.removals {
            self.remove_tracked_file(path).map_err(interrupted)?;
            cache.forget(path);
        }
        self.remove_leftovers(plan.writes.iter().map(|(path, _)| *path));

        let (files_patched, bytes_patched) = plan
            .writes
            .par_iter()
            .map(|(path, entry)| -> Result<(usize, u64), RepoError> {
                if let Some(base) = plan.patch_bases.get(path) {
                    if let Some(bytes) = self.patch_file(path, entry, Some(*base))? {
                        return Ok((1, bytes));
                    }
                }
                self.write_tracked_file(path, entry)?;
                Ok((0, 0))
            })
            .try_reduce(|| (0, 0), |(a, b), (c, d)| Ok((a + c, b + d)))
            .map_err(interrupted)?;

        for (path, entry) in &plan.chmods {
            let full_path = self.resolve_worktree_path(path)?;
            let permissions = fs::metadata(&full_path)?.permissions();
            fs::set_permissions(
                &full_path,
                with_executable(permissions, entry.mode == FileMode::Executable),
            )?;
        }

        // Dits just wrote these bytes and verified them against the recorded
        // hash, so the next status does not have to read them back.
        let mut newest: Option<Metadata> = None;
        for (path, _) in plan.writes.iter().chain(&plan.chmods) {
            let metadata = fs::metadata(self.resolve_worktree_path(path)?)?;
            if newest
                .as_ref()
                .is_none_or(|newest| newest.modified().ok() < metadata.modified().ok())
            {
                newest = Some(metadata);
            }
        }
        if let Some(newest) = newest {
            StatCache::wait_until_settled(&newest);
            for (path, entry) in plan.writes.iter().chain(&plan.chmods) {
                let metadata = fs::metadata(self.resolve_worktree_path(path)?)?;
                if metadata.len() == entry.size {
                    cache.remember(path, &metadata, entry.content_hash);
                }
            }
        }

        Ok(CheckoutResult {
            files_restored: plan.writes.len(),
            files_patched,
            bytes_patched,
            bytes_restored: plan.writes.iter().map(|(_, entry)| entry.size).sum(),
            files_removed: plan.removals.len(),
        })
    }

    /// Delete partial files that an interrupted command left beside `paths`.
    ///
    /// The caller holds the repository lock, so no command is still writing
    /// them.
    fn remove_leftovers<'a>(&self, paths: impl Iterator<Item = &'a str>) {
        let directories: BTreeSet<&str> = paths
            .map(|path| path.rfind('/').map_or("", |slash| &path[..slash]))
            .collect();
        for directory in directories {
            let Ok(entries) = fs::read_dir(self.work_dir().join(directory)) else {
                continue;
            };
            for entry in entries.flatten() {
                let is_leftover = entry
                    .file_name()
                    .to_str()
                    .is_some_and(super::is_temporary_name)
                    && entry.file_type().is_ok_and(|kind| kind.is_file());
                if is_leftover {
                    // Failing to tidy up must not stop the actual work.
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }

    /// Write one recorded file into the working tree, creating its directories.
    ///
    /// The caller has already established that whatever is at the path may be
    /// replaced.
    pub(crate) fn write_tracked_file(
        &self,
        path: &str,
        entry: &ManifestEntry,
    ) -> Result<(), RepoError> {
        if let Occupant::Present(full_path, metadata) = self.occupant(path)? {
            if metadata.is_dir() {
                remove_empty_directories(&full_path)?;
            } else if !metadata.is_file() {
                fs::remove_file(&full_path)?;
            }
        }
        let full_path = self.resolve_worktree_path(path)?;
        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent)?;
        }
        self.restore_entry(entry, &full_path)
    }

    /// Delete one file and any directories that become empty because of it.
    pub(crate) fn remove_tracked_file(&self, path: &str) -> Result<(), RepoError> {
        let full_path = self.resolve_worktree_path(path)?;
        match fs::remove_file(&full_path) {
            Ok(()) => {},
            Err(error) if error.kind() == io::ErrorKind::NotFound => {},
            Err(error) => return Err(error.into()),
        }
        let mut directory = full_path.parent();
        while let Some(current) = directory {
            // `remove_dir` refuses to delete a directory that still has
            // content.
            if current == self.work_dir() || fs::remove_dir(current).is_err() {
                break;
            }
            directory = current.parent();
        }
        Ok(())
    }

    /// Tree recorded by `commit`.
    pub fn manifest_of(&self, commit: &Hash) -> Result<Manifest, RepoError> {
        let commit = self.objects().load_commit(commit)?;
        Ok(self.objects().load_manifest(&commit.manifest)?)
    }

    /// Tree recorded by `HEAD`, or an empty tree before the first commit.
    pub fn head_tree(&self) -> Result<Manifest, RepoError> {
        match self.refs().resolve_head()? {
            Some(hash) => self.manifest_of(&hash),
            None => Ok(Manifest::new()),
        }
    }
}

/// Remove a directory tree that contains nothing but directories.
fn remove_empty_directories(directory: &Path) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_empty_directories(&entry.path())?;
        }
    }
    fs::remove_dir(directory)
}
