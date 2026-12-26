//! Short, durable first-parent searches. All checkout decisions stay in
//! the storage layer. A virtual search only reads commits and changes
//! its own small per-working-tree file.

use std::{
    fs,
    io::{self, Read},
    path::Path,
};

use serde::{Deserialize, Serialize};

use super::{
    atomic::{replace_file, sync_directory},
    recipe::invalid,
    validate_ref_name, RepoError, Repository,
};
use crate::core::Hash;

const NAME: &str = "BISECT";
const LIMIT: usize = 1 << 20;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    version:     u8,
    original:    Hash,
    branch:      Option<String>,
    no_checkout: bool,
    good:        Option<Hash>,
    bad:         Option<Hash>,
    tested:      u32,
}

// Read previous state only for reset and reachability. The old search
// stored all intermediate commits, with no trustworthy search bounds.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Legacy {
    original_head: String,
    good:          Option<Hash>,
    bad:           Option<Hash>,
    current:       Option<Hash>,
    good_commits:  Vec<Hash>,
    bad_commits:   Vec<Hash>,
    commits:       Vec<Hash>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Record {
    Search(Search),
    Legacy(Legacy),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BisectStatus {
    pub good:        Option<Hash>,
    pub bad:         Option<Hash>,
    pub next:        Option<Hash>,
    pub no_checkout: bool,
    pub tested:      u32,
    /// Number of possible first bad revisions, including the known bad.
    pub candidates:  usize,
}

impl BisectStatus {
    pub fn result(&self) -> Option<Hash> {
        self.bad.filter(|_| self.candidates == 1)
    }
}

fn load(root: &Path) -> Result<Option<Record>, RepoError> {
    let file = root.join(NAME);
    match file.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(m) if !m.is_file() || m.len() > LIMIT as u64 => {
            return Err(invalid("invalid or oversized bisect state"))
        },
        Ok(_) => (),
    }
    let mut bytes = Vec::new();
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options
        .open(file)?
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT {
        return Err(invalid("oversized bisect state"));
    }
    let record: Record =
        serde_json::from_slice(&bytes).map_err(|_| invalid("could not read bisect state"))?;
    if let Record::Search(s) = &record {
        if s.version != 2 || s.tested > 64 || s.tested > 0 && (s.good.is_none() || s.bad.is_none())
        {
            return Err(invalid("unsupported or inconsistent bisect state"));
        }
        if let Some(name) = &s.branch {
            validate_ref_name(name)?;
        }
    }
    Ok(Some(record))
}

fn active(root: &Path) -> Result<Search, RepoError> {
    match load(root)? {
        Some(Record::Search(s)) => Ok(s),
        Some(Record::Legacy(_)) => {
            Err(invalid("old bisect state. Run 'dits bisect reset' before starting a new search"))
        },
        None => Err(invalid("no bisect session. Run 'dits bisect start' first")),
    }
}

fn save(root: &Path, search: &Search) -> Result<(), RepoError> {
    let data = serde_json::to_vec(search).map_err(|_| invalid("could not encode bisect state"))?;
    if data.len() > LIMIT {
        return Err(invalid("oversized bisect state"));
    }
    replace_file(root, &root.join(NAME), &data)?;
    Ok(())
}

pub(super) fn roots(root: &Path) -> Result<Vec<Hash>, RepoError> {
    let mut commits = Vec::new();
    match load(root)? {
        None => (),
        Some(Record::Search(s)) => {
            commits.push(s.original);
            commits.extend(s.good);
            commits.extend(s.bad);
        },
        Some(Record::Legacy(s)) => {
            if let Ok(h) = Hash::from_hex(&s.original_head) {
                commits.push(h);
            }
            commits.extend(s.good);
            commits.extend(s.bad);
            commits.extend(s.current);
            commits.extend(s.good_commits);
            commits.extend(s.bad_commits);
            commits.extend(s.commits);
        },
    }
    Ok(commits)
}

impl Repository {
    pub fn bisect_start(&self, no_checkout: bool) -> Result<(), RepoError> {
        let _guard = self.lock()?;
        self.ensure_no_operation()?;
        if load(self.state_dir())?.is_some() {
            return Err(invalid("bisect already in progress"));
        }
        let original = self.head()?.ok_or(RepoError::NoCommits)?;
        self.load_commit(&original)?;
        let state = Search {
            version: 2,
            original,
            branch: self.current_branch()?,
            no_checkout,
            good: None,
            bad: None,
            tested: 0,
        };
        save(self.state_dir(), &state)
    }

