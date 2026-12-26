//! Reading and publishing immutable recipe roots. Only the recipe is new.
//! Its input is always another recorded entry, never a working file.

use std::io;

use dits_core::{
    assemble::{Assembly, Piece},
    recipe::{Edit, Recipe, Transform, MAX_DEPTH, MAX_RECIPE},
};

use super::{ContentMap, ContentSink, ObjectError, ObjectStore, RepoError, Repository};
use crate::{
    core::{Chunk, ChunkRef, FileMode, FileType, Hash, Hasher, ManifestEntry, StorageStrategy},
    util::{metadata_component, validate_repo_relative_path},
};

pub(super) const WINDOW: usize = 4 << 20;

pub(super) fn invalid(message: impl Into<String>) -> RepoError {
    io::Error::new(io::ErrorKind::InvalidData, message.into()).into()
}

fn bad_data(message: &'static str) -> ObjectError {
    ObjectError::Io(io::Error::new(io::ErrorKind::InvalidData, message))
}

impl Repository {
    /// The manifest tag is mandatory. Arbitrary media beginning with the
    /// magic string remains ordinary media.
    pub fn recipe(&self, entry: &ManifestEntry) -> Result<Option<Recipe>, RepoError> {
        if entry.storage != StorageStrategy::RecipeV1 {
            return Ok(None);
        }
        let [root] = entry.chunks.as_slice() else {
            return Err(invalid("expected one recipe root"));
        };
        if root.offset != 0
            || root.size > MAX_RECIPE as u64
            || entry.mp4_metadata.is_some()
            || entry.git_oid.is_some()
            || entry.file_type != FileType::Regular
            || entry.mode == FileMode::Symlink
            || !entry.symlink_target.is_empty()
        {
            return Err(invalid("inconsistent recipe entry"));
        }
        let chunk = self.objects().load_chunk(&root.hash)?;
        if chunk.data.len() as u64 != root.size {
            return Err(invalid("recipe root length mismatch"));
        }
        let recipe = Recipe::decode(&chunk.data).map_err(invalid)?;
        if recipe.output_size().map_err(invalid)? != entry.size {
            return Err(invalid("recipe output size mismatch"));
        }
        Ok(Some(recipe))
    }

    pub(super) fn resolve_recipe(
        &self,
        recipe: Recipe,
        depth: usize,
    ) -> Result<ContentMap, RepoError> {
        if depth >= MAX_DEPTH {
            return Err(invalid("recipe depth limit exceeded"));
        }
        let size = recipe.output_size().map_err(invalid)?;
        match recipe {
            Recipe::Blocks(blocks) => Ok(ContentMap::blocks(blocks)),
            Recipe::Assembly(plan) => {
                let source = self.pinned_source(&plan.manifest, &plan.path)?;
                if source.size != plan.source_size {
                    return Err(invalid("assembly source size mismatch"));
                }
                let base = self.map_at_depth(&source, depth + 1)?;
                Ok(ContentMap::assembled(base, plan.pieces))
            },
            Recipe::Edit(edit) => {
                let source = self.pinned_source(&edit.manifest, &edit.path)?;
                if edit.start + edit.length > source.size {
                    return Err(invalid("recipe reads past source"));
                }
                let map = self.map_at_depth(&source, depth + 1)?;
                Ok(ContentMap::edited(size, Layer { edit, base: map }))
            },
        }
    }

    fn pinned_source(&self, id: &Hash, path: &str) -> Result<ManifestEntry, RepoError> {
        validate_repo_relative_path(path).map_err(invalid)?;
        if metadata_component(path).is_some() {
            return Err(invalid("invalid recipe source"));
        }
        self.load_manifest(id)?
            .remove(path)
            .ok_or_else(|| invalid("recipe source is absent from the recorded tree"))
    }

