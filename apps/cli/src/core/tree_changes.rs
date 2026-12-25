//! What changed between two recorded trees.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use super::{Hash, Manifest, ManifestEntry};

/// One difference between two trees.
#[derive(Clone, Debug)]
pub struct TreeChange<'a> {
    /// Path in the newer tree, or in the older one if the file was deleted.
    pub path: &'a str,
    /// The version in the older tree.
    pub old:  Option<&'a ManifestEntry>,
    /// The version in the newer tree.
    pub new:  Option<&'a ManifestEntry>,
    /// Path in the older tree if the file was moved without being edited.
    pub from: Option<&'a str>,
}

impl TreeChange<'_> {
    /// The letter that Git uses for this kind of change.
    pub fn letter(&self) -> char {
        match (self.from, self.old, self.new) {
            (Some(_), ..) => 'R',
            (_, None, _) => 'A',
            (_, _, None) => 'D',
            _ => 'M',
        }
    }

    /// Whether the content is the same and only the mode differs.
    pub fn is_mode_only(&self) -> bool {
        self.from.is_none()
            && matches!((self.old, self.new), (Some(old), Some(new))
                if old.content_hash == new.content_hash && old.size == new.size)
    }
}

/// All differences between two trees, ordered by path.
#[derive(Clone, Debug, Default)]
pub struct TreeChanges<'a>(pub Vec<TreeChange<'a>>);

impl<'a> TreeChanges<'a> {
    /// Compare two trees. Only recorded metadata is needed, so this costs the
    /// same for small files and for terabytes.
    pub fn between(old: &'a Manifest, new: &'a Manifest) -> Self {
        let mut changes = BTreeMap::new();
        let mut deleted: HashMap<Hash, VecDeque<&str>> = HashMap::new();
        let paths: BTreeSet<&String> = old.entries.keys().chain(new.entries.keys()).collect();
        for path in paths {
            let (before, after) = (old.get(path), new.get(path));
            let same = matches!((before, after), (Some(before), Some(after))
                if before.content_hash == after.content_hash
                    && before.size == after.size
                    && before.mode == after.mode
                    && before.file_type == after.file_type);
            if same {
                continue;
            }
            if let (Some(before), None) = (before, after) {
                deleted
                    .entry(before.content_hash)
                    .or_default()
                    .push_back(path);
            }
            changes.insert(path.as_str(), TreeChange { path, old: before, new: after, from: None });
        }

        // An added file with the content of a deleted one was moved. Empty
        // files are all alike, so they say nothing.
        let added: Vec<(&str, &ManifestEntry)> = changes
            .values()
            .filter(|change| change.old.is_none())
            .filter_map(|change| Some((change.path, change.new?)))
            .filter(|(_, entry)| entry.size > 0)
            .collect();
        for (path, entry) in added {
            let source = deleted
                .get_mut(&entry.content_hash)
                .and_then(VecDeque::pop_front);
            if let Some(change) = source.and_then(|source| changes.remove(source)) {
                changes.insert(
                    path,
                    TreeChange { path, old: change.old, new: Some(entry), from: Some(change.path) },
                );
            }
        }
        Self(changes.into_values().collect())
    }

    /// Whether the trees are the same.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{FileMode, Hasher};

    fn tree(files: &[(&str, &str)]) -> Manifest {
        let mut tree = Manifest::new();
        for (path, content) in files {
            let hash = Hasher::hash(content.as_bytes());
            tree.add(ManifestEntry::new(path.to_string(), content.len() as u64, hash, vec![]));
        }
        tree
    }

    fn describe(changes: &TreeChanges) -> Vec<String> {
        changes
            .0
            .iter()
            .map(|change| match change.from {
                Some(from) => format!("{} {from} {}", change.letter(), change.path),
                None => format!("{} {}", change.letter(), change.path),
            })
            .collect()
    }

    #[test]
    fn every_kind_of_change_is_found_once() {
        let old = tree(&[("a", "1"), ("b", "2"), ("c", "3"), ("d", "4"), ("empty", "")]);
        let mut new =
            tree(&[("a", "1"), ("b", "changed"), ("moved", "3"), ("e", "5"), ("void", "")]);
        assert_eq!(
            describe(&TreeChanges::between(&old, &new)),
            ["M b", "D d", "A e", "D empty", "R c moved", "A void"]
        );
        assert!(TreeChanges::between(&old, &old).is_empty());

        new = old.clone();
        new.entries.get_mut("a").unwrap().mode = FileMode::Executable;
        let changes = TreeChanges::between(&old, &new);
        assert_eq!(describe(&changes), ["M a"]);
        assert!(changes.0[0].is_mode_only());
    }

    #[test]
    fn copies_are_not_moves() {
        let old = tree(&[("a", "1")]);
        let new = tree(&[("a", "1"), ("b", "1")]);
        assert_eq!(describe(&TreeChanges::between(&old, &new)), ["A b"]);
        // One source can only move to one place.
        let new = tree(&[("b", "1"), ("c", "1")]);
        assert_eq!(describe(&TreeChanges::between(&old, &new)), ["R a b", "A c"]);
    }
}
