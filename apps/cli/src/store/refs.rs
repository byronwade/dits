//! Reference storage for branches and HEAD.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use super::atomic::replace_file;
use crate::core::Hash;

/// Validate a branch or tag name before it is used as a filesystem path.
/// Safe nested names such as `feature/editor` are allowed.
pub fn validate_ref_name(name: &str) -> io::Result<()> {
    let invalid = |reason: &str| io::Error::new(io::ErrorKind::InvalidInput, reason);

    if name.is_empty() {
        return Err(invalid("reference name must not be empty"));
    }
    if name == "@" || name.starts_with('/') || name.ends_with('/') || name.contains("//") {
        return Err(invalid("reference name has an invalid boundary or empty component"));
    }
    if name.contains("..") || name.contains("@{") {
        return Err(invalid("reference name contains a reserved sequence"));
    }
    if name.chars().any(|character| {
        character.is_control()
            || character == ' '
            || matches!(character, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    }) {
        return Err(invalid("reference name contains a forbidden character"));
    }

    for component in name.split('/') {
        if component.is_empty()
            || component == "."
            || component == ".."
            || component.starts_with('.')
            || component.ends_with('.')
            || component.ends_with(".lock")
        {
            return Err(invalid("reference name contains an invalid component"));
        }
    }

    Ok(())
}

/// Validate the name of a branch or tag that is about to be created.
///
/// Refs that already exist may have such names, so reading them only requires
/// [`validate_ref_name`].
pub fn validate_new_ref_name(name: &str) -> io::Result<()> {
    validate_ref_name(name)?;
    let reason = if name.eq_ignore_ascii_case("HEAD") {
        "HEAD always means the current commit"
    } else if name.starts_with('-') {
        "a name that starts with '-' looks like an option"
    } else if name.starts_with("refs/") {
        "names that start with 'refs/' are reserved"
    } else {
        return Ok(());
    };
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("'{name}' cannot be used as a reference name: {reason}"),
    ))
}

/// Reference store for branches and HEAD.
///
/// Branches and tags are shared by every working tree of a repository. `HEAD`
/// belongs to one working tree.
pub struct RefStore {
    /// The shared `.dits` directory.
    dits_dir:  PathBuf,
    /// Directory containing this working tree's `HEAD`.
    state_dir: PathBuf,
}

impl RefStore {
    /// Create a ref store for the main working tree.
    pub fn new(dits_dir: &Path) -> Self {
        Self::for_worktree(dits_dir, dits_dir)
    }

    /// Create a ref store for a working tree that keeps its `HEAD` in
    /// `state_dir`.
    pub fn for_worktree(dits_dir: &Path, state_dir: &Path) -> Self {
        Self { dits_dir: dits_dir.to_path_buf(), state_dir: state_dir.to_path_buf() }
    }

    /// Resolve an internal ref-store path without following a symlink outside
    /// the `.dits` directory.
    fn internal_path(&self, relative: &str) -> io::Result<PathBuf> {
        crate::util::safe_join_repo_path(&self.dits_dir, relative)
    }

    fn head_path(&self) -> io::Result<PathBuf> {
        crate::util::safe_join_repo_path(&self.state_dir, "HEAD")
    }

    /// Replace one ref file as a whole.
    ///
    /// Staging happens in `.dits` itself because every file below `refs/` is a
    /// ref; a temporary file left there by a crash would be parsed as one.
    fn publish(&self, path: &Path, content: String) -> io::Result<()> {
        replace_file(&self.dits_dir, path, content.as_bytes())
    }

    /// Initialize the ref store.
    pub fn init(&self) -> io::Result<()> {
        fs::create_dir_all(self.internal_path("refs/heads")?)?;
        fs::create_dir_all(self.internal_path("refs/tags")?)?;

        // Initialize HEAD to point to main branch
        self.publish(&self.head_path()?, "ref: refs/heads/main\n".to_string())
    }

    /// Get the path for a branch ref.
    fn branch_path(&self, name: &str) -> io::Result<PathBuf> {
        validate_ref_name(name)?;
        self.internal_path(&format!("refs/heads/{name}"))
    }

