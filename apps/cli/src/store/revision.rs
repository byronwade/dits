//! Finding commits: names for them, and walks through history.
//!
//! A revision is a branch, a tag, `HEAD`, or the beginning of a commit hash,
//! optionally followed by steps into the past:
//!
//! - `main~3` is the third commit before `main`, following first parents;
//! - `main^2` is the second parent of a merge commit;
//! - `main@{1}` is where `main` pointed before it last moved.

use std::{
    collections::{BinaryHeap, HashSet},
    fs, io,
};

use chrono::{DateTime, Utc};

use super::repository::{RepoError, Repository};
use crate::core::{Commit, Hash};

/// Shorter prefixes are more likely to be a mistyped name than a hash.
const MIN_PREFIX: usize = 4;

/// One step from a commit into its past.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// `~N`: back along first parents.
    Back(usize),
    /// `^N`: to the Nth parent, counted from 1. `^0` is the commit itself.
    Parent(usize),
}

/// Split `main~3^2` into its name and steps. `None` if the steps are malformed.
fn parse_steps(text: &str) -> Option<(&str, Vec<Step>)> {
    let name_end = text.find(['~', '^']).unwrap_or(text.len());
    let (name, mut rest) = text.split_at(name_end);
    let mut steps = Vec::new();
    while let Some(marker) = rest.chars().next() {
        rest = &rest[1..];
        let digits = rest
            .find(|character: char| !character.is_ascii_digit())
            .unwrap_or(rest.len());
        let count = match &rest[..digits] {
            "" => 1,
            number => number.parse().ok()?,
        };
        rest = &rest[digits..];
        steps.push(match marker {
            '~' => Step::Back(count),
            '^' => Step::Parent(count),
            _ => return None,
        });
    }
    Some((name, steps))
}

/// A commit waiting to be visited, newest first.
struct Pending(DateTime<Utc>, Commit);

impl PartialEq for Pending {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Pending {}

impl PartialOrd for Pending {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Pending {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0
            .cmp(&other.0)
            .then_with(|| self.1.hash.cmp(&other.1.hash))
    }
}

/// Commits reachable from some starting points, newest first, each once.
pub struct History<'a> {
    repository: &'a Repository,
    pending:    BinaryHeap<Pending>,
    seen:       HashSet<Hash>,
}

impl History<'_> {
    fn enqueue(&mut self, hash: Hash) -> Result<(), RepoError> {
        if self.seen.insert(hash) {
            let commit = self.repository.load_commit(&hash)?;
            self.pending.push(Pending(commit.timestamp, commit));
        }
        Ok(())
    }
}

impl Iterator for History<'_> {
    type Item = Result<Commit, RepoError>;

    fn next(&mut self) -> Option<Self::Item> {
        let Pending(_, commit) = self.pending.pop()?;
        for parent in commit.all_parents() {
            if let Err(error) = self.enqueue(parent) {
                self.pending.clear();
                return Some(Err(error));
            }
        }
        Some(Ok(commit))
    }
}

impl Repository {
    /// The commit named by a revision, or `None` if there is no such commit.
    pub fn resolve_revision(&self, text: &str) -> Result<Option<Hash>, RepoError> {
        let Some((name, steps)) = parse_steps(text) else {
            return Ok(None);
        };
        let Some(mut hash) = self.resolve_name(name)? else {
            return Ok(None);
        };
        for step in steps {
            let next = match step {
                Step::Back(count) => self.walk_back(hash, count)?,
                Step::Parent(0) => Some(hash),
                Step::Parent(number) => self
                    .load_commit(&hash)?
                    .all_parents()
                    .get(number - 1)
                    .copied(),
            };
            match next {
                Some(next) => hash = next,
                None => return Ok(None),
            }
        }
        Ok(Some(hash))
    }

    /// The commit named by a revision. It is an error if there is none.
    pub fn find_revision(&self, text: &str) -> Result<Hash, RepoError> {
        self.resolve_revision(text)?
            .ok_or_else(|| RepoError::UnknownRevision(text.to_string()))
    }

