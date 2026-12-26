//! Linux only. An extent the kernel reports as a hole reads as zero, but
//! the saved version may contain data there. A safe comparison takes the
//! UNION of both sets of possible data and checks every byte in the union.
//! No inode timestamp or user-provided range is proof of unchanged bytes.
use std::{collections::HashMap, ops::Range, os::fd::AsRawFd};

use dits_core::recipe::{Edit, Patch, Recipe, Transform, MAX_LINKS};

use super::*;
use crate::store::range_index::Proof;

const MAX_COMPARE: u64 = 256 << 20;
const MAX_SPANS: usize = 1 << 17;
const LIMITED: &str = "sparse comparison exceeds the 256 MiB or extent budget. Use the full scan";

#[derive(Default)]
struct Regions(Vec<Range<u64>>);

impl Regions {
    fn cover(&mut self, begin: u64, length: u64) -> Result<(), RepoError> {
        if self.0.len() >= MAX_SPANS || length > MAX_COMPARE {
            return Err(invalid(LIMITED));
        }
        let end = begin
            .checked_add(length)
            .ok_or_else(|| invalid("sparse range overflow"))?;
        self.0.push(begin..end);
        Ok(())
    }

    fn physical(&mut self, file: &File, size: u64) -> Result<(), RepoError> {
        let seek = |offset: u64, directive| -> io::Result<u64> {
            // SAFETY: the borrowed file owns the descriptor throughout this
            // synchronous call. All offsets are below the recipe size limit.
            let n = unsafe { libc::lseek64(file.as_raw_fd(), offset as libc::off64_t, directive) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if directive == libc::SEEK_DATA && err.raw_os_error() == Some(libc::ENXIO) {
                    Ok(size)
                } else {
                    Err(err)
                }
            } else {
                Ok(n as u64)
            }
        };
        let mut at = 0;
        while at < size {
            let first = seek(at, libc::SEEK_DATA)?;
            if first == size {
                break;
            }
            let end = seek(first, libc::SEEK_HOLE)?;
            if first < at || first >= end || end > size {
                return Err(invalid("filesystem returned an inconsistent sparse range"));
            }
            self.cover(first, end - first)?;
            at = end;
        }
        Ok(())
    }

    /// This path accepts only verified block maps and aligned local edits.
    /// Even a single nonzero byte makes the whole block potentially live.
    fn recorded(&mut self, repo: &Repository, entry: &ManifestEntry) -> Result<(), RepoError> {
        let mut current = std::borrow::Cow::Borrowed(entry);
        for _ in 0..MAX_LINKS {
            let entry = current.as_ref();
            match repo.recipe(entry)? {
                Some(Recipe::Blocks(blocks)) => {
                    let mut properties = HashMap::new();
                    let mut checked = 0_u64;
                    let mut start = 0_u64;
                    for block in blocks {
                        if let std::collections::hash_map::Entry::Vacant(slot) =
                            properties.entry(block.hash)
                        {
                            checked += u64::from(block.size);
                            if checked > MAX_COMPARE {
                                return Err(invalid(LIMITED));
                            }
                            let body = repo.objects().load_chunk(&block.hash)?;
                            slot.insert((body.data.len(), body.data.iter().all(|&b| b == 0)));
                        }
                        let (size, zero) = properties[&block.hash];
                        if size != block.size as usize {
                            return Err(invalid("sparse block length mismatch"));
                        }
                        let bytes = u64::from(block.size) * u64::from(block.count);
                        if !zero {
                            self.cover(start, bytes)?;
                        }
                        start += bytes;
                    }
                    if start != entry.size {
                        return Err(invalid("sparse block total mismatch"));
                    }
                    return Ok(());
                },
                Some(program @ (Recipe::Edit(_) | Recipe::Reapply(_))) => {
                    let edit = repo.edit_body(program)?;
                    let source = repo
                        .load_manifest(&edit.manifest)?
                        .remove(&edit.path)
                        .ok_or_else(|| invalid("missing sparse source"))?;
                    // The same complete effect list used in root
                    // authentication.
                    dits_core::range_index::Plan::new(source.size, &edit).map_err(invalid)?;
                    current = std::borrow::Cow::Owned(source);
                    match edit.transform {
                        Transform::Identity => {},
                        Transform::Sites(sites) => {
                            for &at in sites.offsets() {
                                self.cover(at, u64::from(sites.width()))?;
                            }
                        },
                        Transform::Strided(ref light) => {
                            let (begin, end) = light.span();
                            self.cover(begin, end - begin)?;
                        },
                        Transform::Lighting(ref light) => {
                            let (begin, end) = light.span();
                            self.cover(begin, end - begin)?;
                        },
                        Transform::Region { begin, length, .. }
                        | Transform::Words { begin, length, .. } => self.cover(begin, length)?,
                        _ => return Err(invalid("unsupported sparse transform")),
                    }
                    for patch in edit.patches {
                        self.cover(patch.at, patch.remove)?;
                    }
                },
                _ => {
                    return Err(invalid(
                        "sparse comparison requires a recorded block map or a local edit of it",
                    ))
                },
            }
        }
        Err(invalid("sparse recipe history limit"))
    }