    /// Get the path for a tag ref.
    fn tag_path(&self, name: &str) -> io::Result<PathBuf> {
        validate_ref_name(name)?;
        self.internal_path(&format!("refs/tags/{name}"))
    }

    // ========== HEAD Operations ==========

    /// Read HEAD. Returns either a branch name or a commit hash.
    ///
    /// A missing `HEAD` is an error. Assuming a branch would let the next
    /// commit continue a history the user was not on.
    pub fn read_head(&self) -> io::Result<HeadRef> {
        let content = fs::read_to_string(self.head_path()?).map_err(|error| {
            let hint = match error.kind() {
                io::ErrorKind::NotFound => "HEAD is missing, so the current branch is unknown. To \
                                            select one, write \"ref: refs/heads/<branch>\" into \
                                            .dits/HEAD"
                    .to_string(),
                _ => format!("HEAD cannot be read: {error}"),
            };
            io::Error::new(error.kind(), hint)
        })?;
        let content = content.trim();

        if let Some(branch) = content.strip_prefix("ref: refs/heads/") {
            validate_ref_name(branch)?;
            Ok(HeadRef::Branch(branch.to_string()))
        } else {
            Ok(HeadRef::Detached(parse_target("HEAD", content)?))
        }
    }

    /// Read a ref file. `None` if there is no such ref.
    fn read_ref(&self, path: &Path, name: &str) -> io::Result<Option<Hash>> {
        match fs::read_to_string(path) {
            Ok(content) => parse_target(name, &content).map(Some),
            // `feature` does not exist if there is a branch `feature/editor`,
            // and the other way around.
            Err(_) if path.is_dir() => Ok(None),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            },
            Err(error) => Err(error),
        }
    }

    fn write_ref(&self, path: &Path, name: &str, hash: &Hash) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| match error.kind() {
                io::ErrorKind::NotADirectory | io::ErrorKind::AlreadyExists => name_is_taken(name),
                _ => error,
            })?;
        }
        if path.is_dir() && !remove_empty_directories(path)? {
            return Err(name_is_taken(name));
        }
        self.publish(path, format!("{}\n", hash.to_hex()))
    }

    /// Update HEAD to point to a branch.
    pub fn set_head_branch(&self, branch: &str) -> io::Result<()> {
        validate_ref_name(branch)?;
        self.publish(&self.head_path()?, format!("ref: refs/heads/{branch}\n"))
    }

    /// Update HEAD to point directly to a commit (detached).
    pub fn set_head_detached(&self, hash: &Hash) -> io::Result<()> {
        self.publish(&self.head_path()?, format!("{}\n", hash.to_hex()))
    }

    /// Resolve HEAD to a commit hash.
    pub fn resolve_head(&self) -> io::Result<Option<Hash>> {
        match self.read_head()? {
            HeadRef::Branch(name) => self.get_branch(&name),
            HeadRef::Detached(hash) => Ok(Some(hash)),
        }
    }

    // ========== Branch Operations ==========

    /// Get the commit hash for a branch.
    pub fn get_branch(&self, name: &str) -> io::Result<Option<Hash>> {
        self.read_ref(&self.branch_path(name)?, name)
    }

    /// Update a branch to point to a commit.
    pub fn set_branch(&self, name: &str, hash: &Hash) -> io::Result<()> {
        self.write_ref(&self.branch_path(name)?, name, hash)
    }

    /// Delete a branch.
    pub fn delete_branch(&self, name: &str) -> io::Result<bool> {
        let path = self.branch_path(name)?;
        if path.exists() {
            fs::remove_file(&path)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// List all branches.
    pub fn list_branches(&self) -> io::Result<Vec<String>> {
        self.list_refs("heads")
    }

    /// Get the current branch name (None if detached).
    pub fn current_branch(&self) -> io::Result<Option<String>> {
        match self.read_head()? {
            HeadRef::Branch(name) => Ok(Some(name)),
            HeadRef::Detached(_) => Ok(None),
        }
    }

    // ========== Tag Operations ==========

    /// Get the commit hash for a tag.
    pub fn get_tag(&self, name: &str) -> io::Result<Option<Hash>> {
        self.read_ref(&self.tag_path(name)?, name)
    }

    /// Create a tag pointing to a commit.
    pub fn set_tag(&self, name: &str, hash: &Hash) -> io::Result<()> {
        self.write_ref(&self.tag_path(name)?, name, hash)
    }

    /// List all tags.
    pub fn list_tags(&self) -> io::Result<Vec<String>> {
        self.list_refs("tags")
    }

    /// Delete a tag.
    pub fn delete_tag(&self, name: &str) -> io::Result<bool> {
        let path = self.tag_path(name)?;
        if path.exists() {
            fs::remove_file(path)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn list_refs(&self, namespace: &str) -> io::Result<Vec<String>> {
        let base = self.internal_path(&format!("refs/{namespace}"))?;
        if !base.exists() {
            return Ok(Vec::new());
        }

        let mut names = Vec::new();
        for entry in walkdir::WalkDir::new(&base)
            .min_depth(1)
            .follow_links(false)
        {
            let entry = entry.map_err(io::Error::other)?;
            if entry.file_type().is_dir() {
                continue;
            }
            if !entry.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "reference store contains a symbolic link or special file: {}",
                        entry.path().display()
                    ),
                ));
            }
            let relative = entry
                .path()
                .strip_prefix(&base)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            let name = relative
                .components()
                .map(|component| component.as_os_str().to_str())
                .collect::<Option<Vec<_>>>()
                .map(|components| components.join("/"))
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "reference name is not valid UTF-8")
                })?;
            validate_ref_name(&name)?;
            names.push(name);
        }
        names.sort();
        Ok(names)
    }
}