    fn walk_back(&self, start: Hash, steps: usize) -> Result<Option<Hash>, RepoError> {
        let mut current = start;
        for _ in 0..steps {
            match self.load_commit(&current)?.parent {
                Some(parent) => current = parent,
                None => return Ok(None),
            }
        }
        Ok(Some(current))
    }

    fn resolve_name(&self, name: &str) -> Result<Option<Hash>, RepoError> {
        if let Some((name, number)) = name
            .strip_suffix('}')
            .and_then(|name| name.split_once("@{"))
        {
            return self.resolve_earlier(name, number);
        }
        if name == "@" || name.eq_ignore_ascii_case("HEAD") {
            return self.head();
        }
        if super::validate_ref_name(name).is_err() {
            return Ok(None);
        }
        if let Some(branch) = name.strip_prefix("refs/heads/") {
            return Ok(self.refs().get_branch(branch)?);
        }
        if let Some(tag) = name.strip_prefix("refs/tags/") {
            return Ok(self.refs().get_tag(tag)?);
        }
        if let Some(hash) = self.refs().get_branch(name)? {
            return Ok(Some(hash));
        }
        if let Some(hash) = self.refs().get_tag(name)? {
            return Ok(Some(hash));
        }
        self.find_commit_by_prefix(name)
    }

    /// `name@{number}`: the position before the last `number` movements.
    fn resolve_earlier(&self, name: &str, number: &str) -> Result<Option<Hash>, RepoError> {
        let Ok(number) = number.parse::<usize>() else {
            return Ok(None);
        };
        let name = if name.is_empty() { "HEAD" } else { name };
        if name != "@" && super::validate_ref_name(name).is_err() {
            return Ok(None);
        }
        let log = self.reflog(name)?;
        Ok(log.entries.get(number).map(|entry| entry.hash))
    }

    /// Find the commit whose hash begins with `prefix`.
    fn find_commit_by_prefix(&self, prefix: &str) -> Result<Option<Hash>, RepoError> {
        let is_hash = prefix.bytes().all(|byte| byte.is_ascii_hexdigit());
        if !is_hash || !(MIN_PREFIX..=64).contains(&prefix.len()) {
            return Ok(None);
        }
        let prefix = prefix.to_ascii_lowercase();
        let (fanout, rest) = prefix.split_at(2);
        let directory = self.dits_dir().join("objects").join("commits").join(fanout);
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut found = Vec::new();
        for entry in entries {
            let name = entry?.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(rest) {
                found.extend(Hash::from_hex(&format!("{fanout}{name}")).ok());
            }
        }
        match found.as_slice() {
            [] => Ok(None),
            [hash] => Ok(Some(*hash)),
            _ => {
                found.sort();
                Err(RepoError::AmbiguousRevision(prefix, found))
            },
        }
    }