    fn union(mut self, size: u64) -> Result<Vec<Range<u64>>, RepoError> {
        self.0.sort_unstable_by_key(|r| r.start);
        let mut result: Vec<Range<u64>> = vec![];
        for range in self.0 {
            if range.start >= range.end || range.end > size {
                return Err(invalid("invalid sparse interval"));
            }
            if let Some(last) = result.last_mut().filter(|last| last.end >= range.start) {
                last.end = last.end.max(range.end);
            } else {
                result.push(range);
            }
        }
        if result.iter().map(|r| r.end - r.start).sum::<u64>() > MAX_COMPARE {
            return Err(invalid(LIMITED));
        }
        Ok(result)
    }
}

struct Comparison {
    compared: u64,
    changed:  u64,
    runs:     Vec<Run>,
}

impl Comparison {
    fn check(&self) -> Result<(), RepoError> {
        if self.changed != 0 {
            return Err(invalid("working file differs from the required recorded version"));
        }
        Ok(())
    }

    fn edit(self, tree: Hash, entry: &ManifestEntry) -> Result<Edit, RepoError> {
        if self.changed == 0 {
            return Err(RepoError::NothingToCommit);
        }
        let mut edit = Edit::source(tree, entry.path.clone(), entry.size);
        // A uniform clipped change in a single run does not need its
        // literal pixels. Verify every adjustment, including the endpoints.
        if let [run] = self.runs.as_slice() {
            if run.old.len() > 34 {
                let mut fit = dits_core::predict::OffsetFit::new(run.old.len() as u64);
                if fit.extend(&run.old, &run.new) {
                    if let Some(Transform::Add { delta, period: 1, active: 1 }) = fit.finish() {
                        let mut result = run.old.clone();
                        edit.transform = Transform::Region {
                            begin: run.offset,
                            length: run.old.len() as u64,
                            delta,
                            period: 1,
                            active: 1,
                        };
                        edit.transform
                            .apply(run.offset, &mut result)
                            .map_err(invalid)?;
                        if result == run.new {
                            return Ok(edit);
                        }
                        edit.transform = Transform::Identity;
                    }
                }
            }
        }
        edit.patches = self
            .runs
            .into_iter()
            .map(|r| Patch { at: r.offset, remove: r.old.len() as u64, data: r.new })
            .collect();
        Ok(edit)
    }
}

fn compare(
    repo: &Repository,
    entry: &ManifestEntry,
    file: &mut File,
) -> Result<Comparison, RepoError> {
    let before = file.metadata()?;
    if before.len() != entry.size
        || !regular(&before)
        || is_executable(&before) != (entry.mode == FileMode::Executable)
    {
        return Err(invalid(
            "expected a writable single-link regular file with the recorded mode and length",
        ));
    }
    let mut regions = Regions::default();
    regions.recorded(repo, entry)?;
    regions.physical(file, entry.size)?;
    let map = repo.content_map(entry)?;
    let mut old = vec![0; WINDOW];
    let mut actual = vec![0; WINDOW];
    let mut result = Comparison { compared: 0, changed: 0, runs: Vec::new() };
    for r in regions.union(entry.size)? {
        file.seek(SeekFrom::Start(r.start))?;
        let mut pos = r.start;
        while pos < r.end {
            let n = (r.end - pos).min(WINDOW as u64) as usize;
            if map.read_at(repo.objects(), pos, &mut old[..n])? != n {
                return Err(invalid("sparse comparison short read"));
            }
            file.read_exact(&mut actual[..n])?;
            if !differences(
                &mut result.runs,
                &mut result.changed,
                (MAX_CHANGED as u64).min(entry.size / 4),
                pos,
                &old[..n],
                &actual[..n],
            ) {
                return Err(invalid("sparse change exceeds the in-place edit budget"));
            }
            result.compared += n as u64;
            pos += n as u64;
        }
    }
    if Fingerprint::of(&before) != Fingerprint::of(&file.metadata()?) {
        return Err(invalid("working file changed during sparse comparison"));
    }
    Ok(result)
}