fn parse_target(name: &str, content: &str) -> io::Result<Hash> {
    Hash::from_hex(content.trim()).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("reference '{name}' does not contain a commit hash: {error}"),
        )
    })
}

fn name_is_taken(name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "'{name}' cannot be created because an existing reference uses part of it as a folder \
             or as a name"
        ),
    )
}

/// Remove a directory tree that holds no files. Returns whether that was so.
fn remove_empty_directories(directory: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() || !remove_empty_directories(&entry.path())? {
            return Ok(false);
        }
    }
    fs::remove_dir(directory)?;
    Ok(true)
}

/// What HEAD points to.
#[derive(Debug, Clone)]
pub enum HeadRef {
    /// HEAD points to a branch.
    Branch(String),
    /// HEAD points directly to a commit (detached).
    Detached(Hash),
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn test_init_and_read_head() {
        let temp = tempdir().unwrap();
        let refs = RefStore::new(temp.path());
        refs.init().unwrap();

        match refs.read_head().unwrap() {
            HeadRef::Branch(name) => assert_eq!(name, "main"),
            _ => panic!("Expected branch ref"),
        }
    }

    #[test]
    fn a_missing_or_damaged_head_is_an_error() {
        let temp = tempdir().unwrap();
        let refs = RefStore::new(temp.path());
        refs.init().unwrap();

        fs::remove_file(temp.path().join("HEAD")).unwrap();
        assert!(refs
            .read_head()
            .unwrap_err()
            .to_string()
            .contains("current branch is unknown"));

        fs::write(temp.path().join("HEAD"), "").unwrap();
        assert!(refs
            .read_head()
            .unwrap_err()
            .to_string()
            .contains("'HEAD' does not contain a commit hash"));
    }

    #[test]
    fn a_damaged_branch_is_named_in_the_error() {
        let temp = tempdir().unwrap();
        let refs = RefStore::new(temp.path());
        refs.init().unwrap();
        fs::write(temp.path().join("refs/heads/main"), "0123").unwrap();
        assert!(refs
            .get_branch("main")
            .unwrap_err()
            .to_string()
            .contains("'main'"));
    }

    #[test]
    fn a_name_can_be_a_branch_or_a_folder_of_branches() {
        let temp = tempdir().unwrap();
        let refs = RefStore::new(temp.path());
        refs.init().unwrap();
        let hash = Hash::from_bytes([1u8; 32]);

        refs.set_branch("feature/editor", &hash).unwrap();
        assert_eq!(refs.get_branch("feature").unwrap(), None);
        let error = refs.set_branch("feature", &hash).unwrap_err();
        assert!(error.to_string().contains("'feature' cannot be created"));

        // Deleting the last branch in a folder frees the name.
        refs.delete_branch("feature/editor").unwrap();
        refs.set_branch("feature", &hash).unwrap();
        assert_eq!(refs.get_branch("feature/editor").unwrap(), None);
        let error = refs.set_branch("feature/editor", &hash).unwrap_err();
        assert!(error
            .to_string()
            .contains("'feature/editor' cannot be created"));
    }

