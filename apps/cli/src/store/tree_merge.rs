//! Three-way merge of recorded trees.
//!
//! Merge, cherry-pick, rebase, and stash all ask the same question: given a
//! common starting point and two trees that evolved from it, what does the
//! combination look like, and where do the two disagree? The answer depends
//! only on recorded metadata. No media content is read, and nothing in the
//! working tree is touched, so combining changes to terabyte files costs the
//! same as combining changes to small ones.
//!
//! Media files are opaque here: if both sides changed one, someone has to pick
//! a version. Text files are merged line by line.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use super::{
    repository::{RepoError, Repository},
    worktree::same_version,
    GitTextEngine, MergeResult,
};
use crate::core::{FileMode, Hash, Hasher, Manifest, ManifestEntry};

/// Names shown in conflict markers.
#[derive(Clone, Copy, Debug)]
pub struct MergeLabels<'a> {
    /// The version already checked out.
    pub ours:   &'a str,
    /// The version being merged in.
    pub theirs: &'a str,
}

/// How two sides disagree about a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictKind {
    /// Both sides changed the file in ways that cannot be combined.
    BothModified,
    /// Both sides added different files at the same path.
    BothAdded,
    /// We deleted a file that they changed.
    DeletedByUs,
    /// They deleted a file that we changed.
    DeletedByThem,
    /// One side has a file where the other side has a directory.
    FileAndDirectory,
}

impl ConflictKind {
    /// Short description for people.
    pub fn describe(self) -> &'static str {
        match self {
            Self::BothModified => "both modified",
            Self::BothAdded => "both added",
            Self::DeletedByUs => "deleted by us, modified by them",
            Self::DeletedByThem => "modified by us, deleted by them",
            Self::FileAndDirectory => "file on one side, directory on the other",
        }
    }
}

/// A path that needs a decision, with both recorded versions.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TreeConflict {
    /// How the sides disagree.
    pub kind:   ConflictKind,
    /// Our version, unless we deleted the file.
    pub ours:   Option<ManifestEntry>,
    /// Their version, unless they deleted the file.
    pub theirs: Option<ManifestEntry>,
    /// Text containing conflict markers to place in the working tree.
    #[serde(skip)]
    pub marked: Option<Vec<u8>>,
}

/// The combination of two trees.
#[derive(Clone, Debug, Default)]
pub struct TreeMerge {
    /// The merged tree. A conflicting path holds our version, or the surviving
    /// version if one side deleted the file.
    pub tree:      Manifest,
    /// Paths that need a decision.
    pub conflicts: BTreeMap<String, TreeConflict>,
}

impl Repository {
    /// Combine the changes from `base` to `ours` with those from `base` to
    /// `theirs`.
    pub fn merge_trees(
        &self,
        base: &Manifest,
        ours: &Manifest,
        theirs: &Manifest,
        labels: MergeLabels<'_>,
    ) -> Result<TreeMerge, RepoError> {
        let (mut base, mut ours, mut theirs) = (base.clone(), ours.clone(), theirs.clone());
        follow_moves(&mut base, &ours.clone(), &mut theirs);
        follow_moves(&mut base, &theirs.clone(), &mut ours);

        let paths: BTreeSet<&String> = base
            .entries
            .keys()
            .chain(ours.entries.keys())
            .chain(theirs.entries.keys())
            .collect();

        let mut merge = TreeMerge::default();
        for path in paths {
            let (b, o, t) = (base.get(path), ours.get(path), theirs.get(path));
            let resolved = if same(o, t) || same(t, b) {
                o
            } else if same(o, b) {
                t
            } else {
                match self.merge_entries(b, o, t, labels)? {
                    Ok(entry) => {
                        merge.tree.add(entry);
                        continue;
                    },
                    Err(conflict) => {
                        let survivor = o.or(t);
                        merge.conflicts.insert(path.clone(), conflict);
                        survivor
                    },
                }
            };
            if let Some(entry) = resolved {
                merge.tree.add(entry.clone());
            }
        }
        separate_files_from_directories(&mut merge, &ours, &theirs);
        Ok(merge)
    }

