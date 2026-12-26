//! One verified, fast-forward-only branch transaction. The sender is read
//! only. Downloaded objects are immutable and reusable across interruptions.
//! Publication rechecks the old tip under the receiver's repository lock.

use std::collections::{HashMap, HashSet};

use anyhow::{bail, ensure, Context, Result};
use dits_core::recipe::{Recipe, MAX_RECIPE};
use serde::Serialize;

use super::{
    atomic::flush_written_files,
    peer::{Payload, Peer},
    validate_new_ref_name, ObjectStore, ObjectType, OverwritePolicy, Repository, VerifyOnly,
};
use crate::{
    core::{Hash, Hasher, ManifestEntry, StorageStrategy},
    util::metadata_component,
};

const MAX_OBJECTS: usize = 4_194_304;
const MAX_REVISIONS: usize = 1_048_576;
const MAX_PENDING_COMMITS: u64 = 128 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiveMode {
    /// Receive and fast-forward exactly one branch on the destination.
    Advance,
    /// Receive the graph but leave all refs and files alone.
    Objects,
    /// Count missing payload without installing anything or fetching media.
    Plan,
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
    pub verified_file_bytes: u64,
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

struct Receiver<'a> {
    source:   &'a Peer<'a>,
    dest:     &'a Repository,
    seen:     HashMap<Payload, u64>,
    programs: HashSet<Hash>,
    stats:    SyncReport,
    limit:    u64,
}

impl Receiver<'_> {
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
                    Recipe::Edit(e) => trees.push(e.manifest),
                    Recipe::Assembly(e) => trees.push(e.manifest),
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
            if !trees.insert(hash) {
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
                self.entry(entry, &mut stack)
                    .await
                    .with_context(|| format!("receiving '{name}'"))?;
                ensure!(stack.len() <= MAX_REVISIONS, "too many pending manifests");
            }
        }
        Ok(trees)
    }

    fn verify(&mut self, trees: HashSet<Hash>) -> Result<()> {
        let mut checked = HashSet::new();
        for id in trees {
            let tree = self.dest.load_manifest(&id)?;
            for (path, entry) in tree.iter() {
                let fingerprint = Hasher::hash(&serde_json::to_vec(entry)?);
                if checked.insert(fingerprint) {
                    ensure!(checked.len() <= MAX_OBJECTS, "too many versions to verify");
                    self.dest
                        .materialize(entry, &mut VerifyOnly)
                        .with_context(|| {
                            format!("verifying '{path}' before advancing a reference")
                        })?;
                    self.stats.verified_file_bytes = self
                        .stats
                        .verified_file_bytes
                        .checked_add(entry.size)
                        .context("logical verification length overflow")?;
                }
            }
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
        receiver.verify(trees)?;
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
        let (head, control) = peer.tip(branch).await?;
        let mut receiver = Receiver {
            dest:     self,
            source:   peer,
            seen:     HashMap::new(),
            programs: HashSet::new(),
            stats:    SyncReport {
                head: head.to_hex(),
                branch: (!objects_only).then(|| into.to_string()),
                dry_run: mode == ReceiveMode::Plan,
                http_body_bytes: control,
                ..SyncReport::default()
            },
            limit:    max_bytes.unwrap_or(u64::MAX),
        };
        let needed = receiver.history(vec![head], previous).await?;
        let trees = receiver.trees(needed).await?;
        if mode == ReceiveMode::Plan {
            return Ok(receiver.stats);
        }
        self.objects().flush()?;
        if receiver.stats.text_bytes > 0 {
            flush_written_files(self.dits_dir())?;
        }
        if previous != Some(head) || receiver.stats.copied != 0 {
            receiver.verify(trees)?;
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