    /// Shorten a chain only after its input identity has been established.
    /// This changes storage dependencies, never the commit graph.
    pub(super) fn shorten(
        &self,
        source: &ManifestEntry,
        recipe: Recipe,
    ) -> Result<Recipe, RepoError> {
        let Recipe::Edit(mut edit) = recipe else {
            return Ok(recipe);
        };
        let mut prior = self.recipe(source)?;
        for _ in 0..MAX_DEPTH {
            let Some(Recipe::Edit(previous)) = prior else {
                break;
            };
            let Some(next) = dits_core::compose::compose(&previous, &edit) else {
                break;
            };
            edit = next;
            let entry = self.pinned_source(&edit.manifest, &edit.path)?;
            prior = self.recipe(&entry)?;
        }
        Ok(Recipe::Edit(edit))
    }

    /// A paste can be another copy of a frame the peer already has.
    /// Compare complete candidate ranges in the recorded source. Never
    /// infer reuse from a title, a codec hint or a sampled prefix.
    pub(super) fn pack_insert(
        &self,
        source: &ManifestEntry,
        recipe: Recipe,
    ) -> Result<Recipe, RepoError> {
        let Recipe::Edit(edit) = &recipe else {
            return Ok(recipe);
        };
        let [patch] = edit.patches.as_slice() else {
            return Ok(recipe);
        };
        if edit.transform != Transform::Identity
            || edit.start != 0
            || edit.length != source.size
            || edit.repeat != 1
            || patch.remove != 0
            || patch.data.len() < 64
        {
            return Ok(recipe);
        }
        edit.output_size().map_err(invalid)?;
        let at = patch.at;
        let n = patch.data.len() as u64;
        let mut pieces = Vec::new();
        if at > 0 {
            pieces.push(Piece::Copy { at: 0, length: at });
        }
        let mut rest = at;
        let mut suffix = source.size - at;
        if patch.data.iter().all(|&v| v == patch.data[0]) {
            pieces.push(Piece::Fill { value: patch.data[0], length: n });
        } else {
            let map = self.content_map(source)?;
            let mut window = vec![0; patch.data.len()];
            let mut copy = None;
            for origin in [at.checked_sub(n), Some(at), Some(0), source.size.checked_sub(n)]
                .into_iter()
                .flatten()
            {
                if origin + n <= source.size
                    && map.read_at(self.objects(), origin, &mut window)? == window.len()
                    && window == patch.data
                {
                    copy = Some(origin);
                    break;
                }
            }
            let Some(origin) = copy else {
                return Ok(recipe);
            };
            if origin + n == at {
                rest = origin;
                suffix += n;
            } else if origin == at && at != 0 {
                pieces[0] = Piece::Copy { at: 0, length: at + n };
            } else {
                pieces.push(Piece::Copy { at: origin, length: n });
            }
        }
        if suffix > 0 {
            pieces.push(Piece::Copy { at: rest, length: suffix });
        }
        let assembled = Recipe::Assembly(Assembly {
            manifest: edit.manifest,
            path: edit.path.clone(),
            source_size: source.size,
            pieces,
        });
        if assembled.output_size().map_err(invalid)? != source.size + n {
            return Err(invalid("invalid optimized insert"));
        }
        Ok(assembled)
    }

    /// Pin exactly the bytes that were replayed. Never store the edited
    /// rendition in addition to a successful recipe.
    pub(super) fn publish_recipe(
        &self,
        recipe: &Recipe,
        path: &str,
        hash: Hash,
    ) -> Result<(ManifestEntry, bool), RepoError> {
        let root = Chunk::new(recipe.encode().map_err(invalid)?);
        let fresh = self.objects().store_chunk(&root)?;
        let mut entry = ManifestEntry::new(
            path.to_string(),
            recipe.output_size().map_err(invalid)?,
            hash,
            vec![ChunkRef::new(root.hash, 0, root.size() as u64)],
        );
        entry.storage = StorageStrategy::RecipeV1;
        if self.recipe(&entry)?.as_ref() != Some(recipe) {
            return Err(invalid("recipe did not round trip"));
        }
        Ok((entry, fresh))
    }
}

/// A resolved layer can serve the virtual file in arbitrary order.
#[derive(Debug)]
pub(super) struct Layer {
    pub(super) edit: Edit,
    pub(super) base: ContentMap,
}