    /// Merge a path that both sides changed. The inner error is the conflict.
    fn merge_entries(
        &self,
        base: Option<&ManifestEntry>,
        ours: Option<&ManifestEntry>,
        theirs: Option<&ManifestEntry>,
        labels: MergeLabels<'_>,
    ) -> Result<Result<ManifestEntry, TreeConflict>, RepoError> {
        let conflict = |kind, marked| {
            Ok(Err(TreeConflict { kind, ours: ours.cloned(), theirs: theirs.cloned(), marked }))
        };
        let (ours_entry, theirs_entry) = match (ours, theirs) {
            (Some(ours), Some(theirs)) => (ours, theirs),
            (None, _) => return conflict(ConflictKind::DeletedByUs, None),
            (_, None) => return conflict(ConflictKind::DeletedByThem, None),
        };

        let mode = merge_mode(base, ours_entry, theirs_entry);
        let with_mode = |entry: &ManifestEntry| ManifestEntry { mode, ..entry.clone() };
        let changed =
            |entry: &ManifestEntry| base.is_none_or(|base| base.content_hash != entry.content_hash);
        // Only the mode differs on one side, or both arrived at the same bytes.
        if ours_entry.content_hash == theirs_entry.content_hash || !changed(theirs_entry) {
            return Ok(Ok(with_mode(ours_entry)));
        }
        if !changed(ours_entry) {
            return Ok(Ok(with_mode(theirs_entry)));
        }

        let kind = if base.is_some() {
            ConflictKind::BothModified
        } else {
            ConflictKind::BothAdded
        };
        let (Some(engine), true, true) =
            (self.git_engine(), ours_entry.is_git_text(), theirs_entry.is_git_text())
        else {
            return conflict(kind, None);
        };
        let text = |entry: &ManifestEntry| self.reconstruct_entry_bytes(entry);
        let ancestor = match base.filter(|base| base.is_git_text()) {
            Some(base) => text(base)?,
            None => Vec::new(),
        };
        let merged = GitTextEngine::merge_text(
            ancestor,
            text(ours_entry)?,
            text(theirs_entry)?,
            labels.ours,
            labels.theirs,
        )?;
        match merged {
            MergeResult::Clean { content } => {
                let mut entry = ManifestEntry::new_text(
                    ours_entry.path.clone(),
                    content.len() as u64,
                    Hasher::hash(&content),
                    engine.store_blob(&content)?.to_string(),
                );
                entry.mode = mode;
                Ok(Ok(entry))
            },
            MergeResult::Conflict { content, .. } => conflict(kind, Some(content)),
        }
    }
}

fn same(left: Option<&ManifestEntry>, right: Option<&ManifestEntry>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => same_version(left, right),
        (None, None) => true,
        _ => false,
    }
}

/// Take the executable bit from whichever side changed it.
fn merge_mode(
    base: Option<&ManifestEntry>,
    ours: &ManifestEntry,
    theirs: &ManifestEntry,
) -> FileMode {
    match base {
        Some(base) if ours.mode == base.mode => theirs.mode,
        Some(_) => ours.mode,
        // Without a common ancestor, keep a file runnable if either side made
        // it so. Losing the bit breaks scripts; an extra one is harmless.
        None if theirs.mode == FileMode::Executable => FileMode::Executable,
        None => ours.mode,
    }
}

/// Let edits follow a file that the other side moved.
///
/// Reorganizing folders while someone else is grading a clip is routine. If
/// `mover` moved a file without changing it, and `editor` still has it at the
/// old path, the old path is renamed in both `base` and `editor`. The edit then
/// applies at the new location instead of being reported as "deleted by one
/// side, modified by the other". Only unambiguous moves are followed: exactly
/// one file with that content disappeared and exactly one appeared.
fn follow_moves(base: &mut Manifest, mover: &Manifest, editor: &mut Manifest) {
    type Paths<'a> = HashMap<(Hash, u64), Vec<&'a String>>;
    let by_content = |from: &'_ Manifest, without: &Manifest| -> Vec<((Hash, u64), String)> {
        from.iter()
            .filter(|(path, entry)| entry.size > 0 && !without.contains(path))
            .map(|(path, entry)| ((entry.content_hash, entry.size), path.clone()))
            .collect()
    };
    let vanished = by_content(base, mover);
    let appeared = by_content(mover, base);
    let mut old_paths = Paths::new();
    let mut new_paths = Paths::new();
    for (content, path) in &vanished {
        old_paths.entry(*content).or_default().push(path);
    }
    for (content, path) in &appeared {
        new_paths.entry(*content).or_default().push(path);
    }

    for (content, old) in old_paths {
        let (&[old], Some(&[new])) = (old.as_slice(), new_paths.get(&content).map(Vec::as_slice))
        else {
            continue;
        };
        // An editor that already uses the new path is doing something else.
        if !editor.contains(old) || editor.contains(new) {
            continue;
        }
        for tree in [&mut *base, &mut *editor] {
            if let Some(mut entry) = tree.remove(old) {
                entry.path = new.clone();
                tree.add(entry);
            }
        }
    }
}

