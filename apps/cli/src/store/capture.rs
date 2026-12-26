//! Capture a known-length binary stream on a new branch. No staging file
//! or full-size working copy is required. Verify by reopening the recorded
//! block list, checking every referenced chunk and hashing the entire stream.
use std::io::Read;

use dits_core::recipe::{Block, Recipe, MAX_BLOCKS, MAX_BLOCK_SIZE, MAX_LOGICAL};

use super::{recipe::invalid, validate_new_ref_name, AddResult, RepoError, Repository};
use crate::{
    core::{Chunk, Hash, Manifest, ManifestEntry},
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

/// Ephemeral input from an editor, not a repository format. stdin holds
/// one block of each length in slot order. Reconstruct the timeline by
/// resolving every zero-based slot number. Only ordinary checked Blocks
/// recipes are published, with no dependency on this instruction list.
#[derive(serde::Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Sequence {
    pub lengths: Vec<u32>,
    pub order:   Vec<u32>,
}

impl Sequence {
    pub fn validate(&self, size: u64) -> Result<u64, RepoError> {
        if !(1..=MAX_LOGICAL).contains(&size)
            || !(1..=MAX_BLOCKS).contains(&self.order.len())
            || !(1..=self.order.len()).contains(&self.lengths.len())
            || self
                .lengths
                .iter()
                .any(|&n| !(1..=MAX_BLOCK_SIZE).contains(&n))
        {
            return Err(invalid("invalid sequence size, block count or lengths"));
        }
        let mut used = vec![false; self.lengths.len()];
        let mut total = 0u64;
        for &i in &self.order {
            let n = self
                .lengths
                .get(i as usize)
                .ok_or_else(|| invalid("unknown sequence slot"))?;
            used[i as usize] = true;
            total += u64::from(*n);
        }
        if total != size || used.contains(&false) {
            return Err(invalid("sequence has unused slots or wrong output size"));
        }
        Ok(self.lengths.iter().map(|&n| u64::from(n)).sum())
    }
}

impl Repository {
    pub fn capture(
        &self,
        spec: Capture<'_>,
        input: impl Read,
    ) -> Result<(Commit, ManifestEntry, AddResult), RepoError> {
        self.capture_inner(spec, input, None)
    }

    /// With a sequence, the caller supplies the expected hash of the
    /// complete output. Replay from persisted objects checks that value
    /// before the branch becomes visible, including on the indexed path.
    pub fn capture_sequence(
        &self,
        spec: Capture<'_>,
        input: impl Read,
        sequence: Sequence,
        index: bool,
    ) -> Result<(Commit, ManifestEntry, AddResult), RepoError> {
        self.capture_inner(spec, input, Some((sequence, index)))
    }

    fn capture_inner(
        &self,
        spec: Capture<'_>,
        mut input: impl Read,
        sequence: Option<(Sequence, bool)>,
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
        let mut entry = if let Some((sequence, index)) = sequence {
            self.store_sequence(&spec, sequence, &mut input, &mut result, index)?
        } else {
            let mut remaining = spec.size;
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
            })?
        };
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

    fn store_sequence(
        &self,
        spec: &Capture<'_>,
        sequence: Sequence,
        mut input: impl Read,
        result: &mut AddResult,
        index: bool,
    ) -> Result<ManifestEntry, RepoError> {
        let expected = spec
            .expected
            .ok_or_else(|| invalid("a sequence requires --expect"))?;
        sequence.validate(spec.size)?;
        let mut slots = Vec::with_capacity(sequence.lengths.len());
        for size in sequence.lengths {
            let mut data = vec![0; size as usize];
            input.read_exact(&mut data)?;
            let chunk = Chunk::new(data);
            if self.objects().store_chunk(&chunk)? {
                result.new_bytes += u64::from(size);
                result.new_chunks += 1;
            }
            slots.push((chunk.hash, size));
        }
        if input.read(&mut [0; 1])? != 0 {
            return Err(invalid("unexpected bytes after the last sequence slot"));
        }
        result.dedup_chunks = sequence.order.len() - result.new_chunks;
        result.dedup_bytes = spec.size - result.new_bytes;
        let mut blocks: Vec<Block> = Vec::new();
        for slot in sequence.order {
            let (hash, size) = slots[slot as usize];
            if let Some(last) = blocks
                .last_mut()
                .filter(|b| b.hash == hash && b.size == size)
            {
                last.count += 1;
            } else {
                blocks.push(Block { hash, size, count: 1 });
            }
        }
        let (entry, fresh) = self.publish_recipe(&Recipe::Blocks(blocks), spec.path, expected)?;
        if index && entry.size > dits_core::range_index::WIDTH {
            self.build_verification_index(&entry)?;
        } else {
            self.materialize(&entry, &mut super::VerifyOnly)?;
        }
        result.recipe_files = 1;
        result.recipe_bytes = entry.chunks[0].size;
        if fresh {
            result.new_bytes += result.recipe_bytes;
        }
        Ok(entry)
    }
}