impl Layer {
    /// A proof of a repeating byte sequence, used only to avoid rebuilding
    /// identical ranges. The full BLAKE3 still consumes every logical byte.
    pub(super) fn period(&self) -> Option<u64> {
        let edit = &self.edit;
        if !edit.patches.is_empty() {
            return None;
        }
        let period = self
            .base
            .period()
            .filter(|p| edit.length.is_multiple_of(*p))
            .or_else(|| (edit.repeat > 1).then_some(edit.length))?;
        let align = match &edit.transform {
            Transform::Identity => 1,
            Transform::Add { period, .. } => *period,
            Transform::Tables(t) => t.len() as u64,
            Transform::Gain(_) => 2,
            Transform::Words { period, begin, length, .. }
                if *begin == 0 && *length == edit.length * edit.repeat =>
            {
                *period
            },
            Transform::Words { .. } | Transform::Region { .. } | Transform::Sites(_) => {
                return None
            },
        };
        period.is_multiple_of(align).then_some(period)
    }

    pub(super) fn template_period(&self) -> Option<u64> {
        let edit = &self.edit;
        if edit.patches.iter().any(|p| p.remove != p.data.len() as u64) {
            return None;
        }
        let period = if edit.repeat == 1 && edit.start == 0 && edit.length == self.base.size() {
            self.base.template_period()?
        } else {
            self.base
                .period()
                .filter(|p| edit.length.is_multiple_of(*p))
                .or_else(|| (edit.repeat > 1).then_some(edit.length))?
        };
        let alignment = match &edit.transform {
            Transform::Words { period, begin, length, .. }
                if *begin == 0 && *length == edit.length * edit.repeat =>
            {
                *period
            },
            Transform::Words { .. }
            | Transform::Region { .. }
            | Transform::Sites(_)
            | Transform::Identity => 1,
            Transform::Add { period, .. } => *period,
            Transform::Gain(_) => 2,
            Transform::Tables(t) => t.len() as u64,
        };
        period.is_multiple_of(alignment).then_some(period)
    }

    pub(super) fn matches_template(&self, offset: u64, end: u64) -> bool {
        let edit = &self.edit;
        if let Transform::Region { begin, length, .. } | Transform::Words { begin, length, .. } =
            edit.transform
        {
            if offset < begin + length && begin < end {
                return false;
            }
        }
        if matches!(&edit.transform, Transform::Sites(sites) if sites.overlaps(offset, end)) {
            return false;
        }
        let first = edit.patches.partition_point(|p| p.at + p.remove <= offset);
        if edit.patches.get(first).is_some_and(|p| p.at < end) {
            return false;
        }
        if edit.repeat == 1 && edit.start == 0 && edit.length == self.base.size() {
            self.base.matches_template(offset, end)
        } else {
            // The template is a strict repetition of the entire selected
            // range, or a known exact period of its base.
            true
        }
    }

    fn raw(
        &self,
        objects: &ObjectStore,
        mut offset: u64,
        out: &mut [u8],
    ) -> Result<(), ObjectError> {
        let len = self.edit.length;
        // At most one complete cycle needs to be read even if a tiny loop
        // repeats thousands of times within this request.
        let first = out.len().min(len.min(usize::MAX as u64) as usize);
        let (mut initial, _) = out.split_at_mut(first);
        while !initial.is_empty() {
            let local = offset % len;
            let n = (len - local).min(initial.len() as u64) as usize;
            if self
                .base
                .read_at(objects, self.edit.start + local, &mut initial[..n])?
                != n
            {
                return Err(bad_data("short recipe input"));
            }
            offset += n as u64;
            initial = &mut initial[n..];
        }
        let mut done = first;
        while done < out.len() {
            let n = done.min(out.len() - done);
            out.copy_within(..n, done);
            done += n;
        }
        Ok(())
    }