impl Repository {
    fn locked_sparse(&self, path: &str) -> Result<(PathBuf, File, Fingerprint), RepoError> {
        validate_path(path)?;
        let full = self.resolve_worktree_path(path)?;
        let meta = fs::symlink_metadata(&full)?;
        if !regular(&meta) {
            return Err(invalid("expected single-link regular file"));
        }
        let file = open_locked(&full)?.ok_or_else(|| invalid("cannot lock working file"))?;
        let stamp = Fingerprint::of(&file.metadata()?);
        if stamp != Fingerprint::of(&meta) {
            return Err(invalid("sparse file identity changed"));
        }
        Ok((full, file, stamp))
    }

    /// Take a verified-input snapshot of the edit, without mutating the
    /// working file. Publication separately proves the old and new roots.
    pub fn sparse_edit(&self, parent: Hash, path: &str) -> Result<(Edit, u64), RepoError> {
        let _guard = self.lock()?;
        let tree = self.load_commit(&parent)?.manifest;
        let entry = self
            .load_manifest(&tree)?
            .remove(path)
            .ok_or_else(|| RepoError::FileNotFound(path.into()))?;
        let (full, mut file, stamp) = self.locked_sparse(path)?;
        let change = compare(self, &entry, &mut file)?;
        if stamp != Fingerprint::of(&file.metadata()?)
            || stamp != Fingerprint::of(&fs::symlink_metadata(full)?)
        {
            return Err(invalid("sparse file changed while scanning"));
        }
        let count = change.compared;
        Ok((change.edit(tree, &entry)?, count))
    }

    /// Both directions are supported. One file must be an indexed edit of
    /// the other at the same path. Verify that connection before any write.
    pub fn restore_with_basis(
        &self,
        path: &str,
        basis: Hash,
        target: Hash,
    ) -> Result<u64, RepoError> {
        let _guard = self.lock()?;
        let from_tree = self.load_commit(&basis)?.manifest;
        let to_tree = self.load_commit(&target)?.manifest;
        let load = |id: &Hash| -> Result<ManifestEntry, RepoError> {
            self.load_manifest(id)?
                .remove(path)
                .ok_or_else(|| RepoError::FileNotFound(path.into()))
        };
        let prior = load(&from_tree)?;
        let next = load(&to_tree)?;
        if prior.size != next.size || prior.mode != next.mode {
            return Err(invalid("in-place updates require the same length and mode"));
        }
        let mut related = false;
        for (old, tree, new) in [(&prior, from_tree, &next), (&next, to_tree, &prior)] {
            if let Some(program @ (Recipe::Edit(_) | Recipe::Reapply(_))) = self.recipe(new)? {
                let edit = self.edit_body(program)?;
                if edit.manifest == tree && edit.path == path {
                    Proof::open(self, old, &edit)?.verify_and_cache(self, new)?;
                    related = true;
                    break;
                }
            }
        }
        if !related {
            return Err(invalid("expected a direct indexed edit of the other revision"));
        }
        let (full, mut file, stamp) = self.locked_sparse(path)?;
        compare(self, &prior, &mut file)?.check()?;
        let mut change = compare(self, &next, &mut file)?;
        for run in &mut change.runs {
            std::mem::swap(&mut run.old, &mut run.new);
        }
        let meta = file.metadata()?;
        let update = Undo {
            path:   path.into(),
            device: meta.dev(),
            inode:  meta.ino(),
            size:   prior.size,
            before: prior.content_hash,
            after:  next.content_hash,
            runs:   change.runs,
        };
        if update.identify(&file, &full)? != stamp {
            return Err(invalid("working file changed before update"));
        }
        if change.changed == 0 {
            return Ok(0);
        }
        let journal = update.publish(self.state_dir())?;
        if update.identify(&file, &full)? != stamp {
            remove_journal(&journal)?;
            return Err(invalid("working file changed before applying sparse update"));
        }
        let mut apply = || -> Result<(), RepoError> {
            update.write_runs(&mut file, &full, false)?;
            let after = update.identify(&file, &full)?;
            compare(self, &next, &mut file)?.check()?;
            if update.identify(&file, &full)? != after {
                return Err(invalid("sparse file changed after update"));
            }
            Ok(())
        };
        if let Err(error) = apply() {
            if let Err(rollback) = update.rollback(&mut file, &full, &journal) {
                return Err(invalid(format!(
                    "{error}. Rollback failed ({rollback}). Preserve the file and run 'dits \
                     recover'"
                )));
            }
            return Err(error);
        }
        remove_journal(&journal)?;
        Ok(change.changed)
    }
}
