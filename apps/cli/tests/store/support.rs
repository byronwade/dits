//! A repository in a temporary directory, with short names for common steps.

use std::{collections::BTreeMap, fs, path::PathBuf};

use dits::{
    core::{Author, Commit, FileMode, Hash, Manifest, ManifestEntry},
    store::{Outcome, Repository, Status},
};
use tempfile::TempDir;

pub struct Fixture {
    pub temp: TempDir,
    pub repo: Repository,
}

impl Fixture {
    pub fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        Self { temp, repo }
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.temp.path().join(path)
    }

    pub fn write(&self, path: &str, content: impl AsRef<[u8]>) {
        let path = self.path(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    pub fn read(&self, path: &str) -> Vec<u8> {
        fs::read(self.path(path)).unwrap_or_else(|error| panic!("{path}: {error}"))
    }

    pub fn text(&self, path: &str) -> String {
        String::from_utf8(self.read(path)).unwrap()
    }

    pub fn exists(&self, path: &str) -> bool {
        self.path(path).symlink_metadata().is_ok()
    }

    pub fn remove(&self, path: &str) {
        let path = self.path(path);
        if path.is_dir() {
            fs::remove_dir_all(path).unwrap();
        } else {
            fs::remove_file(path).unwrap();
        }
    }

    pub fn add(&self, path: &str) {
        let result = self.repo.add(path).unwrap();
        assert_eq!(result.failures, []);
    }

    /// Stage everything and commit it.
    pub fn commit(&self, message: &str) -> Hash {
        self.add(".");
        self.repo.commit(message).unwrap().hash
    }

    pub fn commit_file(&self, path: &str, content: impl AsRef<[u8]>) -> Hash {
        self.write(path, content);
        self.commit(path)
    }

    pub fn branch(&self, name: &str) {
        self.repo.create_branch(name).unwrap();
    }

    pub fn switch(&self, name: &str) {
        self.repo.checkout_branch(name).unwrap();
    }

    pub fn head(&self) -> Hash {
        self.repo.head().unwrap().unwrap()
    }

    pub fn status(&self) -> Status {
        self.repo.status().unwrap()
    }

    pub fn assert_clean(&self) {
        let status = self.status();
        assert!(status.is_clean(), "{status:?}");
        assert_eq!(status.untracked, [""; 0], "{status:?}");
    }

    /// Everything a refused operation must leave alone: files, `HEAD`,
    /// branches, and what is staged.
    pub fn snapshot(&self) -> BTreeMap<String, Vec<u8>> {
        let mut snapshot = BTreeMap::new();
        for entry in walkdir::WalkDir::new(self.temp.path()) {
            let entry = entry.unwrap();
            let path = entry
                .path()
                .strip_prefix(self.temp.path())
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let is_state = path == ".dits/HEAD"
                || path == ".dits/index"
                || path == ".dits/operation.json"
                || path == ".dits/stash.json"
                || path.starts_with(".dits/refs");
            if entry.file_type().is_file() && (is_state || !path.starts_with(".dits")) {
                snapshot.insert(path, fs::read(entry.path()).unwrap());
            }
        }
        snapshot
    }

    /// Record a commit that `dits add` would not produce, as an older version
    /// or another program could have.
    pub fn craft_commit(&self, entries: impl IntoIterator<Item = ManifestEntry>) -> Hash {
        let mut tree = Manifest::new();
        for entry in entries {
            tree.add(entry);
        }
        let manifest = self.repo.objects().store_manifest(&tree).unwrap();
        let author = Author::new("Someone", "someone@example.com");
        let commit = Commit::new(self.repo.head().unwrap(), manifest, "crafted", author);
        self.repo.objects().store_commit(&commit).unwrap();
        commit.hash
    }

    /// An entry whose content is stored as one blob-sized chunk.
    pub fn stored(&self, path: &str, content: &[u8]) -> ManifestEntry {
        let chunk = dits::core::Chunk::new(content.to_vec());
        self.repo.objects().store_chunk(&chunk).unwrap();
        let mut entry = ManifestEntry::new(
            path.to_string(),
            content.len() as u64,
            chunk.hash,
            vec![dits::core::ChunkRef::new(chunk.hash, 0, content.len() as u64)],
        );
        entry.mode = FileMode::Regular;
        entry
    }

    pub fn is_on_branch(&self, name: &str) -> bool {
        fs::read_to_string(self.repo.dits_dir().join("HEAD"))
            .unwrap()
            .trim()
            == format!("ref: refs/heads/{name}")
    }
}

/// Bytes that no storage engine mistakes for text and that differ per seed.
pub fn media(seed: u64, length: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 32) as u8
        })
        .collect()
}

pub fn finished(outcome: Outcome) -> Vec<Commit> {
    match outcome {
        Outcome::Finished(applied) => applied.commits,
        other => panic!("expected the operation to finish, got {other:?}"),
    }
}

pub fn stopped(outcome: Outcome) -> Vec<String> {
    match outcome {
        Outcome::Stopped { operation, .. } => operation.conflicts.into_keys().collect(),
        other => panic!("expected the operation to stop, got {other:?}"),
    }
}
