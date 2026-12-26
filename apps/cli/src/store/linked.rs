//! Registration and retirement of linked working trees. A registration is
//! state, including a potentially unique index. It is never recursively
//! deleted. Only an explicitly requested, fully verified clean checkout may
//! have its recorded copies unlinked.
use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{bail, ensure, Context, Result};
use walkdir::WalkDir;

use super::{
    atomic::sync_directory, hash_file, validate_new_ref_name, OverwritePolicy, RefStore,
    Repository, VerifyOnly,
};
use crate::{
    core::{FileMode, FileStatus, Manifest},
    util::{metadata_component, safe_join_repo_path},
};

const MAX_POINTER: u64 = 32 << 10;

pub(super) fn read_pointer(path: &Path) -> io::Result<String> {
    let meta = path.symlink_metadata()?;
    if !meta.is_file() || meta.len() > MAX_POINTER {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid worktree pointer"));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut value = String::new();
    options
        .open(path)?
        .take(MAX_POINTER + 1)
        .read_to_string(&mut value)?;
    let line = value.trim_end_matches(['\n', '\r']);
    if value.len() as u64 > MAX_POINTER || line.contains(['\n', '\r', '\0']) || line.trim() != line
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid worktree pointer"));
    }
    Ok(line.to_string())
}

fn new_file(path: &Path, text: &str) -> Result<()> {
    ensure!(
        (text.len() as u64) < MAX_POINTER && !text.contains(['\r', '\n', '\0']),
        "invalid worktree metadata"
    );
    let mut out = OpenOptions::new().create_new(true).write(true).open(path)?;
    writeln!(out, "{text}")?;
    out.sync_all()?;
    sync_directory(path.parent().context("no parent")?);
    Ok(())
}

fn absent(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

fn directory(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => {},
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {},
        Err(e) => return Err(e.into()),
    }
    ensure!(path.symlink_metadata()?.is_dir(), "expected real directory at {}", path.display());
    Ok(())
}

fn safe_location(path: &Path) -> Result<&str> {
    let text = path
        .to_str()
        .context("worktree paths must be valid UTF-8")?;
    ensure!(
        path.is_absolute() && text.trim() == text && !text.contains(['\r', '\n', '\0']),
        "invalid worktree path"
    );
    for part in path.components() {
        let component = part.as_os_str().to_string_lossy();
        ensure!(
            metadata_component(&component).is_none(),
            "worktree cannot be inside repository metadata"
        );
    }
    Ok(text)
}

/// Determine the absolute destination before creating anything. In
/// particular a missing ancestor must not be created under .dits or .git.
fn destination(path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .context("worktree path needs a directory name")?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut cursor = parent;
    let mut missing = Vec::new();
    while absent(cursor)? {
        missing.push(cursor.file_name().context("unresolvable worktree parent")?);
        cursor = cursor
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
    }
    let mut full = cursor.canonicalize()?;
    for component in missing.into_iter().rev() {
        full.push(component);
    }
    full.push(name);
    safe_location(&full)?;
    Ok(full)
}

/// Linked state under .dits/worktrees or the main checkout itself.
#[derive(Debug)]
pub struct WorkingTree {
    pub path:        PathBuf,
    pub state:       PathBuf,
    pub head:        String,
    pub main:        bool,
    pub lock_reason: Option<String>,
    pub absent:      bool,
}

impl Repository {
    pub fn registered_trees(&self) -> Result<Vec<WorkingTree>> {
        let mut registrations = Vec::new();
        for (path, state) in self.working_trees()? {
            let main = state == self.dits_dir();
            if !main {
                safe_location(&path)?;
                ensure!(
                    read_pointer(&state.join("gitdir"))? == path.join(".dits").to_string_lossy(),
                    "invalid linked path"
                );
            }
            let lock = state.join("locked");
            let lock_reason = if main || absent(&lock)? {
                None
            } else {
                Some(read_pointer(&lock)?)
            };
            let head = read_pointer(&state.join("HEAD"))?;
            registrations.push(WorkingTree {
                main,
                head,
                state,
                absent: absent(&path)?,
                lock_reason,
                path,
            });
        }
        Ok(registrations)
    }

