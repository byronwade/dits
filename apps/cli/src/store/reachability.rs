//! Which stored objects are still needed.
//!
//! Commits are not the only things that refer to objects. Staged files,
//! stashes, operations that wait for a decision, and the history of `HEAD` do
//! too, and every linked working tree has its own. Whoever deletes or copies
//! objects has to start from all of them.

use std::{collections::HashSet, fmt::Display, path::Path};

use dits_core::recipe::Recipe;

use super::{
    objects::ObjectType,
    operation::Operation,
    reflog::Reflog,
    refs::RefStore,
    repository::{RepoError, Repository},
};
use crate::core::{Hash, Manifest, ManifestEntry, StorageStrategy};

/// Objects that something refers to, directly or indirectly.
#[derive(Debug, Default)]
pub struct Reachable {
    pub commits:   HashSet<Hash>,
    pub manifests: HashSet<Hash>,
    pub chunks:    HashSet<Hash>,
    pub blobs:     HashSet<Hash>,
    /// Text in the embedded Git store.
    pub texts:     HashSet<String>,
    /// What is referred to but cannot be read. What it refers to in turn is
    /// unknown, so nothing may be deleted while there are any problems.
    pub problems:  Vec<String>,
}

impl Reachable {
    /// Whether an object is needed.
    pub fn contains(&self, kind: ObjectType, hash: &Hash) -> bool {
        match kind {
            ObjectType::Commit => self.commits.contains(hash),
            ObjectType::Manifest => self.manifests.contains(hash),
            ObjectType::Chunk => self.chunks.contains(hash),
            ObjectType::Blob => self.blobs.contains(hash),
        }
    }

    /// Number of needed objects, not counting text.
    pub fn len(&self) -> usize {
        self.commits.len() + self.manifests.len() + self.chunks.len() + self.blobs.len()
    }

    /// Whether nothing is needed.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Keep everything that one recorded file consists of.
    fn include_entry(&mut self, repo: &Repository, entry: &ManifestEntry, trees: &mut Vec<Hash>) {
        if entry.storage == StorageStrategy::RecipeV1 {
            let result = repo.recipe(entry);
            match self
                .note(format!("recipe for {}", entry.path), result)
                .flatten()
            {
                Some(Recipe::Blocks(blocks)) => {
                    self.chunks.extend(blocks.into_iter().map(|b| b.hash))
                },
                Some(Recipe::Residual(r)) => {
                    self.chunks.extend(r.parts.into_iter().map(|p| p.hash));
                    trees.push(r.predictor.manifest);
                    self.note(format!("input for {}", entry.path), repo.check_structure(entry));
                },
                Some(Recipe::Reapply(action)) => {
                    self.chunks.insert(action.operation);
                    trees.push(action.manifest);
                    self.note(format!("operation for {}", entry.path), repo.check_structure(entry));
                },
                Some(Recipe::Assembly(plan)) => {
                    trees.push(plan.manifest);
                    self.note(format!("input for {}", entry.path), repo.check_structure(entry));
                },
                Some(Recipe::Edit(edit)) => {
                    trees.push(edit.manifest);
                    self.note(format!("input for {}", entry.path), repo.check_structure(entry));
                },
                None => {},
            }
        }

        self.chunks
            .extend(entry.chunks.iter().map(|chunk| chunk.hash));
        self.texts.extend(entry.git_oid.clone());
        if let Some(metadata) = &entry.mp4_metadata {
            self.blobs
                .extend(metadata.ftyp_hash.iter().chain(&metadata.moov_hash));
            self.blobs
                .extend(metadata.other_atoms.iter().filter_map(|atom| atom.hash));
        }
    }

    fn include_tree(&mut self, repo: &Repository, tree: &Manifest, trees: &mut Vec<Hash>) {
        tree.entries
            .values()
            .for_each(|entry| self.include_entry(repo, entry, trees));
    }