/// A path cannot be a file and a directory at once. Keep our side in the tree
/// and report their entries as conflicts.
fn separate_files_from_directories(merge: &mut TreeMerge, ours: &Manifest, theirs: &Manifest) {
    let mut collisions = BTreeSet::new();
    for path in merge.tree.entries.keys() {
        let mut ancestor = path.as_str();
        while let Some(slash) = ancestor.rfind('/') {
            ancestor = &ancestor[..slash];
            if merge.tree.contains(ancestor) {
                collisions.insert((ancestor.to_string(), path.clone()));
            }
        }
    }
    for (file, below) in collisions {
        // Exactly one of the two came from our side alone, or neither would
        // coexist with the other.
        let displaced = if ours.contains(&file) { below } else { file };
        if merge.tree.remove(&displaced).is_some() {
            merge.conflicts.insert(
                displaced.clone(),
                TreeConflict {
                    kind:   ConflictKind::FileAndDirectory,
                    ours:   ours.get(&displaced).cloned(),
                    theirs: theirs.get(&displaced).cloned(),
                    marked: None,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    const LABELS: MergeLabels<'static> = MergeLabels { ours: "main", theirs: "color" };

    /// Record a tree from `(path, content)` pairs without committing it.
    fn tree(repo: &Repository, files: &[(&str, &str)]) -> Manifest {
        for entry in fs::read_dir(repo.work_dir()).unwrap() {
            let path = entry.unwrap().path();
            if path.ends_with(".dits") {
                continue;
            }
            if path.is_dir() {
                fs::remove_dir_all(path).unwrap();
            } else {
                fs::remove_file(path).unwrap();
            }
        }
        for (path, content) in files {
            let path = repo.work_dir().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        repo.add(".").unwrap();
        let mut tree = Manifest::new();
        for entry in repo.load_index().unwrap().entries.values() {
            if repo.work_dir().join(&entry.path).exists() {
                tree.add(entry.to_manifest_entry());
            }
        }
        tree
    }

    struct Fixture {
        _temp: TempDir,
        repo:  Repository,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let repo = Repository::init(temp.path()).unwrap();
            Self { _temp: temp, repo }
        }

        fn merge(
            &self,
            base: &[(&str, &str)],
            ours: &[(&str, &str)],
            theirs: &[(&str, &str)],
        ) -> TreeMerge {
            let [base, ours, theirs] = [base, ours, theirs].map(|files| tree(&self.repo, files));
            self.repo
                .merge_trees(&base, &ours, &theirs, LABELS)
                .unwrap()
        }

        fn contents(&self, merge: &TreeMerge) -> Vec<(String, String)> {
            merge
                .tree
                .iter()
                .map(|(path, entry)| {
                    let bytes = self.repo.reconstruct_entry_bytes(entry).unwrap();
                    (path.clone(), String::from_utf8(bytes).unwrap())
                })
                .collect()
        }
    }

    fn owned(files: &[(&str, &str)]) -> Vec<(String, String)> {
        files
            .iter()
            .map(|(path, content)| (path.to_string(), content.to_string()))
            .collect()
    }

    #[test]
    fn independent_changes_from_both_sides_are_kept() {
        let fixture = Fixture::new();
        let merge = fixture.merge(
            &[("a.bin", "a"), ("b.bin", "b"), ("gone.bin", "x"), ("n.txt", "1\n2\n3\n4\n")],
            &[("a.bin", "A"), ("b.bin", "b"), ("ours.bin", "o"), ("n.txt", "one\n2\n3\n4\n")],
            &[("a.bin", "a"), ("b.bin", "B"), ("gone.bin", "x"), ("n.txt", "1\n2\n3\nfour\n")],
        );
        assert!(merge.conflicts.is_empty(), "{:?}", merge.conflicts);
        assert_eq!(
            fixture.contents(&merge),
            owned(&[
                ("a.bin", "A"),
                ("b.bin", "B"),
                ("n.txt", "one\n2\n3\nfour\n"),
                ("ours.bin", "o"),
            ])
        );
    }

    #[test]
    fn disagreements_are_reported_and_nothing_is_dropped() {
        let fixture = Fixture::new();
        let merge = fixture.merge(
            &[("clip.bin", "0"), ("x.bin", "0"), ("y.bin", "0"), ("n.txt", "a\n")],
            &[("clip.bin", "1"), ("x.bin", "1"), ("n.txt", "b\n"), ("new.bin", "1")],
            &[("clip.bin", "2"), ("y.bin", "2"), ("n.txt", "c\n"), ("new.bin", "2")],
        );
        let kinds: Vec<_> = merge
            .conflicts
            .iter()
            .map(|(path, conflict)| (path.as_str(), conflict.kind))
            .collect();
        assert_eq!(
            kinds,
            [
                ("clip.bin", ConflictKind::BothModified),
                ("n.txt", ConflictKind::BothModified),
                ("new.bin", ConflictKind::BothAdded),
                ("x.bin", ConflictKind::DeletedByThem),
                ("y.bin", ConflictKind::DeletedByUs),
            ]
        );
        let marked = merge.conflicts["n.txt"].marked.as_ref().unwrap();
        assert_eq!(marked, b"<<<<<<< main\nb\n=======\nc\n>>>>>>> color\n");
        // The version that survives a delete/modify conflict stays available.
        assert_eq!(
            fixture.contents(&merge),
            owned(&[
                ("clip.bin", "1"),
                ("n.txt", "b\n"),
                ("new.bin", "1"),
                ("x.bin", "1"),
                ("y.bin", "2"),
            ])
        );
    }

    #[test]
    fn an_edit_follows_a_file_the_other_side_moved() {
        let fixture = Fixture::new();
        let (before, moved) = ([("day1/clip.bin", "log")], [("scenes/12/clip.bin", "log")]);
        let graded = [("day1/clip.bin", "graded")];
        for (ours, theirs) in [(&moved, &graded), (&graded, &moved)] {
            let merge = fixture.merge(&before, ours, theirs);
            assert!(merge.conflicts.is_empty(), "{:?}", merge.conflicts);
            assert_eq!(fixture.contents(&merge), owned(&[("scenes/12/clip.bin", "graded")]));
        }
    }

    #[test]
    fn an_ambiguous_move_is_not_guessed() {
        let fixture = Fixture::new();
        let merge = fixture.merge(
            &[("a.bin", "same"), ("b.bin", "same")],
            &[("c.bin", "same"), ("d.bin", "same")],
            &[("a.bin", "edited"), ("b.bin", "same")],
        );
        assert_eq!(merge.conflicts["a.bin"].kind, ConflictKind::DeletedByUs);
    }

    #[test]
    fn a_file_and_a_directory_cannot_share_a_path() {
        let fixture = Fixture::new();
        for (ours, theirs, displaced) in [
            ([("audio", "mix")], [("audio/dialog.bin", "d")], "audio/dialog.bin"),
            ([("audio/dialog.bin", "d")], [("audio", "mix")], "audio"),
        ] {
            let merge = fixture.merge(&[], &ours, &theirs);
            assert_eq!(merge.conflicts[displaced].kind, ConflictKind::FileAndDirectory);
            assert!(merge.conflicts[displaced].theirs.is_some());
            assert_eq!(fixture.contents(&merge), owned(&ours));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_mode_change_combines_with_a_content_change() {
        let fixture = Fixture::new();
        let base = tree(&fixture.repo, &[("run.sh", "echo 1\n")]);
        let mut ours = base.clone();
        ours.entries.get_mut("run.sh").unwrap().mode = FileMode::Executable;
        let theirs = tree(&fixture.repo, &[("run.sh", "echo 2\n")]);

        for (ours, theirs) in [(&ours, &theirs), (&theirs, &ours)] {
            let merge = fixture
                .repo
                .merge_trees(&base, ours, theirs, LABELS)
                .unwrap();
            assert!(merge.conflicts.is_empty());
            assert_eq!(merge.tree.get("run.sh").unwrap().mode, FileMode::Executable);
            assert_eq!(fixture.contents(&merge), owned(&[("run.sh", "echo 2\n")]));
        }
    }
}
