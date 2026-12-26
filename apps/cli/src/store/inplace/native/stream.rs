//! A dense edit can change more bytes than fit in a small undo journal.
//! When BOTH versions already exist in immutable storage they are the undo
//! and redo data. Pin their exact commits, verify both before the first
//! write, and retain the same recovery contract as the literal journal.
//! This mode is opt-in. It never discards unrelated working changes.

use std::os::unix::fs::FileExt;

use dits_core::{
    combine::Aligned,
    recipe::{Edit, Recipe, Transform},
};

use super::*;

pub(super) const VERSION: &[u8; 8] = b"DITSUND\x02";

#[derive(Debug)]
struct Transfer {
    identity: Undo,
    from:     Hash,
    to:       Hash,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    Compare,
    Apply,
    CheckRollback,
    Rollback,
}

impl Transfer {
    fn encode(&self) -> Vec<u8> {
        let mut bytes = self.identity.header(VERSION);
        bytes.extend(self.from.as_bytes());
        bytes.extend(self.to.as_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self, RepoError> {
        let mut data = bytes
            .strip_prefix(VERSION)
            .ok_or_else(|| invalid("unknown streaming update journal"))?;
        let identity = Undo::read_header(&mut data)?;
        let from = Hash::from_bytes(exact(&mut data)?);
        let to = Hash::from_bytes(exact(&mut data)?);
        if !data.is_empty()
            || from == to
            || identity.before == identity.after
            || !(1..=dits_core::recipe::MAX_LOGICAL).contains(&identity.size)
        {
            return Err(invalid("inconsistent streaming update journal"));
        }
        Ok(Self { identity, from, to })
    }

    fn recordings(
        &self,
        repo: &Repository,
        file: &File,
    ) -> Result<(ManifestEntry, ManifestEntry), RepoError> {
        let id = &self.identity;
        let mode = is_executable(&file.metadata()?);
        let open = |commit, expected| -> Result<ManifestEntry, RepoError> {
            let entry = repo
                .manifest_of(&commit)?
                .remove(&id.path)
                .ok_or_else(|| RepoError::FileNotFound(id.path.clone()))?;
            if entry.content_hash != expected
                || entry.size != id.size
                || entry.file_type != crate::core::FileType::Regular
                || entry.mode == FileMode::Symlink
                || (entry.mode == FileMode::Executable) != mode
            {
                return Err(invalid(
                    "streaming update requires verified regular files of identical length and mode",
                ));
            }
            Ok(entry)
        };
        Ok((open(self.from, id.before)?, open(self.to, id.after)?))
    }

    /// For a direct length-preserving parent/child pair, both recordings
    /// share exactly the same input. Reconstruct that input once per pass.
    /// Still open both recorded maps and verify both complete identities.
    fn direct(
        &self,
        repo: &Repository,
        old: &ManifestEntry,
        new: &ManifestEntry,
    ) -> Result<Option<(bool, Edit)>, RepoError> {
        for (child, parent, reverse) in [(new, self.from, false), (old, self.to, true)] {
            let Some(program @ (Recipe::Edit(_) | Recipe::Reapply(_))) = repo.recipe(child)? else {
                continue;
            };
            let edit = repo.edit_body(program)?;
            if edit.path != self.identity.path
                || edit.manifest != repo.load_commit(&parent)?.manifest
                || Aligned::new(&edit, old.size).is_err()
            {
                continue;
            }
            // Fall back to the normal range reader when a sample could
            // straddle adjacent windows in this loop.
            if matches!(&edit.transform,Transform::Samples(s) if !s.field.aligned(WINDOW as u64))
                || matches!(&edit.transform,Transform::Strided(s) if !s.aligned())
            {
                continue;
            }
            return Ok(Some((reverse, edit)));
        }
        Ok(None)
    }

    fn pass(
        &self,
        repo: &Repository,
        full: &Path,
        file: &mut File,
        step: Pass,
    ) -> Result<u64, RepoError> {
        let write = matches!(step, Pass::Apply | Pass::Rollback);
        let undo = matches!(step, Pass::CheckRollback | Pass::Rollback);
        let stamp = self.identity.identify(file, full)?;
        let (old, new) = self.recordings(repo, file)?;
        let mut prior = repo.open_entry(&old)?;
        let mut next = repo.open_entry(&new)?;
        let pair = self.direct(repo, &old, &new)?;
        let direct = pair
            .as_ref()
            .map(|(reverse, edit)| {
                Aligned::new(edit, old.size)
                    .map(|command| (*reverse, command))
                    .map_err(invalid)
            })
            .transpose()?;
        let mut child_hash = Hasher::new();
        let n = old.size.min(WINDOW as u64) as usize;
        let (mut a, mut b, mut current) = (vec![0; n], vec![0; n], vec![0; n]);
        let mut position = 0;
        let mut changed = 0;
        while position < old.size {
            let n = (old.size - position).min(WINDOW as u64) as usize;
            let (a, b, current) = (&mut a[..n], &mut b[..n], &mut current[..n]);
            if let Some((reverse, command)) = &direct {
                // The inverse is never guessed. To undo lossy operations,
                // load the immutable parent and reproduce the child again.
                let (parent, child) = if *reverse {
                    next.read_exact(b)?;
                    (&*b, &mut *a)
                } else {
                    prior.read_exact(a)?;
                    (&*a, &mut *b)
                };
                child.copy_from_slice(parent);
                command.apply(position, child).map_err(invalid)?;
                child_hash.update(child);
            } else {
                prior.read_exact(a)?;
                next.read_exact(b)?;
            }
            file.read_exact_at(current, position)?;
            if current != a {
                // Recovery may restart at any point, even in the middle of
                // an individual write. A third value is never overwritten.
                if !undo
                    || current
                        .iter()
                        .zip(a.iter())
                        .zip(b.iter())
                        .any(|((seen, x), y)| seen != x && seen != y)
                {
                    return Err(invalid(
                        "working file differs from the verified preimage or was edited after \
                         interruption",
                    ));
                }
            }
            if write {
                self.identity.identify(file, full)?;
                let target = if undo { a } else { b };
                if current != target {
                    let mut i = 0;
                    while i < n {
                        while i < n && current[i] == target[i] {
                            i += 1;
                        }
                        let start = i;
                        while i < n && current[i] != target[i] {
                            i += 1;
                        }
                        if start != i {
                            file.write_all_at(&target[start..i], position + start as u64)?;
                            changed += (i - start) as u64;
                        }
                    }
                }
            }
            position += n as u64;
        }
        if let Some((reverse, _)) = direct {
            let expected = if reverse {
                next.verify_to_end()?;
                old.content_hash
            } else {
                prior.verify_to_end()?;
                new.content_hash
            };
            if child_hash.finalize() != expected {
                return Err(invalid("direct edit does not match its recorded file"));
            }
        } else {
            prior.verify_to_end()?;
            next.verify_to_end()?;
        }
        if write {
            file.sync_all()?;
            self.identity.verify_after_write(file, full, undo)?;
        } else if self.identity.identify(file, full)? != stamp {
            return Err(invalid("working file changed during verification"));
        }
        Ok(changed)
    }

    fn rollback(
        &self,
        repo: &Repository,
        path: &Path,
        file: &mut File,
        journal: &Path,
    ) -> Result<(), RepoError> {
        self.pass(repo, path, file, Pass::CheckRollback)?;
        self.pass(repo, path, file, Pass::Rollback)?;
        remove_journal(journal)
    }
}

fn open(repo: &Repository, path: &str) -> Result<(PathBuf, File, Metadata), RepoError> {
    validate_path(path)?;
    let full = repo.resolve_worktree_path(path)?;
    let info = fs::symlink_metadata(&full)?;
    if !regular(&info) {
        return Err(invalid("expected a writable single-link regular file"));
    }
    let file = open_locked(&full)?
        .ok_or_else(|| invalid("cannot exclusively lock media for streaming update"))?;
    if Fingerprint::of(&file.metadata()?) != Fingerprint::of(&info) {
        return Err(invalid("working file changed while opening it"));
    }
    Ok((full, file, info))
}

pub(super) fn recover(repo: &Repository, journal: &Path, data: &[u8]) -> Result<String, RepoError> {
    let transfer = Transfer::decode(data)?;
    let (full, mut file, _) = open(repo, &transfer.identity.path)?;
    transfer.rollback(repo, &full, &mut file, journal)?;
    Ok(transfer.identity.path)
}

impl Repository {
    /// Update an existing file at the exact preimage, writing only unequal
    /// runs. Existing recorded objects are required throughout the operation.
    /// Returns application bytes written to the file and journal body length.
    pub fn restore_streaming(
        &self,
        path: &str,
        from: Hash,
        to: Hash,
    ) -> Result<(u64, u64), RepoError> {
        let _guard = self.lock()?;
        let (full, mut file, info) = open(self, path)?;
        let read = |commit| -> Result<Hash, RepoError> {
            self.manifest_of(&commit)?
                .get(path)
                .map(|e| e.content_hash)
                .ok_or_else(|| RepoError::FileNotFound(path.to_string()))
        };
        let update = Transfer {
            identity: Undo {
                path:   path.to_string(),
                device: info.dev(),
                inode:  info.ino(),
                size:   info.len(),
                before: read(from)?,
                after:  read(to)?,
                runs:   Vec::new(),
            },
            from,
            to,
        };
        if !(1..=dits_core::recipe::MAX_LOGICAL).contains(&info.len()) {
            return Err(invalid("unsupported streaming update size"));
        }
        update.pass(self, &full, &mut file, Pass::Compare)?;
        if update.identity.before == update.identity.after {
            return Ok((0, 0));
        }
        let bytes = update.encode();
        let _ = Transfer::decode(&bytes)?;
        let journal = Undo::persist(self.state_dir(), &bytes)?;
        if update.identity.identify(&file, &full)? != Fingerprint::of(&info) {
            remove_journal(&journal)?;
            return Err(invalid("working file changed before streaming update"));
        }
        let written = match update.pass(self, &full, &mut file, Pass::Apply) {
            Ok(count) => count,
            Err(error) => {
                if let Err(rollback) = update.rollback(self, &full, &mut file, &journal) {
                    return Err(invalid(format!(
                        "{error}. Rollback failed ({rollback}). Preserve the file and run 'dits \
                         recover'"
                    )));
                }
                return Err(error);
            },
        };
        remove_journal(&journal)?;
        Ok((written, bytes.len() as u64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, Repository, Transfer, PathBuf, Vec<u8>, Vec<u8>) {
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        let path = temp.path().join("footage.raw");
        let a = vec![12; 280_000];
        let mut b = vec![235; a.len()];
        b[900..19000].fill(12);
        let commit = |bytes: &[u8]| {
            fs::write(&path, bytes).unwrap();
            repo.add("footage.raw").unwrap();
            repo.commit("master").unwrap().hash
        };
        let from = commit(&a);
        let to = commit(&b);
        fs::write(&path, &a).unwrap();
        let m = path.metadata().unwrap();
        let x = Transfer {
            identity: Undo {
                path:   "footage.raw".into(),
                device: m.dev(),
                inode:  m.ino(),
                size:   m.len(),
                before: Hasher::hash(&a),
                after:  Hasher::hash(&b),
                runs:   vec![],
            },
            from,
            to,
        };
        (temp, repo, x, path, a, b)
    }

    #[test]
    fn exact_v2_encoding_and_rejection_of_inconsistent_records() {
        let (_temp, _repo, mut update, _, a, _) = setup();
        update.identity.device = 7;
        update.identity.inode = 15;
        let mut wire = b"DITSUND\x02\x0b\x00footage.raw".to_vec();
        for n in [7u64, 15, a.len() as u64] {
            wire.extend(n.to_le_bytes());
        }
        for h in [update.identity.before, update.identity.after, update.from, update.to] {
            wire.extend(h.as_bytes());
        }
        assert_eq!(update.encode(), wire);
        assert_eq!(Transfer::decode(&wire).unwrap().encode(), wire);
        assert!(Undo::decode(&wire).is_err());
        for n in 0..wire.len() {
            assert!(Transfer::decode(&wire[..n]).is_err());
        }
        let mut invalid = wire.clone();
        invalid[7] = 3;
        assert!(Transfer::decode(&invalid).is_err());
        invalid[7] = 2;
        invalid[10] = b'/';
        assert!(Transfer::decode(&invalid).is_err());
        wire.push(0);
        assert!(Transfer::decode(&wire).is_err());
        update.to = update.from;
        assert!(Transfer::decode(&update.encode()).is_err());
    }

    #[test]
    fn a_window_straddling_edit_reads_its_parent_in_both_directions() {
        use dits_core::recipe::Patch;
        let root = tempfile::tempdir().unwrap();
        let repo = Repository::init(root.path()).unwrap();
        let file = "shot.raw";
        let path = root.path().join(file);
        let mut a = vec![245u8; WINDOW + 35];
        a[157..19000].fill(255);
        a[WINDOW + 10..WINDOW + 13].fill(12);
        let mut b: Vec<_> = a.iter().map(|&v| v.saturating_add(20)).collect();
        b[WINDOW - 3..WINDOW + 7].fill(35);
        let n = a.iter().zip(&b).filter(|(x, y)| x != y).count() as u64;
        fs::write(&path, &a).unwrap();
        repo.add(file).unwrap();
        let first = repo.commit("original").unwrap().hash;
        let tree = repo.load_commit(&first).unwrap().manifest;
        let mut edit = Edit::source(tree, file.into(), a.len() as u64);
        edit.transform = Transform::Add { delta: 20, period: 1, active: 1 };
        edit.patches
            .push(Patch { at: (WINDOW - 3) as u64, remove: 10, data: vec![35; 10] });
        let (next, entry) = repo.commit_edit(first, "grade", edit, "grade").unwrap();
        let before = path.metadata().unwrap().ino();
        for (from, to, expected) in [(first, next.hash, &b), (next.hash, first, &a)] {
            let (written, _) = repo.restore_streaming(file, from, to).unwrap();
            assert_eq!(written, n);
            assert_eq!(path.metadata().unwrap().ino(), before);
            assert!(fs::read(&path).unwrap() == *expected);
        }
        let object = entry.chunks[0].hash.to_hex();
        let object = repo
            .dits_dir()
            .join("objects/chunks")
            .join(&object[..2])
            .join(&object[2..]);
        fs::write(object, b"broken").unwrap();
        assert!(repo.restore_streaming(file, first, next.hash).is_err());
        assert!(fs::read(&path).unwrap() == a);
        assert!(repo.lock().is_ok());
    }

    #[test]
    fn interruption_at_arbitrary_offsets_is_recoverable_and_unrelated_edits_survive() {
        let (_temp, repo, update, path, a, b) = setup();
        for n in [0, 7, 1234, 266600, a.len()] {
            let journal = Undo::persist(repo.state_dir(), &update.encode()).unwrap();
            let mut partial = a.clone();
            partial[..n].copy_from_slice(&b[..n]);
            fs::write(&path, &partial).unwrap();
            assert!(repo.lock().is_err());
            if n == 1234 {
                partial[222111] = 37;
                fs::write(&path, &partial).unwrap();
                assert!(repo.recover_updates().is_err());
                assert!(fs::read(&path).unwrap() == partial && journal.exists());
                partial[222111] = a[222111];
                fs::write(&path, &partial).unwrap();
            }
            assert_eq!(repo.recover_updates().unwrap(), ["footage.raw"]);
            assert!(fs::read(&path).unwrap() == a);
            assert!(!journal.exists() && repo.recover_updates().unwrap().is_empty());
        }
    }
}