    fn projected(
        &self,
        objects: &ObjectStore,
        offset: u64,
        out: &mut [u8],
    ) -> Result<(), ObjectError> {
        if out.is_empty() {
            return Ok(());
        }
        let transform = &self.edit.transform;
        if transform.needs_pairs() && (offset & 1 != 0 || out.len() & 1 != 0) {
            // Pull the adjoining byte for an odd seek into a word.
            let skip = (offset & 1) as usize;
            let mut aligned = vec![0; (skip + out.len()).next_multiple_of(2)];
            self.raw(objects, offset & !1, &mut aligned)?;
            transform
                .apply(offset & !1, &mut aligned)
                .map_err(bad_data)?;
            out.copy_from_slice(&aligned[skip..skip + out.len()]);
            return Ok(());
        }
        self.raw(objects, offset, out)?;
        transform.apply(offset, out).map_err(bad_data)
    }

    pub(super) fn read(
        &self,
        objects: &ObjectStore,
        offset: u64,
        out: &mut [u8],
    ) -> Result<(), ObjectError> {
        let end = offset + out.len() as u64;
        let patches = &self.edit.patches;
        if let [p] = patches.as_slice() {
            let right = p.at + p.data.len() as u64;
            if p.remove != p.data.len() as u64 {
                // Prefix, inserted literal and suffix have different origins.
                let left_len = p.at.clamp(offset, end) - offset;
                let suffix = right.clamp(offset, end);
                self.projected(objects, offset, &mut out[..left_len as usize])?;
                if suffix > offset + left_len {
                    let start = (offset + left_len - p.at) as usize;
                    out[left_len as usize..(suffix - offset) as usize]
                        .copy_from_slice(&p.data[start..(suffix - p.at) as usize]);
                }
                if suffix < end {
                    self.projected(
                        objects,
                        p.at + p.remove + (suffix - right),
                        &mut out[(suffix - offset) as usize..],
                    )?;
                }
                return Ok(());
            }
        }
        self.projected(objects, offset, out)?;
        let first = patches.partition_point(|p| p.at + p.remove <= offset);
        for p in patches[first..].iter().take_while(|p| p.at < end) {
            let start = p.at.max(offset);
            let stop = (p.at + p.remove).min(end);
            out[(start - offset) as usize..(stop - offset) as usize]
                .copy_from_slice(&p.data[(start - p.at) as usize..(stop - p.at) as usize]);
        }
        Ok(())
    }
}

impl ContentMap {
    /// Stream replay into a bounded sink and compute the complete output ID.
    pub(super) fn replay(
        &self,
        objects: &ObjectStore,
        sink: &mut dyn ContentSink,
    ) -> Result<Hash, RepoError> {
        if let Some(hash) = self.replay_blocks(objects, sink)? {
            return Ok(hash);
        }
        let mut hasher = Hasher::new();
        let period = self.template_period().filter(|p| *p <= 32 << 20);
        let len = match period {
            Some(p) => (WINDOW as u64 / p).max(1) * p,
            None => WINDOW as u64,
        };
        let mut buf = vec![0; len.min(self.size()) as usize];
        let mut template = None::<Vec<u8>>;
        let mut offset = 0;
        while offset < self.size() {
            let n = (self.size() - offset).min(buf.len() as u64) as usize;
            let clean = period.is_some() && self.matches_template(offset, offset + n as u64);
            let data = if let Some(cached) = template.as_deref().filter(|_| clean) {
                &cached[..n]
            } else {
                if self.read_at(objects, offset, &mut buf[..n])? != n {
                    return Err(invalid("short recipe replay"));
                }
                if clean && n == buf.len() && offset + (n as u64) < self.size() {
                    template = Some(buf.clone());
                }
                &buf[..n]
            };
            hasher.update(data);
            sink.append(data)?;
            offset += n as u64;
        }
        Ok(hasher.finalize())
    }
}

impl Repository {
    /// Create an edit on a new branch without materializing its output or
    /// disturbing HEAD, the working tree or the index. The only mutable
    /// publication is the final creation of the branch under the repo lock.
    pub fn commit_edit(
        &self,
        parent: Hash,
        branch: &str,
        edit: Edit,
        message: &str,
    ) -> Result<(crate::Commit, ManifestEntry), RepoError> {
        self.record_edit(parent, branch, Recipe::Edit(edit), message, false)
    }

