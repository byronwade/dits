//! History of the positions of `HEAD` and branches.
//!
//! Resetting, rebasing, or deleting a branch leaves commits that no ref names
//! any more. The log is how they are found again, so every movement goes
//! through the functions in this module. They write the log entry first and
//! move the ref second: a crash in between leaves an entry too many, never one
//! too few.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{
    atomic::replace_file,
    refs::validate_ref_name,
    repository::{RepoError, Repository},
};
use crate::core::Hash;

/// Older entries are dropped.
const MAX_ENTRIES: usize = 1000;

/// One recorded movement.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReflogEntry {
    /// The commit hash after this action.
    pub hash:      Hash,
    /// The previous commit hash (if any).
    pub previous:  Option<Hash>,
    /// Description of the action.
    pub action:    String,
    /// Timestamp of the action.
    pub timestamp: DateTime<Utc>,
}

/// Recorded movements of one ref, newest first.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Reflog {
    pub entries: Vec<ReflogEntry>,
}

impl Reflog {
    /// Read a log. One that does not exist yet is empty.
    pub(crate) fn load(path: &Path) -> Result<Self, RepoError> {
        match fs::read(path) {
            Ok(data) => Ok(serde_json::from_slice(&data)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }

    /// Every commit the log mentions.
    pub fn commits(&self) -> impl Iterator<Item = Hash> + '_ {
        self.entries
            .iter()
            .flat_map(|entry| entry.previous.into_iter().chain([entry.hash]))
    }
}

impl Repository {
    /// Recorded movements of `HEAD` or of a branch, given as `main` or
    /// `refs/heads/main`.
    pub fn reflog(&self, name: &str) -> Result<Reflog, RepoError> {
        let ref_name = match name {
            "@" => "HEAD".to_string(),
            name if name.eq_ignore_ascii_case("HEAD") => "HEAD".to_string(),
            name if name.starts_with("refs/") => name.to_string(),
            name => format!("refs/heads/{name}"),
        };
        Reflog::load(&self.reflog_path(&ref_name)?)
    }

    pub(crate) fn reflog_path(&self, ref_name: &str) -> Result<PathBuf, RepoError> {
        validate_ref_name(ref_name)?;
        // Every working tree has its own `HEAD`; branches are shared.
        let base = if ref_name == "HEAD" {
            self.state_dir()
        } else {
            self.dits_dir()
        };
        Ok(crate::util::safe_join_repo_path(base, &format!("logs/{ref_name}"))?)
    }

    fn record_move(
        &self,
        ref_name: &str,
        previous: Option<Hash>,
        hash: &Hash,
        action: &str,
    ) -> Result<(), RepoError> {
        let path = self.reflog_path(ref_name)?;
        let mut log = match self.reflog(ref_name) {
            Ok(log) => log,
            // A damaged log must not stop work. Its content is kept for a
            // person to look at.
            Err(RepoError::Json(_)) => {
                set_aside(self.dits_dir(), &path, "reflog")?;
                Reflog::default()
            },
            Err(error) => return Err(error),
        };
        log.entries.insert(
            0,
            ReflogEntry {
                hash: *hash,
                previous,
                action: action.to_string(),
                timestamp: Utc::now(),
            },
        );
        log.entries.truncate(MAX_ENTRIES);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(replace_file(self.dits_dir(), &path, &serde_json::to_vec_pretty(&log)?)?)
    }

    /// Point a branch at `commit`.
    pub fn move_branch(&self, branch: &str, commit: &Hash, action: &str) -> Result<(), RepoError> {
        let _lock = self.lock()?;
        let previous = self.refs().get_branch(branch)?;
        self.record_move(&format!("refs/heads/{branch}"), previous, commit, action)?;
        Ok(self.refs().set_branch(branch, commit)?)
    }