    /// Rebuild the bounded interval (good, bad] from immutable parent
    /// pointers. Discard the ruled-out half on every classification.
    fn interval(&self, state: &Search) -> Result<BisectStatus, RepoError> {
        let mut result = BisectStatus {
            good:        state.good,
            bad:         state.bad,
            next:        None,
            no_checkout: state.no_checkout,
            tested:      state.tested,
            candidates:  0,
        };
        if let (Some(good), Some(bad)) = (state.good, state.bad) {
            if good == bad {
                return Err(invalid("good and bad must be different revisions"));
            }
            self.load_commit(&good)?;
            let mut chain = Vec::new();
            let mut p = bad;
            while p != good {
                if chain.len() >= LIMIT {
                    return Err(invalid("bisect interval exceeds 1,048,576 revisions"));
                }
                chain.push(p);
                p = self.load_commit(&p)?.parent.ok_or_else(|| {
                    invalid("good revision must be a first-parent ancestor of bad")
                })?;
            }
            result.candidates = chain.len();
            result.next = (chain.len() > 1).then(|| chain[chain.len() / 2]);
        }
        Ok(result)
    }

    pub fn bisect_status(&self) -> Result<Option<BisectStatus>, RepoError> {
        match load(self.state_dir())? {
            None => Ok(None),
            Some(Record::Search(s)) => self.interval(&s).map(Some),
            Some(Record::Legacy(_)) => Err(invalid(
                "previous bisect format. Use 'dits bisect reset' to restore the original checkout",
            )),
        }
    }

    pub fn bisect_mark(
        &self,
        good: bool,
        revision: Option<&str>,
    ) -> Result<BisectStatus, RepoError> {
        let _guard = self.lock()?;
        self.ensure_no_operation()?;
        let mut state = active(self.state_dir())?;
        let before = self.interval(&state)?;
        if before.result().is_some() {
            return Err(invalid("bisect complete. Run 'dits bisect reset' to finish"));
        }
        let chosen = match (revision, before.next) {
            (Some(name), _) => self.find_revision(name)?,
            (None, Some(hash)) if state.no_checkout => hash,
            _ => self.head()?.ok_or(RepoError::NoCommits)?,
        };
        self.load_commit(&chosen)?;
        if let Some(pending) = before.next {
            if chosen != pending
                || !state.no_checkout
                    && (self.head()? != Some(pending) || self.current_branch()?.is_some())
            {
                return Err(invalid(format!(
                    "expected candidate {pending}. Use 'dits bisect resume' or 'dits bisect reset'"
                )));
            }
            state.tested += 1;
        } else if (good && state.good.is_some()) || (!good && state.bad.is_some()) {
            return Err(invalid("mark the other endpoint first or reset the search"));
        }
        if good {
            state.good = Some(chosen);
        } else {
            state.bad = Some(chosen);
        }
        let next = self.interval(&state)?;
        if !state.no_checkout {
            if let Some(hash) = next.next {
                self.checkout(&hash)?;
            }
        }
        // The start record is durable before any checkout. If saving
        // fails, reset and resume still have the earlier checked state.
        save(self.state_dir(), &state)?;
        Ok(next)
    }

    pub fn bisect_resume(&self) -> Result<BisectStatus, RepoError> {
        let _guard = self.lock()?;
        let status = self.interval(&active(self.state_dir())?)?;
        if let Some(hash) = status.next.filter(|_| !status.no_checkout) {
            self.checkout(&hash)?;
        }
        Ok(status)
    }

    /// Return the restored revision for a search that uses checkouts.
    /// If the initial branch has moved, preserve it and detach at the exact
    /// initial commit. Never rewrite another branch or erase local changes.
    pub fn bisect_reset(&self) -> Result<Option<Hash>, RepoError> {
        let _guard = self.lock()?;
        let root = self.state_dir();
        let Some(record) = load(root)? else {
            return Ok(None);
        };
        let target = match record {
            Record::Search(s) => {
                if s.no_checkout {
                    None
                } else {
                    Some((s.original, s.branch))
                }
            },
            Record::Legacy(old) => {
                let name = old.original_head;
                if let Ok(id) = Hash::from_hex(&name) {
                    Some((id, None))
                } else {
                    validate_ref_name(&name)?;
                    let id = self
                        .refs()
                        .get_branch(&name)?
                        .ok_or_else(|| RepoError::UnknownRevision(name.clone()))?;
                    Some((id, Some(name)))
                }
            },
        };
        let mut restored = None;
        if let Some((hash, branch)) = target {
            self.load_commit(&hash)?;
            if self.current_branch()? != branch || self.head()? != Some(hash) {
                let same = if let Some(name) = &branch {
                    self.refs().get_branch(name)? == Some(hash)
                        && self
                            .branch_user(name)?
                            .is_none_or(|owner| owner == self.work_dir())
                } else {
                    false
                };
                if let Some(name) = branch.filter(|_| same) {
                    self.checkout_branch(&name)?;
                } else {
                    self.checkout(&hash)?;
                }
            }
            restored = Some(hash);
        }
        fs::remove_file(root.join(NAME))?;
        sync_directory(root);
        Ok(restored)
    }
}
