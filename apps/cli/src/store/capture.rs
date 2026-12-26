//! Capture a known-length binary stream on a new branch. No staging file
//! or full-size working copy is required. Verify by reopening the recorded
//! block list, checking every referenced chunk and hashing the entire stream.
use std::io::Read;

use super::{recipe::invalid, validate_new_ref_name, AddResult, RepoError, Repository};
use crate::{
    core::{Hash, Manifest, ManifestEntry},
    util::{metadata_component, validate_repo_relative_path},
    Author, Commit,
};

pub struct Capture<'a> {
    pub path:        &'a str,
    pub branch:      &'a str,
    pub parent:      Option<Hash>,
    pub message:     &'a str,
    pub size:        u64,
    pub block_bytes: usize,
    pub expected:    Option<Hash>,
}

impl Repository {
    pub fn capture(
        &self,
        spec: Capture<'_>,
        mut input: impl Read,
    ) -> Result<(Commit, ManifestEntry, AddResult), RepoError> {
        validate_repo_relative_path(spec.path).map_err(invalid)?;
        if metadata_component(spec.path).is_some() || spec.message.trim().is_empty() {
            return Err(invalid("capture requires a regular path and a commit message"));
        }
        validate_new_ref_name(spec.branch)?;
        let check = || -> Result<(), RepoError> {
            if self.branch_exists(spec.branch)? || self.branch_user(spec.branch)?.is_some() {
                return Err(RepoError::BranchExists(spec.branch.into()));
            }
            Ok(())
        };
        check()?;
        let mut tree = match spec.parent {
            Some(parent) => self.manifest_of(&parent)?,
            None => Manifest::new(),
        };
        for (name, entry) in tree.iter() {
            if name != spec.path {
                if crate::util::path_is_within(name, spec.path)
                    || crate::util::path_is_within(spec.path, name)
                {
                    return Err(invalid("capture path conflicts with an existing file or folder"));
                }
                self.check_restorable(entry)?;
            }
        }
        let mut result = AddResult::default();
        let mut remaining = spec.size;
        let mut entry =
            self.read_blocks(spec.path, spec.size, spec.block_bytes, &mut result, |block| {
                input.read_exact(block)?;
                remaining -= block.len() as u64;
                if remaining == 0 && input.read(&mut [0; 1])? != 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "stream exceeds the declared size",
                    ));
                }
                Ok(())
            })?;
        if spec.expected.is_some_and(|id| id != entry.content_hash) {
            return Err(invalid("input did not match --expect"));
        }
        if let Some(previous) = tree.get(spec.path) {
            if previous.content_hash == entry.content_hash && previous.size == entry.size {
                return Err(RepoError::NothingToCommit);
            }
            entry.mode = previous.mode;
        }
        tree.add(entry.clone());
        let _guard = self.lock()?;
        check()?;
        let manifest = self.objects().store_manifest(&tree)?;
        let commit = Commit::new(spec.parent, manifest, spec.message, Author::from_env());
        self.objects().store_commit(&commit)?;
        self.create_branch_at(spec.branch, &commit.hash)?;
        Ok((commit, entry, result))
    }
}
