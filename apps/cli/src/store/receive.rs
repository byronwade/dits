//! One verified, fast-forward-only branch transaction. The sender is read
//! only. Downloaded objects are immutable and reusable across interruptions.
//! Publication rechecks the old tip under the receiver's repository lock.

use std::collections::{HashMap, HashSet};

use anyhow::{bail, ensure, Context, Result};
use dits_core::{
    assemble::Assembly,
    recipe::{Recipe, MAX_RECIPE},
};
use serde::Serialize;

use super::{
    atomic::flush_written_files,
    peer::{Payload, Peer},
    validate_new_ref_name, ObjectStore, ObjectType, OverwritePolicy, Repository, VerifyOnly,
};
use crate::{
    core::{Hash, Hasher, Manifest, ManifestEntry, StorageStrategy},
    util::metadata_component,
};

const MAX_OBJECTS: usize = 4_194_304;
const MAX_REVISIONS: usize = 1_048_576;
const MAX_PENDING_COMMITS: u64 = 128 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiveMode {
    /// Receive and fast-forward exactly one branch on the destination.
    Advance,
    /// Full transfer with local verification indexes for large files at the
    /// tip.
    BuildIndex,
    /// Receive the graph but leave all refs and files alone.
    Objects,
    /// Count missing payload without installing anything or fetching media.
    Plan,
    /// Trust the complete, already verified destination tip. Never accept
    /// unverified content that is new relative to that exact snapshot.
    Incremental { indexed: bool, plan: bool },
}

#[derive(Default, Debug, Serialize)]
pub struct SyncReport {
    pub head:                String,
    pub branch:              Option<String>,
    pub dry_run:             bool,
    pub copied:              u64,
    pub skipped:             u64,
    /// All missing object bodies. For dry runs this is the predicted total.
    pub bytes:               u64,
    pub chunk_bytes:         u64,
    pub manifest_bytes:      u64,
    pub commit_bytes:        u64,
    pub blob_bytes:          u64,
    pub text_bytes:          u64,
    /// HTTP body bytes consumed, including the branch handshake. Excludes
    /// headers, TLS, retransmissions, transport framing and requests.
    pub http_body_bytes:     u64,
    /// Bytes actually replayed end-to-end, excluding proofs.
    pub verified_file_bytes: u64,
    /// Trusted, previously verified local tip, if incremental mode was
    /// requested.
    pub trusted_base:        Option<String>,
    pub reused_entries:      u64,
    pub built_index_bytes:   u64,
    pub indexed_files:       u64,
    /// Total sizes of files authenticated by local range proofs.
    pub indexed_file_bytes:  u64,
    /// Logical bytes replayed in the affected leaves, old and new combined.
    pub indexed_read_bytes:  u64,
    /// Bytes read from local, content-authenticated field indexes.
    pub field_index_bytes:   u64,
    pub ref_updated:         bool,
    pub restored_files:      usize,
    pub patched_files:       usize,
    pub patched_bytes:       u64,
}

impl SyncReport {
    fn count(&mut self, key: Payload, size: u64, downloaded: bool) {
        self.copied += 1;
        self.bytes += size;
        if downloaded {
            self.http_body_bytes += size;
        }
        let counter = match key {
            Payload::Text(_) => &mut self.text_bytes,
            Payload::Cas(kind, _) => match kind {
                ObjectType::Commit => &mut self.commit_bytes,
                ObjectType::Manifest => &mut self.manifest_bytes,
                ObjectType::Chunk => &mut self.chunk_bytes,
                ObjectType::Blob => &mut self.blob_bytes,
            },
        };
        *counter += size;
    }
}

struct Baseline {
    commit:   Hash,
    manifest: Hash,
    tree:     Manifest,
    indexed:  bool,
    // A branch merged into the current tip may start at its first parent.
    // This pair is taken only from already present, verified local history.
    parent:   Option<(Hash, Hash)>,
}

impl Baseline {
    fn trusts(&self, tree: Hash) -> bool {
        tree == self.manifest || self.parent.is_some_and(|(_, id)| id == tree)
    }
}

struct Receiver<'a> {
    base:     Option<Baseline>,
    source:   &'a Peer<'a>,
    dest:     &'a Repository,
    seen:     HashMap<Payload, u64>,
    programs: HashSet<Hash>,
    stats:    SyncReport,
    limit:    u64,
}