    fn note<T, E: Display>(&mut self, what: impl Display, result: Result<T, E>) -> Option<T> {
        result
            .map_err(|error| self.problems.push(format!("{what}: {error}")))
            .ok()
    }
}

impl Repository {
    /// Everything that must be kept.
    pub fn reachable(&self) -> Result<Reachable, RepoError> {
        let mut found = Reachable::default();
        let mut commits = Vec::new();
        let mut trees = Vec::new();
        // Positions in the past are kept if they still exist.
        let still_there = |hash: &Hash| self.objects().has(ObjectType::Commit, hash);

        for (kind, names) in
            [("branch", self.refs().list_branches()), ("tag", self.refs().list_tags())]
        {
            for name in found
                .note(format!("{kind} list"), names)
                .unwrap_or_default()
            {
                let hash = match kind {
                    "branch" => self.refs().get_branch(&name),
                    _ => self.refs().get_tag(&name),
                };
                commits.extend(found.note(format!("{kind} '{name}'"), hash).flatten());
                if kind == "branch" {
                    let log = self.reflog(&format!("refs/heads/{name}"));
                    let log = found.note(format!("history of branch '{name}'"), log);
                    commits.extend(log.iter().flat_map(Reflog::commits).filter(still_there));
                }
            }
        }

        let working_trees = self.working_trees()?;
        for (path, state_dir) in &working_trees {
            let place = |what: &str| {
                if working_trees.len() > 1 {
                    format!("{what} of the working tree at {}", path.display())
                } else {
                    what.to_string()
                }
            };
            self.include_state(state_dir, place, &mut found, &mut commits, &mut trees);
        }

        let stashes = self.stashes();
        for stash in found.note("stash", stashes).unwrap_or_default().entries {
            commits.extend(stash.base_commit);
            trees.extend([stash.index_manifest, stash.worktree_manifest]);
        }

        while let Some(hash) = commits.pop() {
            if found.commits.insert(hash) {
                let commit = self.load_commit(&hash);
                if let Some(commit) = found.note(format!("commit {}", hash.short()), commit) {
                    trees.push(commit.manifest);
                    commits.extend(commit.all_parents());
                }
            }
        }
        while let Some(hash) = trees.pop() {
            if found.manifests.insert(hash) {
                let tree = self.load_manifest(&hash);
                if let Some(tree) = found.note(format!("manifest {}", hash.short()), tree) {
                    found.include_tree(self, &tree, &mut trees);
                }
            }
        }
        Ok(found)
    }

    /// What one working tree refers to.
    fn include_state(
        &self,
        state_dir: &Path,
        place: impl Fn(&str) -> String,
        found: &mut Reachable,
        commits: &mut Vec<Hash>,
        trees: &mut Vec<Hash>,
    ) {
        let head = RefStore::for_worktree(self.dits_dir(), state_dir).resolve_head();
        commits.extend(found.note(place("HEAD"), head).flatten());
        let log = Reflog::load(&state_dir.join("logs/HEAD"));
        commits.extend(
            found
                .note(place("history of HEAD"), log)
                .iter()
                .flat_map(Reflog::commits)
                .filter(|hash| self.objects().has(ObjectType::Commit, hash)),
        );

        let index = Self::read_index(&state_dir.join("index"));
        if let Some(index) = found.note(place("index"), index).flatten() {
            commits.extend(index.base_commit);
            for entry in index.entries.values() {
                found.include_entry(self, &entry.to_manifest_entry(), trees);
            }
        }

        if let Some(search) = found.note(place("bisect state"), super::bisect::roots(state_dir)) {
            commits.extend(search);
        }
        let operation = Operation::load(state_dir);
        if let Some(operation) = found
            .note(place("unfinished operation"), operation)
            .flatten()
        {
            commits.push(operation.start);
            commits.extend(operation.applying);
            commits.extend(operation.remaining);
            trees.push(operation.tree);
            for conflict in operation.conflicts.values() {
                for version in conflict.ours.iter().chain(&conflict.theirs) {
                    found.include_entry(self, version, trees);
                }
            }
        }
    }
}