    #[test]
    fn misleading_names_cannot_be_created() {
        for name in ["HEAD", "head", "-d", "refs/heads/main", "a b", ""] {
            assert!(validate_new_ref_name(name).is_err(), "{name}");
        }
        validate_new_ref_name("feature/head").unwrap();
    }

    #[test]
    fn test_branch_operations() {
        let temp = tempdir().unwrap();
        let refs = RefStore::new(temp.path());
        refs.init().unwrap();

        let hash = Hash::from_bytes([1u8; 32]);

        // Set branch
        refs.set_branch("main", &hash).unwrap();
        assert_eq!(refs.get_branch("main").unwrap(), Some(hash));

        // List branches
        let branches = refs.list_branches().unwrap();
        assert!(branches.contains(&"main".to_string()));

        // Create new branch
        refs.set_branch("feature", &hash).unwrap();
        let branches = refs.list_branches().unwrap();
        assert_eq!(branches.len(), 2);

        // Delete branch
        refs.delete_branch("feature").unwrap();
        let branches = refs.list_branches().unwrap();
        assert_eq!(branches.len(), 1);
    }

    #[test]
    fn test_nested_refs_and_traversal_rejection() {
        let temp = tempdir().unwrap();
        let refs = RefStore::new(temp.path());
        refs.init().unwrap();
        let hash = Hash::from_bytes([2u8; 32]);

        refs.set_branch("feature/editor", &hash).unwrap();
        refs.set_tag("review/v1", &hash).unwrap();
        assert!(refs
            .list_branches()
            .unwrap()
            .contains(&"feature/editor".to_string()));
        assert!(refs.list_tags().unwrap().contains(&"review/v1".to_string()));

        for invalid in ["../HEAD", "/absolute", "bad.lock", "bad@{name", "bad\\name"] {
            assert!(refs.set_branch(invalid, &hash).is_err(), "accepted {invalid}");
            assert!(refs.set_tag(invalid, &hash).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn test_rejects_malicious_symbolic_head() {
        let temp = tempdir().unwrap();
        let refs = RefStore::new(temp.path());
        refs.init().unwrap();
        fs::write(temp.path().join("HEAD"), "ref: refs/heads/../outside\n").unwrap();

        assert!(refs.read_head().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn test_rejects_symlinked_ref_storage() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let refs = RefStore::new(temp.path());
        refs.init().unwrap();
        let hash = Hash::from_bytes([3u8; 32]);

        let linked_ref = temp.path().join("refs/heads/linked");
        symlink(outside.path().join("target"), &linked_ref).unwrap();
        assert!(refs.list_branches().is_err());
        fs::remove_file(linked_ref).unwrap();

        fs::remove_dir(temp.path().join("refs/heads")).unwrap();
        symlink(outside.path(), temp.path().join("refs/heads")).unwrap();

        assert!(refs.set_branch("escaped", &hash).is_err());
        assert!(!outside.path().join("escaped").exists());
    }

    #[test]
    fn test_resolve_head() {
        let temp = tempdir().unwrap();
        let refs = RefStore::new(temp.path());
        refs.init().unwrap();

        // Initially no commit
        assert!(refs.resolve_head().unwrap().is_none());

        // Set main branch
        let hash = Hash::from_bytes([1u8; 32]);
        refs.set_branch("main", &hash).unwrap();

        // Now HEAD resolves to the commit
        assert_eq!(refs.resolve_head().unwrap(), Some(hash));
    }

    #[test]
    fn test_detached_head() {
        let temp = tempdir().unwrap();
        let refs = RefStore::new(temp.path());
        refs.init().unwrap();

        let hash = Hash::from_bytes([1u8; 32]);
        refs.set_head_detached(&hash).unwrap();

        match refs.read_head().unwrap() {
            HeadRef::Detached(h) => assert_eq!(h, hash),
            _ => panic!("Expected detached head"),
        }

        assert!(refs.current_branch().unwrap().is_none());
    }
}