impl Receiver<'_> {
    fn unchanged(&self, entry: &ManifestEntry) -> Result<bool> {
        // The content ID alone is insufficient: a changed recipe, mode,
        // source link or storage declaration must be checked independently.
        let prior = self.base.as_ref().and_then(|old| old.tree.get(&entry.path));
        Ok(match prior {
            Some(old) => serde_json::to_vec(old)? == serde_json::to_vec(entry)?,
            None => false,
        })
    }

    // An absolute assignment can keep naming the same original movie
    // for arbitrarily many generations. Permit exactly that dependency
    // edge when it is also the verified old tip's own source at this path.
    // Do not mark the entire historical manifest as a trusted new tip.
    fn same_field_source(&self, entry: &ManifestEntry, op: &Assembly) -> Result<bool> {
        let Some(base) = self.base.as_ref().filter(|base| base.indexed) else {
            return Ok(false);
        };
        if entry.path != op.path || op.column_layout().is_none() {
            return Ok(false);
        }
        let Some(old) = base.tree.get(&entry.path) else {
            return Ok(false);
        };
        let Some(Recipe::Assembly(previous)) = self.dest.recipe(old)? else {
            return Ok(false);
        };
        Ok(previous.manifest == op.manifest
            && previous.path == op.path
            && previous.source_size == op.source_size
            && previous.column_layout() == op.column_layout())
    }

    /// New indexed entries may depend on other entries in this transfer.
    /// Authenticate their source snapshots first, independent of traversal
    /// order. A reference to a new manifest is never evidence by itself.
    fn verification_order(&self, trees: HashSet<Hash>) -> Result<Vec<Hash>> {
        let Some(base) = self.base.as_ref().filter(|base| base.indexed) else {
            return Ok(trees.into_iter().collect());
        };
        let mut waiting: HashMap<Hash, Vec<Hash>> = HashMap::new();
        let mut count = HashMap::new();
        let mut ready = Vec::new();
        let mut edges = 0;
        for &id in &trees {
            let tree = self.dest.load_manifest(&id)?;
            let mut inputs = HashSet::new();
            for (_, entry) in tree.iter() {
                if entry.size <= dits_core::range_index::WIDTH || self.unchanged(entry)? {
                    continue;
                }
                let input = match self.dest.recipe(entry)? {
                    Some(Recipe::Edit(e)) => e.manifest,
                    Some(Recipe::Reapply(r)) => r.manifest,
                    Some(Recipe::Assembly(op)) if op.column_layout().is_some() => {
                        if self.same_field_source(entry, &op)? {
                            continue;
                        }
                        op.manifest
                    },
                    _ => bail!("--indexed requires position-preserving edits for files over 4 MiB"),
                };
                if !base.trusts(input) && inputs.insert(input) {
                    ensure!(trees.contains(&input), "indexed source outside verified history");
                    edges += 1;
                    ensure!(edges <= MAX_OBJECTS, "too many indexed dependencies");
                    waiting.entry(input).or_default().push(id);
                }
            }
            if inputs.is_empty() {
                ready.push(id);
            } else {
                count.insert(id, inputs.len());
            }
        }
        let mut order = Vec::new();
        while let Some(done) = ready.pop() {
            order.push(done);
            for child in waiting.remove(&done).unwrap_or_default() {
                let remaining = count
                    .get_mut(&child)
                    .context("invalid verification order")?;
                *remaining -= 1;
                if *remaining == 0 {
                    ready.push(child);
                }
            }
        }
        ensure!(order.len() == trees.len(), "cyclic indexed dependencies");
        Ok(order)
    }

    fn indexed(&mut self, entry: &ManifestEntry, verified: &HashSet<Hash>) -> Result<bool> {
        let Some(base) = self.base.as_ref().filter(|base| base.indexed) else {
            return Ok(false);
        };
        if entry.size <= dits_core::range_index::WIDTH {
            return Ok(false);
        }
        let recipe = self
            .dest
            .recipe(entry)?
            .context("expected an indexed recipe")?;
        let checked_bytes = if let Recipe::Assembly(op) = recipe {
            ensure!(
                op.column_layout().is_some()
                    && op.path == entry.path
                    && (base.trusts(op.manifest)
                        || verified.contains(&op.manifest)
                        || self.same_field_source(entry, &op)?),
                "indexed column needs a verified source at the same path"
            );
            self.dest.check_restorable(entry)?;
            let proof = self.dest.open_field_index(entry)?;
            self.stats.field_index_bytes = self
                .stats
                .field_index_bytes
                .checked_add(proof.cache_bytes())
                .context("field index byte count overflow")?;
            2 * proof.retained_bytes()
        } else {
            let edit = self.dest.edit_body(recipe)?;
            ensure!(
                (base.trusts(edit.manifest) || verified.contains(&edit.manifest))
                    && edit.path == entry.path,
                "indexed transfer needs a verified source at the same path"
            );
            let previous;
            let source = if edit.manifest == base.manifest {
                &base.tree
            } else {
                previous = self.dest.load_manifest(&edit.manifest)?;
                &previous
            };
            let prior = source.get(&entry.path).context("missing indexed source")?;
            self.dest.check_restorable(entry)?;
            let proof = super::range_index::Proof::open(self.dest, prior, &edit)?;
            proof.verify_and_cache(self.dest, entry)?;
            2 * proof.affected_bytes()
        };
        self.stats.indexed_files += 1;
        self.stats.indexed_file_bytes = self
            .stats
            .indexed_file_bytes
            .checked_add(entry.size)
            .context("indexed verification length overflow")?;
        self.stats.indexed_read_bytes = self
            .stats
            .indexed_read_bytes
            .checked_add(checked_bytes)
            .context("indexed read count overflow")?;
        Ok(true)
    }

    /// Request each immutable ID once. The only deferred payloads are commits
    /// during ancestry preflight. No divergent branch can write even an object.
    async fn read(
        &mut self,
        key: Payload,
        expected: Option<u64>,
        metadata: bool,
    ) -> Result<Option<Vec<u8>>> {
        if let Some(&size) = self.seen.get(&key) {
            ensure!(expected.is_none_or(|n| n == size), "conflicting object lengths");
            if !metadata {
                return Ok(None);
            }
            // A program may have appeared as plain media in another file.
            // Planning may previously have counted it without reading it.
            if self.stats.dry_run && !key.present(self.dest)? {
                let bytes = self.source.object(key, size).await?;
                ensure!(bytes.len() as u64 == size, "recipe size mismatch");
                if matches!(self.source, Peer::Http { .. }) {
                    self.stats.http_body_bytes += size;
                }
                return Ok(Some(bytes));
            }
            return Ok(Some(key.read(self.dest)?));
        }
        ensure!(self.seen.len() < MAX_OBJECTS, "sync exceeds {MAX_OBJECTS} unique objects");
        ensure!(expected.is_none_or(|n| n <= key.limit()), "oversized object declaration");
        let present = key.present(self.dest)?;
        let skip_body = self.stats.dry_run && !metadata && !present;
        let room = self
            .limit
            .checked_sub(self.stats.bytes)
            .context("transfer limit exceeded")?;
        let bytes = if present {
            Some(
                key.read(self.dest)
                    .context("existing receiver object failed verification")?,
            )
        } else if skip_body {
            None
        } else {
            ensure!(expected.is_none_or(|n| n <= room), "transfer limit exceeded");
            Some(
                self.source
                    .object(key, room.min(expected.unwrap_or(u64::MAX)))
                    .await?,
            )
        };
        let size = match (&bytes, expected) {
            (Some(b), _) => b.len() as u64,
            (None, Some(n)) => n,
            (None, None) => self.source.length(key).await?,
        };
        ensure!(expected.is_none_or(|n| n == size), "object length disagrees with manifest");
        self.seen.insert(key, size);
        if present {
            self.stats.skipped += 1;
        } else {
            ensure!(size <= room, "transfer limit exceeded");
            self.stats
                .count(key, size, !skip_body && matches!(self.source, Peer::Http { .. }));
            if !self.stats.dry_run && !matches!(key, Payload::Cas(ObjectType::Commit, _)) {
                key.store(self.dest, bytes.as_deref().context("missing object body")?)?;
            }
        }
        Ok(bytes)
    }

    async fn history(&mut self, mut stack: Vec<Hash>, previous: Option<Hash>) -> Result<Vec<Hash>> {
        let mut trees = Vec::new();
        let mut commits = HashSet::new();
        let mut missing = Vec::new();
        let mut pending = 0u64;
        while let Some(hash) = stack.pop() {
            if !commits.insert(hash) {
                continue;
            }
            ensure!(commits.len() <= MAX_REVISIONS, "too many revisions");
            if self.base.as_ref().is_some_and(|old| {
                old.commit == hash || old.parent.is_some_and(|(id, _)| id == hash)
            }) {
                continue;
            }
            let key = Payload::Cas(ObjectType::Commit, hash);
            let data = self
                .read(key, None, true)
                .await?
                .context("missing commit")?;
            let commit = ObjectStore::decode_commit(&hash, &data)?;
            stack.extend(commit.all_parents());
            ensure!(stack.len() <= MAX_REVISIONS, "too many pending parents");
            trees.push(commit.manifest);
            if !self.stats.dry_run && !key.present(self.dest)? {
                pending += data.len() as u64;
                ensure!(pending <= MAX_PENDING_COMMITS, "commit preflight exceeds 128 MiB");
                missing.push((key, data));
            }
        }
        ensure!(
            previous.is_none_or(|old| commits.contains(&old)),
            "refusing non-fast-forward sync. The receiver is ahead or the histories diverge"
        );
        for (key, bytes) in missing {
            key.store(self.dest, &bytes)?;
        }
        Ok(trees)
    }

    async fn entry(&mut self, entry: &ManifestEntry, trees: &mut Vec<Hash>) -> Result<()> {
        ensure!(metadata_component(&entry.path).is_none(), "metadata in a received tree");
        if entry.storage == StorageStrategy::RecipeV1 {
            let [root] = entry.chunks.as_slice() else {
                bail!("expected one recipe root")
            };
            ensure!(root.size <= MAX_RECIPE as u64 && root.offset == 0, "invalid recipe root");
            let first = self.programs.insert(root.hash);
            let bytes = self
                .read(Payload::Cas(ObjectType::Chunk, root.hash), Some(root.size), first)
                .await?;
            if first {
                let recipe = Recipe::decode(&bytes.context("missing recipe bytes")?)
                    .map_err(anyhow::Error::msg)?;
                ensure!(
                    recipe.output_size().map_err(anyhow::Error::msg)? == entry.size,
                    "recipe length mismatch"
                );
                match recipe {
                    Recipe::Blocks(blocks) => {
                        for b in blocks {
                            self.read(
                                Payload::Cas(ObjectType::Chunk, b.hash),
                                Some(u64::from(b.size)),
                                false,
                            )
                            .await?;
                        }
                    },
                    Recipe::Residual(r) => {
                        for p in r.parts {
                            self.read(
                                Payload::Cas(ObjectType::Chunk, p.hash),
                                Some(u64::from(p.bytes)),
                                false,
                            )
                            .await?;
                        }
                        trees.push(r.predictor.manifest);
                    },
                    Recipe::Reapply(r) => {
                        self.read(
                            Payload::Cas(ObjectType::Chunk, r.operation),
                            Some(u64::from(r.encoded_size)),
                            false,
                        )
                        .await?;
                        trees.push(r.manifest);
                    },
                    Recipe::Edit(e) => trees.push(e.manifest),
                    Recipe::Assembly(e) => {
                        if !self.same_field_source(entry, &e)? {
                            trees.push(e.manifest);
                        }
                    },
                }
            }
            return Ok(());
        }
        if entry.is_git_text() {
            ensure!(entry.chunks.is_empty() && entry.mp4_metadata.is_none(), "ambiguous Git entry");
            let key = Payload::text(entry.git_oid.as_deref().context("expected Git blob ID")?)?;
            self.read(key, Some(entry.size), false).await?;
            return Ok(());
        }
        for part in &entry.chunks {
            self.read(Payload::Cas(ObjectType::Chunk, part.hash), Some(part.size), false)
                .await?;
        }
        if let Some(mp4) = &entry.mp4_metadata {
            for hash in mp4
                .ftyp_hash
                .into_iter()
                .chain(mp4.moov_hash)
                .chain(mp4.other_atoms.iter().filter_map(|atom| atom.hash))
            {
                self.read(Payload::Cas(ObjectType::Blob, hash), None, false)
                    .await?;
            }
        }
        Ok(())
    }

    async fn trees(&mut self, mut stack: Vec<Hash>) -> Result<HashSet<Hash>> {
        let mut trees = HashSet::new();
        while let Some(hash) = stack.pop() {
            if self.base.as_ref().is_some_and(|old| old.trusts(hash)) || !trees.insert(hash) {
                continue;
            }
            ensure!(trees.len() <= MAX_REVISIONS, "too many manifests");
            let data = self
                .read(Payload::Cas(ObjectType::Manifest, hash), None, true)
                .await?
                .context("missing manifest")?;
            let tree = ObjectStore::decode_manifest(&hash, &data)?;
            drop(data);
            for (name, entry) in tree.iter() {
                if self.unchanged(entry)? {
                    self.stats.reused_entries += 1;
                    continue;
                }
                self.entry(entry, &mut stack)
                    .await
                    .with_context(|| format!("receiving '{name}'"))?;
                ensure!(stack.len() <= MAX_REVISIONS, "too many pending manifests");
            }
        }
        Ok(trees)
    }

    fn verify(
        &mut self,
        mut trees: HashSet<Hash>,
        prime: Option<Hash>,
        movies: &[String],
    ) -> Result<()> {
        let mut checked = HashSet::new();
        // Process the received tip first when indexing. Historical versions
        // of the same entry never need a second full replay or a cache.
        if let Some(id) = prime {
            ensure!(trees.remove(&id), "missing snapshot for indexing");
            if !movies.is_empty() {
                let selected = self.dest.load_manifest(&id)?;
                for path in movies {
                    ensure!(
                        selected.get(path).is_some(),
                        "missing movie at the requested revision: {path}"
                    );
                }
            }
        }
        let mut verified = HashSet::new();
        let order = self.verification_order(trees)?;
        for id in prime.into_iter().chain(order) {
            let tree = self.dest.load_manifest(&id)?;
            for (path, entry) in tree.iter() {
                if self.unchanged(entry)? {
                    continue;
                }
                let fingerprint = Hasher::hash(&serde_json::to_vec(entry)?);
                if checked.insert(fingerprint) {
                    ensure!(checked.len() <= MAX_OBJECTS, "too many versions to verify");
                    if self
                        .indexed(entry, &verified)
                        .with_context(|| format!("indexed verification of '{path}'"))?
                    {
                        continue;
                    }
                    if prime == Some(id) && movies.iter().any(|m| m == path) {
                        self.stats.built_index_bytes += self
                            .dest
                            .build_hevc_index(entry)
                            .with_context(|| format!("indexing video fields in '{path}'"))?;
                    } else if prime == Some(id)
                        && movies.is_empty()
                        && entry.size > dits_core::range_index::WIDTH
                    {
                        self.stats.built_index_bytes +=
                            self.dest.build_verification_index(entry).with_context(|| {
                                format!("building verification index for '{path}'")
                            })?;
                    } else {
                        self.dest
                            .materialize(entry, &mut VerifyOnly)
                            .with_context(|| {
                                format!("verifying '{path}' before advancing a reference")
                            })?;
                    }
                    self.stats.verified_file_bytes = self
                        .stats
                        .verified_file_bytes
                        .checked_add(entry.size)
                        .context("logical verification length overflow")?;
                }
            }
            verified.insert(id);
        }
        Ok(())
    }
}