    /// Point the current branch, or a detached `HEAD`, at `commit`.
    pub fn move_head(&self, commit: &Hash, action: &str) -> Result<(), RepoError> {
        let _lock = self.lock()?;
        self.record_move("HEAD", self.head()?, commit, action)?;
        match self.current_branch()? {
            Some(branch) => self.move_branch(&branch, commit, action),
            None => Ok(self.refs().set_head_detached(commit)?),
        }
    }

    /// Make `branch`, which must exist, the current branch.
    pub fn attach_head(&self, branch: &str, action: &str) -> Result<(), RepoError> {
        let _lock = self.lock()?;
        let commit = self
            .refs()
            .get_branch(branch)?
            .ok_or_else(|| RepoError::UnknownRevision(branch.to_string()))?;
        self.record_move("HEAD", self.head()?, &commit, action)?;
        Ok(self.refs().set_head_branch(branch)?)
    }

    /// Leave the current branch and point `HEAD` directly at `commit`.
    pub fn detach_head(&self, commit: &Hash, action: &str) -> Result<(), RepoError> {
        let _lock = self.lock()?;
        self.record_move("HEAD", self.head()?, commit, action)?;
        Ok(self.refs().set_head_detached(commit)?)
    }
}

/// Move a file that cannot be used out of the way without deleting it.
pub(crate) fn set_aside(directory: &Path, path: &Path, kind: &str) -> io::Result<PathBuf> {
    let name = format!("damaged-{kind}-{}", uuid::Uuid::new_v4().simple());
    let destination = directory.join(name);
    fs::rename(path, &destination)?;
    Ok(destination)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn committed(repo: &Repository, message: &str) -> Hash {
        fs::write(repo.work_dir().join("notes.txt"), message).unwrap();
        repo.add("notes.txt").unwrap();
        repo.commit(message).unwrap().hash
    }

    #[test]
    fn every_movement_is_recorded_for_head_and_the_branch() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let first = committed(&repo, "first");
        let second = committed(&repo, "second");
        repo.move_head(&first, "reset: moving to HEAD~1").unwrap();
        repo.detach_head(&second, "checkout: moving to second")
            .unwrap();
        repo.attach_head("main", "checkout: moving to main")
            .unwrap();

        let positions = |name: &str| {
            repo.reflog(name)
                .unwrap()
                .entries
                .iter()
                .map(|entry| (entry.previous, entry.hash))
                .collect::<Vec<_>>()
        };
        let on_main = [(Some(second), first), (Some(first), second), (None, first)];
        assert_eq!(positions("refs/heads/main"), on_main);
        assert_eq!(positions("HEAD")[..2], [(Some(second), first), (Some(first), second)]);
        assert_eq!(positions("HEAD")[2..], on_main);
    }

    #[test]
    fn a_damaged_log_does_not_stop_a_commit() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        committed(&repo, "first");
        fs::write(repo.reflog_path("HEAD").unwrap(), "{ cut off").unwrap();
        assert!(repo.reflog("HEAD").is_err());

        committed(&repo, "second");

        assert_eq!(repo.reflog("HEAD").unwrap().entries.len(), 1);
        let kept = fs::read_dir(repo.dits_dir())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("damaged-reflog"))
            })
            .unwrap();
        assert_eq!(fs::read(kept).unwrap(), b"{ cut off");
    }

    #[test]
    fn log_names_are_confined_to_repository_metadata() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();

        assert_eq!(
            repo.reflog_path("refs/heads/feature/editor").unwrap(),
            repo.dits_dir()
                .canonicalize()
                .unwrap()
                .join("logs/refs/heads/feature/editor")
        );
        for invalid in ["", ".", "..", "../HEAD", "/absolute", "refs/../../HEAD"] {
            assert!(repo.reflog_path(invalid).is_err(), "accepted {invalid}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn logs_are_not_written_through_a_symbolic_link() {
        let temp = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        std::os::unix::fs::symlink(outside.path(), repo.dits_dir().join("logs")).unwrap();

        assert!(repo.reflog_path("HEAD").is_err());
    }
}