    /// Named branches must already exist. With no branch, create one
    /// named for the destination at the caller's current commit.
    pub fn add_working_tree(
        &self,
        path: &Path,
        branch: Option<&str>,
        force: bool,
    ) -> Result<PathBuf> {
        let _lock = self.lock()?;
        let path = destination(path)?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid directory name")?;
        let selected = branch.unwrap_or(name);
        validate_new_ref_name(selected)?;
        ensure!(
            self.branch_user(selected)?.is_none(),
            "branch '{selected}' is already checked out"
        );
        let target = match branch {
            Some(name) => self
                .refs()
                .get_branch(name)?
                .with_context(|| format!("no such branch '{name}'"))?,
            None => {
                ensure!(
                    !self.branch_exists(name)?,
                    "branch '{name}' exists. Select it with --branch"
                );
                self.head()?
                    .context("commit before creating a working tree")?
            },
        };
        ensure!(
            !self
                .registered_trees()?
                .iter()
                .any(|tree| tree.path == path),
            "path already registered"
        );
        let existing = !absent(&path)?;
        if existing {
            ensure!(
                force && path.symlink_metadata()?.is_dir() && fs::read_dir(&path)?.next().is_none(),
                "worktree destination must be new, or empty with --force"
            );
        }
        let tree = self.manifest_of(&target)?;
        for (name, entry) in tree.iter() {
            ensure!(metadata_component(name).is_none(), "metadata in target");
            self.check_restorable(entry)?;
        }
        let parent = path.parent().context("missing worktree parent")?;
        fs::create_dir_all(parent)?;
        ensure!(parent.canonicalize()? == parent, "worktree parent changed");
        if !existing {
            fs::create_dir(&path)?;
        }
        ensure!(
            path.canonicalize()? == path && fs::read_dir(&path)?.next().is_none(),
            "destination changed"
        );
        let root = self.dits_dir().join("worktrees");
        directory(&root)?;
        let admin = root.join(uuid::Uuid::new_v4().simple().to_string());
        fs::create_dir(&admin)?;
        let marker = path.join(".dits");
        new_file(&admin.join("gitdir"), marker.to_str().context("invalid marker path")?)?;
        // A failed checkout remains detached and inspectable. Do not
        // publish a branch or clear any files that appeared concurrently.
        new_file(&admin.join("HEAD"), &target.to_hex())?;
        new_file(
            &marker,
            &format!("gitdir: {}", admin.to_str().context("invalid administrative path")?),
        )?;
        let linked = self.linked_while_locked(&path)?;
        ensure!(linked.state_dir() == admin && linked.work_dir() == path, "registration changed");
        linked
            .move_worktree_to(&target, OverwritePolicy::Preserve)
            .context(
                "checkout interrupted. The linked directory remains available for inspection",
            )?;
        // Empty or all-excluded checkouts must still have an independent index.
        if absent(&admin.join("index"))? {
            linked.save_index(&Self::index_for(&tree, Some(target)))?;
        }
        if branch.is_none() {
            self.create_branch_at(selected, &target)?;
        }
        linked.refs().set_head_branch(selected)?;
        Ok(path)
    }

    fn registration(&self, path: &Path) -> Result<(WorkingTree, Self)> {
        ensure!(path.symlink_metadata()?.is_dir(), "expected a working tree directory");
        let path = path.canonicalize()?;
        let mut found = self
            .registered_trees()?
            .into_iter()
            .filter(|t| t.path == path && !t.main);
        let registration = found.next().context("not a registered linked worktree")?;
        ensure!(found.next().is_none(), "duplicate worktree registration");
        let linked = Self::open_read_only(&path)?;
        ensure!(
            linked.work_dir() == path
                && linked.state_dir() == registration.state
                && linked.dits_dir() == self.dits_dir(),
            "worktree links disagree"
        );
        Ok((registration, linked))
    }

    pub fn set_working_tree_lock(&self, path: &Path, reason: Option<&str>) -> Result<()> {
        let _guard = self.lock()?;
        let (tree, _) = self.registration(path)?;
        let file = tree.state.join("locked");
        if let Some(text) = reason {
            ensure!(text.trim() == text, "invalid lock reason");
            new_file(&file, text)?;
        } else if tree.lock_reason.is_some() {
            fs::remove_file(&file)?;
            sync_directory(&tree.state);
        }
        Ok(())
    }