impl Repository {
    /// Clone exactly a snapshot of local branches, tags and detached HEAD.
    /// No hooks, local Git configuration, secrets or staging-only files travel.
    pub async fn import_roots(&self, source: &Repository, roots: Vec<Hash>) -> Result<SyncReport> {
        let peer = Peer::Local(source);
        let mut receiver = Receiver {
            dest:     self,
            base:     None,
            source:   &peer,
            seen:     HashMap::new(),
            programs: HashSet::new(),
            stats:    SyncReport::default(),
            limit:    u64::MAX,
        };
        let needed = receiver.history(roots, None).await?;
        let trees = receiver.trees(needed).await?;
        self.objects().flush()?;
        if receiver.stats.text_bytes > 0 {
            flush_written_files(self.dits_dir())?;
        }
        receiver.verify(trees, None, &[])?;
        Ok(receiver.stats)
    }

    /// Receive a single immutable graph, optionally publishing one destination
    /// branch. The target is never force-updated and the sender is never
    /// changed.
    pub async fn receive(
        &self,
        peer: &Peer<'_>,
        branch: &str,
        into: &str,
        mode: ReceiveMode,
        max_bytes: Option<u64>,
    ) -> Result<SyncReport> {
        self.receive_with_fields(peer, branch, into, mode, max_bytes, &[])
            .await
    }

