//! Plan the entire cleanup before unlinking anything. Directory removal is
//! deliberately non-recursive. A protected or newly created child wins.

use std::{
    collections::{BTreeMap, HashSet},
    fs, io,
    path::Path,
};

use globset::{Glob, GlobSetBuilder};
use walkdir::WalkDir;

use super::{is_temporary_name, stat_cache::Fingerprint, RepoError, Repository};
use crate::{
    core::IgnoreMatcher,
    util::{metadata_component, path_is_within, validate_repo_relative_path},
};

#[derive(Default)]
pub struct CleanOptions {
    pub dry_run:        bool,
    pub force:          bool,
    pub directories:    bool,
    pub remove_ignored: bool,
    pub only_ignored:   bool,
    pub exclude:        Vec<String>,
    /// Repository-relative paths. The caller chooses the current folder.
    pub paths:          Vec<String>,
}

#[derive(Debug, Default)]
pub struct CleanResult {
    pub removed_files: Vec<String>,
    pub removed_dirs:  Vec<String>,
}

fn invalid(message: impl Into<String>) -> RepoError {
    io::Error::new(io::ErrorKind::InvalidInput, message.into()).into()
}

fn protect_parents(path: &str, protected: &mut HashSet<String>) {
    for (end, _) in path.rmatch_indices('/') {
        if !protected.insert(path[..end].to_string()) {
            break;
        }
    }
}

fn nested_repository(dir: &Path) -> io::Result<bool> {
    for marker in [".dits", ".git"] {
        match fs::symlink_metadata(dir.join(marker)) {
            Ok(_) => return Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {},
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

impl Repository {
    /// Select only untracked, regular files. Never recover from a missing or
    /// damaged index by assuming all staged files can be discarded.
    pub fn clean(&self, options: &CleanOptions, folder: &str) -> Result<CleanResult, RepoError> {
        if !options.dry_run && !options.force {
            return Err(invalid("clean requires -f to remove files or -n to preview"));
        }
        if options.only_ignored && options.remove_ignored {
            return Err(invalid("clean cannot combine -x with -X"));
        }
        let _guard = if options.dry_run {
            None
        } else {
            Some(self.lock()?)
        };
        self.ensure_no_operation()?;
        let index_path = self.state_dir().join("index");
        if !index_path.symlink_metadata()?.is_file() {
            return Err(invalid("cannot clean without a regular index"));
        }
        let index = Self::read_index(&index_path)?
            .ok_or_else(|| invalid("cannot clean without an index"))?;
        let tree = self.head_tree()?;
        let mut tracked = HashSet::new();
        let mut parents = HashSet::new();
        for path in index.entries.keys().chain(tree.entries.keys()) {
            // A case-only rename must never turn a master into a candidate.
            let key = path.to_lowercase();
            protect_parents(&key, &mut parents);
            tracked.insert(key);
        }
        let ignore = IgnoreMatcher::checked(self.work_dir())?;
        let mut excludes = GlobSetBuilder::new();
        for pattern in &options.exclude {
            excludes.add(Glob::new(pattern).map_err(|e| invalid(e.to_string()))?);
        }
        let excludes = excludes.build().map_err(|e| invalid(e.to_string()))?;
        let scopes: Vec<&str> = if options.paths.is_empty() {
            vec![folder]
        } else {
            options.paths.iter().map(String::as_str).collect()
        };
        for &path in &scopes {
            if metadata_component(path).is_some() {
                return Err(invalid(format!("cannot clean repository metadata: {path}")));
            }
            if path != "." {
                self.resolve_worktree_path(path)?;
            }
        }

        let mut files = BTreeMap::new();
        let mut directories = Vec::new();
        let mut keep = HashSet::new();
        // Walk from the root, including for explicit paths. This prevents
        // jumping past a protected ancestor via a path argument.
        let mut walk = WalkDir::new(self.work_dir())
            .min_depth(1)
            .sort_by_file_name()
            .into_iter();
        while let Some(item) = walk.next() {
            let entry = item.map_err(io::Error::other)?;
            let path = self.repo_path(entry.path())?;
            let dir = entry.file_type().is_dir();
            let key = path.to_lowercase();
            let selected = scopes.iter().any(|s| path_is_within(&path, s));
            let ancestor = dir && scopes.iter().any(|s| path_is_within(s, &path));
            let inside_tracked = parents.contains(&key);
            if (!selected && !ancestor)
                || metadata_component(&path).is_some()
                || key == ".ditsignore"
                || is_temporary_name(entry.file_name().to_str().unwrap_or(""))
                || validate_repo_relative_path(&path).is_err()
                || excludes.is_match(&path)
                || tracked.contains(&key)
                || (!dir && (inside_tracked || !entry.file_type().is_file()))
                || (dir
                    && (nested_repository(entry.path())?
                        || (!options.directories && !inside_tracked && !ancestor)))
            {
                if dir {
                    walk.skip_current_dir();
                }
                protect_parents(&path, &mut keep);
                continue;
            }

            let ignored = if dir {
                ignore.is_directory_ignored(&path)
            } else {
                ignore.is_ignored_str(&path)
            };
            let eligible = if options.only_ignored {
                ignored
            } else {
                options.remove_ignored || !ignored
            };
            if !selected
                || !eligible
                || (dir
                    && (inside_tracked || !options.directories || path_is_within(folder, &path)))
            {
                // A negated rule can re-include a child of an ignored folder.
                protect_parents(&path, &mut keep);
            } else if dir {
                directories.push(path);
            } else {
                files.insert(path, Fingerprint::of(&entry.metadata().map_err(io::Error::other)?));
            }
        }

        directories.reverse();
        directories.retain(|p| !keep.contains(p));
        if !options.dry_run {
            for (path, expected) in &files {
                let full = self.resolve_worktree_path(path)?;
                let metadata = fs::symlink_metadata(&full)?;
                if !metadata.is_file() || Fingerprint::of(&metadata) != *expected {
                    return Err(invalid(format!("'{path}' changed during clean")));
                }
                fs::remove_file(full)?;
            }
            for path in &directories {
                fs::remove_dir(self.resolve_worktree_path(path)?)?;
            }
        }
        Ok(CleanResult { removed_files: files.into_keys().collect(), removed_dirs: directories })
    }
}
