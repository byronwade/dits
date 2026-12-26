//! The repository a command works on, and the folder it was started in.
//!
//! People type paths relative to the folder they are in. The storage core knows
//! only paths relative to the repository. This is the one place where the first
//! becomes the second, and back again for display.

use std::{
    env,
    path::{Component, Path, PathBuf},
};

use anyhow::{bail, Context, Result};

use crate::store::Repository;

/// An open repository together with the current folder.
pub struct Workspace {
    pub repo: Repository,
    /// Canonical location of the working tree.
    root:     PathBuf,
    /// The current folder relative to it. Empty at the top.
    folder:   Vec<String>,
}

impl Workspace {
    /// Open the repository that contains the current folder.
    pub fn open() -> Result<Self> {
        Self::new(Repository::open(Path::new("."))?)
    }

    /// Open it for a command that must not change anything in it.
    pub fn open_read_only() -> Result<Self> {
        Self::new(Repository::open_read_only(Path::new("."))?)
    }

    fn new(repo: Repository) -> Result<Self> {
        let current = env::current_dir()
            .and_then(|folder| folder.canonicalize())
            .context("the current folder is not accessible")?;
        let root = repo.work_dir().canonicalize()?;
        let folder = current
            .strip_prefix(&root)
            .context("the current folder is outside the repository")?
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect();
        Ok(Self { repo, root, folder })
    }

    /// The repository path for something the user typed. The top of the
    /// repository is `.`.
    pub fn path(&self, typed: &str) -> Result<String> {
        if typed.is_empty() {
            bail!("a path must not be empty");
        }
        let mut path = Path::new(typed);
        let mut parts = self.folder.clone();
        if path.is_absolute() {
            parts.clear();
            // Compare locations instead of spellings, because the repository
            // may have been reached through a symbolic link. Links inside it
            // are not followed.
            let root = path
                .ancestors()
                .find(|ancestor| {
                    ancestor
                        .canonicalize()
                        .is_ok_and(|location| location == self.root)
                })
                .with_context(|| format!("'{typed}' is outside the repository"))?;
            path = path.strip_prefix(root)?;
        }
        for component in path.components() {
            match component {
                Component::Normal(part) => parts.push(
                    part.to_str()
                        .with_context(|| format!("'{typed}' is not valid Unicode"))?
                        .to_string(),
                ),
                Component::CurDir => {},
                Component::ParentDir if !parts.is_empty() => {
                    parts.pop();
                },
                _ => bail!("'{typed}' is outside the repository"),
            }
        }
        Ok(if parts.is_empty() {
            ".".to_string()
        } else {
            parts.join("/")
        })
    }

    /// The repository paths for several arguments.
    pub fn paths<S: AsRef<str>>(&self, typed: &[S]) -> Result<Vec<String>> {
        typed.iter().map(|path| self.path(path.as_ref())).collect()
    }

    /// How to refer to a repository path from the current folder.
    pub fn display(&self, path: &str) -> String {
        let parts: Vec<&str> = path.split('/').collect();
        let shared = self
            .folder
            .iter()
            .zip(&parts)
            .take_while(|(folder, part)| folder.as_str() == **part)
            .count()
            // The last part is the file itself.
            .min(parts.len() - 1);
        let mut display = "../".repeat(self.folder.len() - shared);
        display.push_str(&parts[shared..].join("/"));
        display
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn workspace(folder: &[&str]) -> (tempfile::TempDir, Workspace) {
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let root = temp.path().canonicalize().unwrap();
        let folder = folder.iter().map(|part| part.to_string()).collect();
        (temp, Workspace { repo, root, folder })
    }

    #[test]
    fn paths_are_relative_to_the_current_folder() {
        let (temp, workspace) = workspace(&["scenes", "one"]);
        let absolute = temp.path().join("scenes/two/a.mov");
        for (typed, expected) in [
            ("a.mov", "scenes/one/a.mov"),
            ("./takes/", "scenes/one/takes"),
            (".", "scenes/one"),
            ("..", "scenes"),
            ("../two/a.mov", "scenes/two/a.mov"),
            ("../../notes.txt", "notes.txt"),
            ("../..", "."),
            (absolute.to_str().unwrap(), "scenes/two/a.mov"),
            (temp.path().to_str().unwrap(), "."),
        ] {
            assert_eq!(workspace.path(typed).unwrap(), expected, "{typed}");
        }
        for typed in ["", "../../..", "/etc/passwd", "../../../elsewhere"] {
            assert!(workspace.path(typed).is_err(), "{typed}");
        }
    }

    #[test]
    fn displayed_paths_lead_back_to_the_same_file() {
        let (_temp, workspace) = workspace(&["scenes", "one"]);
        for (path, expected) in [
            ("scenes/one/a.mov", "a.mov"),
            ("scenes/one/takes/b.mov", "takes/b.mov"),
            ("scenes/two/a.mov", "../two/a.mov"),
            ("notes.txt", "../../notes.txt"),
            // A file named like the current folder's parent.
            ("scenes", "../../scenes"),
        ] {
            assert_eq!(workspace.display(path), expected);
            assert_eq!(workspace.path(expected).unwrap(), path);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_repository_behind_a_symbolic_link_is_recognized() {
        let (temp, workspace) = workspace(&[]);
        let links = tempdir().unwrap();
        let link = links.path().join("project");
        std::os::unix::fs::symlink(temp.path(), &link).unwrap();
        let typed = link.join("a/b.mov");
        assert_eq!(workspace.path(typed.to_str().unwrap()).unwrap(), "a/b.mov");
    }
}