    /// During a full verification optionally retain the HEVC control fields
    /// of selected tip files. Validate all content before updating the ref.
    pub async fn receive_with_fields(
        &self,
        peer: &Peer<'_>,
        branch: &str,
        into: &str,
        mode: ReceiveMode,
        max_bytes: Option<u64>,
        movies: &[String],
    ) -> Result<SyncReport> {
        ensure!(
            movies.len() <= 1024
                && (movies.is_empty() || matches!(mode, ReceiveMode::Advance | ReceiveMode::Plan)),
            "use at most 1024 video paths during full sync"
        );
        if let Peer::Local(source) = peer {
            ensure!(self.dits_dir() != source.dits_dir(), "cannot sync a repository with itself");
        }
        ensure!(
            !self.objects().encryption_enabled(),
            "encrypted stores require a separate transport"
        );
        let objects_only = mode == ReceiveMode::Objects;
        let previous = if objects_only {
            None
        } else {
            validate_new_ref_name(into)?;
            self.check_sync_branch(into)?;
            self.refs().get_branch(into)?
        };
        let dry_run =
            matches!(mode, ReceiveMode::Plan | ReceiveMode::Incremental { plan: true, .. });
        let base = if let ReceiveMode::Incremental { indexed, .. } = mode {
            let commit = previous
                .context("incremental sync requires an existing verified destination branch")?;
            let old = self.load_commit(&commit)?;
            let manifest = old.manifest;
            let tree = self.load_manifest(&manifest)?;
            let parent = if let Some(id) = old.parent.filter(|_| indexed) {
                Some((id, self.load_commit(&id)?.manifest))
            } else {
                None
            };
            Some(Baseline { commit, manifest, tree, indexed, parent })
        } else {
            None
        };
        let (head, control) = peer.tip(branch).await?;
        let mut receiver = Receiver {
            dest: self,
            source: peer,
            seen: HashMap::new(),
            programs: HashSet::new(),
            stats: SyncReport {
                head: head.to_hex(),
                branch: (!objects_only).then(|| into.to_string()),
                dry_run,
                trusted_base: base.as_ref().map(|old| old.commit.to_hex()),
                http_body_bytes: control,
                ..SyncReport::default()
            },
            limit: max_bytes.unwrap_or(u64::MAX),
            base,
        };
        let needed = receiver.history(vec![head], previous).await?;
        let trees = receiver.trees(needed).await?;
        if dry_run {
            return Ok(receiver.stats);
        }
        self.objects().flush()?;
        if receiver.stats.text_bytes > 0 {
            flush_written_files(self.dits_dir())?;
        }
        let prime = if mode == ReceiveMode::BuildIndex || !movies.is_empty() {
            Some(self.load_commit(&head)?.manifest)
        } else {
            None
        };
        if previous != Some(head) || receiver.stats.copied != 0 || prime.is_some() {
            receiver.verify(trees, prime, movies)?;
        }
        if !objects_only && previous != Some(head) {
            let _lock = self.lock()?;
            ensure!(
                self.refs().get_branch(into)? == previous,
                "receiver branch moved during transfer. Retry sync"
            );
            self.check_sync_branch(into)?;
            let action = format!("sync: {branch} into {into}");
            if self.current_branch()?.as_deref() == Some(into) {
                self.ensure_no_operation()?;
                let result = self.move_worktree_to(&head, OverwritePolicy::Preserve)?;
                receiver.stats.restored_files = result.files_restored;
                receiver.stats.patched_files = result.files_patched;
                receiver.stats.patched_bytes = result.bytes_patched;
                self.move_head(&head, &action)?;
            } else {
                self.move_branch(into, &head, &action)?;
            }
            receiver.stats.ref_updated = true;
        }
        Ok(receiver.stats)
    }

    fn check_sync_branch(&self, name: &str) -> Result<()> {
        if let Some(path) = self.branch_user(name)? {
            ensure!(path == self.work_dir(), "branch is checked out in another working tree");
            self.ensure_no_operation()?;
        }
        Ok(())
    }
}