    /// A missing directory need not mean a discarded index. A removable
    /// drive might be offline. Only retire definitely clean registrations.
    fn clean_state(&self, tree: &WorkingTree) -> Result<Manifest> {
        ensure!(!tree.main && tree.lock_reason.is_none(), "locked or primary worktree");
        let state = &tree.state;
        ensure!(absent(&state.join("BISECT"))?, "finish the bisect first");
        ensure!(absent(&state.join("operation.json"))?, "finish the outstanding operation first");
        let journal = state.join("updates");
        ensure!(
            absent(&journal)?
                || (journal.symlink_metadata()?.is_dir()
                    && fs::read_dir(journal)?.next().is_none()),
            "recover interrupted file writes first"
        );
        let refs = RefStore::for_worktree(self.dits_dir(), state);
        let branch = refs
            .current_branch()?
            .context("preserve the detached commit on a branch before removal")?;
        let head = refs
            .get_branch(&branch)?
            .context("worktree branch is missing")?;
        let committed = self.manifest_of(&head)?;
        let file = state.join("index");
        ensure!(file.symlink_metadata()?.is_file(), "missing worktree index");
        let index = Self::read_index(&file)?.context("missing worktree index")?;
        ensure!(index.base_commit == Some(head), "index is not based on the working tree HEAD");
        let mut staged = Manifest::new();
        for entry in index.entries.values() {
            ensure!(entry.status == FileStatus::Unchanged, "worktree has staged files");
            staged.add(entry.to_manifest_entry());
        }
        ensure!(staged.hash() == committed.hash(), "worktree has staged changes");
        Ok(committed)
    }

    fn retire(&self, state: &Path) -> Result<PathBuf> {
        let folder = self.dits_dir().join("retired-worktrees");
        directory(&folder)?;
        let dest = folder.join(uuid::Uuid::new_v4().simple().to_string());
        fs::rename(state, &dest)?;
        sync_directory(&folder);
        sync_directory(&self.dits_dir().join("worktrees"));
        Ok(dest)
    }

    pub fn prune_working_trees(&self, dry_run: bool) -> Result<Vec<PathBuf>> {
        let _guard = self.lock()?;
        let mut paths = Vec::new();
        for tree in self.registered_trees()? {
            if tree.main || !tree.absent || tree.lock_reason.is_some() {
                continue;
            }
            if self.clean_state(&tree).is_err() {
                continue;
            }
            if !dry_run && absent(&tree.path)? {
                self.retire(&tree.state)?;
            }
            paths.push(tree.path);
        }
        Ok(paths)
    }

    pub fn remove_working_tree(&self, path: &Path, remove_files: bool) -> Result<()> {
        let _guard = self.lock()?;
        let (tree, linked) = self.registration(path)?;
        ensure!(tree.path != self.work_dir(), "run removal from another worktree");
        let committed = self.clean_state(&tree)?;
        let marker = tree.path.join(".dits");
        let mut allowed = BTreeSet::new();
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        for (name, entry) in committed.iter() {
            let full = safe_join_repo_path(&tree.path, name)?;
            if linked.is_sparse_excluded(name) && absent(&full)? {
                continue;
            }
            ensure!(
                full.symlink_metadata()?.is_file()
                    && hash_file(&full)? == (entry.content_hash, entry.size)
                    && linked
                        .is_file_executable(name)?
                        .is_none_or(|x| x == (entry.mode == FileMode::Executable)),
                "modified file '{name}'. Save the changes before removing this working tree"
            );
            if remove_files {
                // The checkout may be the only sound copy after disk damage.
                linked.materialize(entry, &mut VerifyOnly)?;
                allowed.extend(
                    full.ancestors()
                        .take_while(|p| *p != tree.path)
                        .map(Path::to_path_buf),
                );
                files.push((name, entry));
            }
        }
        if remove_files {
            for item in WalkDir::new(&tree.path).follow_links(false).min_depth(1) {
                let item = item?;
                if item.path() == marker {
                    continue;
                }
                ensure!(
                    allowed.contains(item.path()) && !item.file_type().is_symlink(),
                    "untracked, ignored or unsafe item '{}'. Refusing removal",
                    item.path().display()
                );
                if item.file_type().is_dir() {
                    dirs.push(item.into_path());
                }
            }
            for (name, entry) in files {
                let full = safe_join_repo_path(&tree.path, name)?;
                ensure!(
                    full.symlink_metadata()?.is_file()
                        && hash_file(&full)? == (entry.content_hash, entry.size),
                    "file changed during removal"
                );
                fs::remove_file(full)?;
            }
            for path in dirs.into_iter().rev() {
                fs::remove_dir(path)?;
            }
        }
        // Re-check the links before detaching. Archive even a clean index,
        // and restore its original name if detaching the marker fails.
        self.registration(&tree.path)?;
        let retired = self.retire(&tree.state)?;
        if let Err(e) = fs::remove_file(&marker) {
            fs::rename(retired, tree.state)?;
            bail!("could not detach worktree: {e}");
        }
        if remove_files {
            fs::remove_dir(&tree.path)?;
        }
        Ok(())
    }
}