    /// Verify a position-preserving edit using a previously checked local
    /// index. The affected byte ranges are authenticated before reuse.
    pub fn commit_indexed_edit(
        &self,
        parent: Hash,
        branch: &str,
        edit: Edit,
        message: &str,
    ) -> Result<(crate::Commit, ManifestEntry), RepoError> {
        self.record_edit(parent, branch, Recipe::Edit(edit), message, true)
    }

    /// Assemble ranges of the same recorded file on a fresh branch.
    pub fn commit_assembly(
        &self,
        parent: Hash,
        branch: &str,
        plan: Assembly,
        message: &str,
    ) -> Result<(crate::Commit, ManifestEntry), RepoError> {
        self.record_edit(parent, branch, Recipe::Assembly(plan), message, false)
    }

    fn record_edit(
        &self,
        parent: Hash,
        branch: &str,
        recipe: Recipe,
        message: &str,
        indexed: bool,
    ) -> Result<(crate::Commit, ManifestEntry), RepoError> {
        super::validate_new_ref_name(branch)?;
        if message.trim().is_empty() {
            return Err(invalid("an edit needs a commit message"));
        }
        let base = self.load_commit(&parent)?;
        let (manifest, path) = match &recipe {
            Recipe::Edit(e) => (e.manifest, e.path.clone()),
            Recipe::Assembly(e) => (e.manifest, e.path.clone()),
            Recipe::Blocks(_) => return Err(invalid("an edit needs a pinned source")),
        };
        if base.manifest != manifest {
            return Err(invalid("the source is not in the chosen revision"));
        }
        let check_branch = || -> Result<(), RepoError> {
            if self.branch_exists(branch)? || self.branch_user(branch)?.is_some() {
                return Err(RepoError::BranchExists(branch.into()));
            }
            Ok(())
        };
        check_branch()?;
        let mut tree = self.load_manifest(&base.manifest)?;
        let source = tree
            .get(&path)
            .ok_or_else(|| RepoError::FileNotFound(path.clone()))?;
        self.check_restorable(source)?;
        let proof = match (&recipe, indexed) {
            (Recipe::Edit(edit), true) => {
                Some(super::range_index::Proof::open(self, source, edit)?)
            },
            (_, false) => None,
            _ => return Err(invalid("unsupported indexed operation")),
        };
        let map = self.resolve_recipe(recipe.clone(), 0)?;
        let hash = match &proof {
            Some(proof) => proof.compute(self, &map)?.hash,
            None => map.replay(self.objects(), &mut super::VerifyOnly)?,
        };
        if hash == source.content_hash && map.size() == source.size {
            return Err(RepoError::NothingToCommit);
        }
        let compact = map.depth() >= 4;
        drop(map);
        // Hash the requested literal operation first. If a smaller equivalent
        // program is recorded, the persisted replay must match that exact ID.
        let recipe = if indexed {
            recipe
        } else {
            let packed = self.pack_insert(source, recipe)?;
            if compact {
                self.shorten(source, packed)?
            } else {
                packed
            }
        };
        let (mut entry, _) = self.publish_recipe(&recipe, &path, hash)?;
        entry.mode = source.mode;
        // Replay the persisted program as a reader would, before installing a
        // ref.
        match proof {
            Some(proof) => proof.verify_and_cache(self, &entry)?,
            None => self.materialize(&entry, &mut super::VerifyOnly)?,
        }
        tree.add(entry.clone());
        let _guard = self.lock()?;
        check_branch()?;
        let manifest = self.objects().store_manifest(&tree)?;
        let commit = crate::Commit::new(Some(parent), manifest, message, crate::Author::from_env());
        self.objects().store_commit(&commit)?;
        self.create_branch_at(branch, &commit.hash)?;
        Ok((commit, entry))
    }
}