    /// All commits reachable from `starts`, newest first.
    pub fn history(&self, starts: &[Hash]) -> Result<History<'_>, RepoError> {
        let mut history =
            History { repository: self, pending: BinaryHeap::new(), seen: HashSet::new() };
        for start in starts {
            history.enqueue(*start)?;
        }
        Ok(history)
    }

    /// The newest `limit` commits of the current history, including commits
    /// that were merged into it.
    pub fn log(&self, limit: usize) -> Result<Vec<Commit>, RepoError> {
        match self.head()? {
            Some(head) => self.history(&[head])?.take(limit).collect(),
            None => Ok(Vec::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::{tempdir, TempDir};

    use super::*;
    use crate::store::Outcome;

    #[test]
    fn steps_are_split_from_the_name() {
        use Step::{Back, Parent};
        assert_eq!(parse_steps("main"), Some(("main", vec![])));
        assert_eq!(parse_steps("HEAD~"), Some(("HEAD", vec![Back(1)])));
        assert_eq!(parse_steps("v1^2~3^"), Some(("v1", vec![Parent(2), Back(3), Parent(1)])));
        assert_eq!(parse_steps("main~x"), None);
        assert_eq!(parse_steps("main~99999999999999999999999"), None);
    }

    fn commit_file(repo: &Repository, name: &str) -> Hash {
        fs::write(repo.work_dir().join(name), name).unwrap();
        repo.add(name).unwrap();
        repo.commit(name).unwrap().hash
    }

    /// `base` with two branches from it, merged on `main`.
    fn merged_history() -> (TempDir, Repository, [Hash; 4]) {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let base = commit_file(&repo, "base.txt");
        repo.create_branch("feature").unwrap();
        let ours = commit_file(&repo, "ours.txt");
        repo.checkout_branch("feature").unwrap();
        let theirs = commit_file(&repo, "theirs.txt");
        repo.checkout_branch("main").unwrap();
        let merge = match repo.merge(&theirs, "feature", "merge feature").unwrap() {
            Outcome::Finished(applied) => applied.commits[0].hash,
            other => panic!("expected a merge commit, got {other:?}"),
        };
        (temp, repo, [base, ours, theirs, merge])
    }

    #[test]
    fn parents_and_ancestors_can_be_named() {
        let (_temp, repo, [base, ours, theirs, merge]) = merged_history();
        for (text, expected) in [
            ("HEAD", Some(merge)),
            ("@", Some(merge)),
            ("main", Some(merge)),
            ("refs/heads/feature", Some(theirs)),
            ("HEAD^", Some(ours)),
            ("HEAD^1", Some(ours)),
            ("HEAD^2", Some(theirs)),
            ("HEAD^2~1", Some(base)),
            ("HEAD~2", Some(base)),
            ("HEAD^0", Some(merge)),
            ("HEAD^3", None),
            ("HEAD~3", None),
            ("nothing", None),
            ("", None),
            ("../HEAD", None),
        ] {
            assert_eq!(repo.resolve_revision(text).unwrap(), expected, "{text}");
        }
        assert!(matches!(repo.find_revision("HEAD^3"), Err(RepoError::UnknownRevision(_))));
    }

    #[test]
    fn hash_prefixes_work_in_either_case() {
        let (_temp, repo, [base, ..]) = merged_history();
        let hex = base.to_hex();
        for prefix in [&hex[..], &hex[..12], &hex[..12].to_uppercase()] {
            assert_eq!(repo.resolve_revision(prefix).unwrap(), Some(base), "{prefix}");
        }
        assert_eq!(repo.resolve_revision(&hex[..3]).unwrap(), None);
    }

    #[test]
    fn an_ambiguous_prefix_is_an_error() {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let directory = repo.dits_dir().join("objects/commits/ab");
        fs::create_dir_all(&directory).unwrap();
        for last in ["0", "1"] {
            fs::write(directory.join(format!("cd{}{last}", "0".repeat(59))), "").unwrap();
        }
        assert!(matches!(
            repo.resolve_revision("abcd"),
            Err(RepoError::AmbiguousRevision(_, found)) if found.len() == 2
        ));
    }

    #[test]
    fn earlier_positions_can_be_named() {
        let (_temp, repo, [base, ours, _, merge]) = merged_history();
        repo.move_head(&base, "reset: moving to base").unwrap();
        for (text, expected) in [
            ("HEAD@{0}", Some(base)),
            ("HEAD@{1}", Some(merge)),
            ("main@{2}", Some(ours)),
            ("main@{1}^2~1", Some(base)),
            ("main@{40}", None),
            ("main@{x}", None),
        ] {
            assert_eq!(repo.resolve_revision(text).unwrap(), expected, "{text}");
        }
    }

    #[test]
    fn history_includes_merged_commits_once_and_newest_first() {
        let (_temp, repo, [base, ours, theirs, merge]) = merged_history();
        let log: Vec<Hash> = repo
            .log(10)
            .unwrap()
            .iter()
            .map(|commit| commit.hash)
            .collect();
        assert_eq!(log, [merge, theirs, ours, base]);
        assert_eq!(repo.log(2).unwrap().len(), 2);
    }
}
