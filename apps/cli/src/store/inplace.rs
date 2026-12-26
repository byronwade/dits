//! Crash-recoverable same-inode updates for small, equal-length edits.
//!
//! The repository lock serializes Dits writers. The file lock cooperates with
//! other applications. Readers not participating in that lock may see writes
//! in progress. Never update a hard link, special file, or symlink this way.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use super::{recipe::invalid, RepoError, Repository};
use crate::core::{Hash, ManifestEntry};

const DIRECTORY: &str = "updates";

fn pending(state: &Path) -> Result<Vec<PathBuf>, RepoError> {
    let location = state.join(DIRECTORY);
    match fs::symlink_metadata(&location) {
        Ok(m) if !m.is_dir() => return Err(invalid("invalid update journal directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e.into()),
        _ => {},
    }
    let mut found = Vec::new();
    for item in fs::read_dir(&location)? {
        let path = item?.path();
        if path.extension().is_some_and(|ext| ext == "undo") {
            found.push(path);
        }
    }
    found.sort();
    Ok(found)
}

impl Repository {
    pub(super) fn check_updates(&self) -> Result<(), RepoError> {
        if !pending(self.state_dir())?.is_empty() {
            return Err(invalid(
                "an interrupted in-place update needs recovery. Run 'dits recover' in this \
                 working tree",
            ));
        }
        Ok(())
    }

    /// Roll back any unfinished byte writes under this working tree. This
    /// deliberately bypasses the normal pending-journal check, under lock.
    pub fn recover_updates(&self) -> Result<Vec<String>, RepoError> {
        let _lock = self.recovery_lock()?;
        let mut recovered = Vec::new();
        for path in pending(self.state_dir())? {
            recovered.push(self.recover_one(&path)?);
        }
        Ok(recovered)
    }

    /// Strict single-path restore. If a small update is not possible, fail
    /// without silently writing a second full copy.
    pub fn restore_in_place(&self, path: &str, source: Option<Hash>) -> Result<u64, RepoError> {
        let _guard = self.lock()?;
        let entry = match source {
            Some(commit) => self.manifest_of(&commit)?.remove(path),
            None => self
                .load_index()?
                .get(path)
                .filter(|e| e.status != crate::core::FileStatus::Deleted)
                .map(|e| e.to_manifest_entry()),
        }
        .ok_or_else(|| RepoError::FileNotFound(path.to_string()))?;
        self.patch_file(path, &entry, None)?.ok_or_else(|| {
            invalid(
                "in-place restore requires a single-link regular file, equal length and mode, and \
                 a small change. No replacement was made",
            )
        })
    }

    #[cfg(not(target_os = "linux"))]
    pub fn sparse_edit(
        &self,
        _: Hash,
        _: &str,
    ) -> Result<(dits_core::recipe::Edit, u64), RepoError> {
        Err(invalid("indexed sparse scans require Linux SEEK_DATA and SEEK_HOLE"))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn restore_with_basis(&self, _: &str, _: Hash, _: Hash) -> Result<u64, RepoError> {
        Err(invalid("indexed in-place updates require Linux SEEK_DATA and SEEK_HOLE"))
    }

    #[cfg(not(unix))]
    pub fn restore_streaming(&self, _: &str, _: Hash, _: Hash) -> Result<(u64, u64), RepoError> {
        Err(invalid("streaming in-place restore requires a Unix filesystem"))
    }

    #[cfg(not(unix))]
    pub(super) fn patch_file(
        &self,
        _: &str,
        _: &ManifestEntry,
        _: Option<Hash>,
    ) -> Result<Option<u64>, RepoError> {
        Ok(None)
    }

    #[cfg(not(unix))]
    fn recover_one(&self, _: &Path) -> Result<String, RepoError> {
        Err(invalid("this working tree requires in-place recovery on a Unix filesystem"))
    }
}

#[cfg(unix)]
mod native {
    #[cfg(target_os = "linux")]
    mod sparse;
    mod stream;

    use std::{
        fs::{File, Metadata, OpenOptions, TryLockError},
        io::{Read, Seek, SeekFrom, Write},
        os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    };

    use super::*;
    use crate::{
        core::{FileMode, Hasher},
        store::{recipe::WINDOW, stat_cache::Fingerprint, worktree::is_executable},
        util::{metadata_component, validate_repo_relative_path},
    };

    const MAX_CHANGED: usize = 8 << 20;
    const MAX_RUNS: usize = 65536;
    const MAX_FILE: u64 = 18 << 20;
    const MAX_PATH: usize = 4096;
    const MAGIC: &[u8; 8] = b"DITSUND\x01";

    #[derive(Debug)]
    struct Run {
        offset: u64,
        old:    Vec<u8>,
        new:    Vec<u8>,
    }

    /// Append maximal unequal runs, joining changes across read boundaries.
    /// A budget failure discards the entire plan before any working writes.
    fn differences(
        runs: &mut Vec<Run>,
        changed: &mut u64,
        budget: u64,
        offset: u64,
        old: &[u8],
        new: &[u8],
    ) -> bool {
        if old.len() != new.len() {
            return false;
        }
        if old != new {
            let mut i = 0;
            while i < old.len() {
                if old[i] == new[i] {
                    i += 1;
                    continue;
                }
                let start = i;
                while i < old.len() && old[i] != new[i] {
                    i += 1;
                }
                *changed += (i - start) as u64;
                if *changed > budget {
                    return false;
                }
                let at = offset + start as u64;
                if let Some(run) = runs
                    .last_mut()
                    .filter(|r| r.offset + r.old.len() as u64 == at)
                {
                    run.old.extend(&old[start..i]);
                    run.new.extend(&new[start..i]);
                } else {
                    if runs.len() >= MAX_RUNS {
                        return false;
                    }
                    runs.push(Run {
                        offset: at,
                        old:    old[start..i].to_vec(),
                        new:    new[start..i].to_vec(),
                    });
                }
            }
        }
        true
    }

    #[derive(Debug)]
    struct Undo {
        path:   String,
        device: u64,
        inode:  u64,
        size:   u64,
        before: Hash,
        after:  Hash,
        runs:   Vec<Run>,
    }

    fn regular(m: &Metadata) -> bool {
        m.is_file() && m.nlink() == 1 && !m.permissions().readonly() && m.mode() & 0o7000 == 0
    }

    fn validate_path(path: &str) -> Result<(), RepoError> {
        validate_repo_relative_path(path).map_err(invalid)?;
        if metadata_component(path).is_some() || path.len() > MAX_PATH {
            return Err(invalid("invalid in-place path"));
        }
        Ok(())
    }

    fn open_locked(path: &Path) -> Result<Option<File>, RepoError> {
        let f = match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        match f.try_lock() {
            Ok(()) => Ok(Some(f)),
            Err(TryLockError::WouldBlock) => {
                Err(invalid("working file is locked by another writer"))
            },
            Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Unsupported => Ok(None),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }

    fn exact<const N: usize>(data: &mut &[u8]) -> Result<[u8; N], RepoError> {
        let mut dst = [0; N];
        data.read_exact(&mut dst)?;
        Ok(dst)
    }

    fn remove_journal(path: &Path) -> Result<(), RepoError> {
        fs::remove_file(path)?;
        File::open(
            path.parent()
                .ok_or_else(|| invalid("missing journal directory"))?,
        )?
        .sync_all()?;
        Ok(())
    }

    impl Undo {
        fn header(&self, magic: &[u8; 8]) -> Vec<u8> {
            let mut data = magic.to_vec();
            data.extend((self.path.len() as u16).to_le_bytes());
            data.extend(self.path.as_bytes());
            for n in [self.device, self.inode, self.size] {
                data.extend(n.to_le_bytes());
            }
            data.extend(self.before.as_bytes());
            data.extend(self.after.as_bytes());
            data
        }

        fn encode(&self) -> Vec<u8> {
            let mut data = self.header(MAGIC);
            data.extend((self.runs.len() as u32).to_le_bytes());
            for run in &self.runs {
                data.extend(run.offset.to_le_bytes());
                data.extend((run.old.len() as u32).to_le_bytes());
                data.extend(&run.old);
                data.extend(&run.new);
            }
            data
        }

        fn read_header(data: &mut &[u8]) -> Result<Self, RepoError> {
            let len = u16::from_le_bytes(exact(data)?) as usize;
            let (path, rest) = data
                .split_at_checked(len)
                .ok_or_else(|| invalid("truncated journal path"))?;
            let path = std::str::from_utf8(path)
                .map_err(|_| invalid("invalid journal path"))?
                .to_owned();
            validate_path(&path)?;
            *data = rest;
            let device = u64::from_le_bytes(exact(data)?);
            let inode = u64::from_le_bytes(exact(data)?);
            let size = u64::from_le_bytes(exact(data)?);
            let before = Hash::from_bytes(exact(data)?);
            let after = Hash::from_bytes(exact(data)?);
            Ok(Self { path, device, inode, size, before, after, runs: Vec::new() })
        }

        fn decode(bytes: &[u8]) -> Result<Self, RepoError> {
            let mut data = bytes
                .strip_prefix(MAGIC)
                .ok_or_else(|| invalid("unknown update journal version"))?;
            let header = Self::read_header(&mut data)?;
            let size = header.size;
            let count = u32::from_le_bytes(exact(&mut data)?) as usize;
            if count == 0 || count > MAX_RUNS || count > data.len() / 14 {
                return Err(invalid("invalid journal range count"));
            }
            let mut runs = Vec::new();
            let mut remaining = MAX_CHANGED;
            let mut end = 0;
            for i in 0..count {
                let offset = u64::from_le_bytes(exact(&mut data)?);
                let n = u32::from_le_bytes(exact(&mut data)?) as usize;
                if n == 0 || n > remaining || offset < end || (i > 0 && offset == end) {
                    return Err(invalid("invalid journal range"));
                }
                end = offset
                    .checked_add(n as u64)
                    .filter(|e| *e <= size)
                    .ok_or_else(|| invalid("journal offset overflow"))?;
                remaining -= n;
                let (pair, rest) = data
                    .split_at_checked(2 * n)
                    .ok_or_else(|| invalid("truncated journal"))?;
                let (old, new) = pair.split_at(n);
                if old.iter().zip(new).any(|(a, b)| a == b) {
                    return Err(invalid("unchanged byte in journal"));
                }
                runs.push(Run { offset, old: old.to_vec(), new: new.to_vec() });
                data = rest;
            }
            if !data.is_empty() {
                return Err(invalid("trailing journal bytes"));
            }
            Ok(Self { runs, ..header })
        }

        fn publish(&self, state: &Path) -> Result<PathBuf, RepoError> {
            Self::persist(state, &self.encode())
        }

        fn persist(state: &Path, bytes: &[u8]) -> Result<PathBuf, RepoError> {
            let dir = state.join(DIRECTORY);
            if let Err(error) = fs::DirBuilder::new().mode(0o700).create(&dir) {
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error.into());
                }
            }
            if !fs::symlink_metadata(&dir)?.is_dir() {
                return Err(invalid("invalid journal directory"));
            }
            File::open(state)?.sync_all()?;
            let path = dir.join(format!("{}.undo", Hasher::hash(bytes)));
            let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
            temp.write_all(bytes)?;
            temp.as_file().sync_all()?;
            temp.persist_noclobber(&path).map_err(|e| e.error)?;
            File::open(dir)?.sync_all()?;
            Ok(path)
        }

        fn identify(&self, file: &File, full: &Path) -> Result<Fingerprint, RepoError> {
            let actual = file.metadata()?;
            let path = fs::symlink_metadata(full)?;
            if !regular(&actual)
                || !regular(&path)
                || actual.dev() != self.device
                || actual.ino() != self.inode
                || actual.len() != self.size
                || Fingerprint::of(&actual) != Fingerprint::of(&path)
            {
                return Err(invalid(format!(
                    "'{}' changed identity or size during the update",
                    self.path
                )));
            }
            Ok(Fingerprint::of(&actual))
        }

        /// Validate the entire hypothetical preimage and all touched bytes
        /// before rollback. Never erase an unrelated edit made after a crash.
        fn preflight_undo(&self, file: &mut File, full: &Path) -> Result<(), RepoError> {
            let stamp = self.identify(file, full)?;
            let mut input = crate::store::extents::Extents::new(file)?;
            let mut hash = Hasher::new();
            let mut after = Hasher::new();
            let mut buf = vec![0; self.size.min(WINDOW as u64) as usize];
            let mut position = 0;
            for run in &self.runs {
                while position < run.offset {
                    let n = (run.offset - position).min(buf.len() as u64) as usize;
                    input.read_exact(&mut buf[..n])?;
                    hash.update(&buf[..n]);
                    after.update(&buf[..n]);
                    position += n as u64;
                }
                let mut current = vec![0; run.old.len()];
                input.read_exact(&mut current)?;
                for ((b, old), new) in current.iter().zip(&run.old).zip(&run.new) {
                    if b != old && b != new {
                        return Err(invalid("a changed range has been edited since interruption"));
                    }
                }
                hash.update(&run.old);
                after.update(&run.new);
                position += current.len() as u64;
            }
            while position < self.size {
                let n = (self.size - position).min(buf.len() as u64) as usize;
                input.read_exact(&mut buf[..n])?;
                hash.update(&buf[..n]);
                after.update(&buf[..n]);
                position += n as u64;
            }
            if self.identify(file, full)? != stamp
                || hash.finalize() != self.before
                || after.finalize() != self.after
            {
                return Err(invalid(
                    "working file or undo journal has changed. Refusing to overwrite it",
                ));
            }
            Ok(())
        }

        fn write_runs(&self, file: &mut File, full: &Path, undo: bool) -> Result<(), RepoError> {
            self.identify(file, full)?;
            for run in &self.runs {
                file.seek(SeekFrom::Start(run.offset))?;
                if !undo {
                    let mut observed = vec![0; run.old.len()];
                    file.read_exact(&mut observed)?;
                    if observed != run.old {
                        return Err(invalid("working file was edited while applying changes"));
                    }
                    file.seek(SeekFrom::Start(run.offset))?;
                }
                file.write_all(if undo { &run.old } else { &run.new })?;
            }
            file.sync_all()?;
            Ok(())
        }

        fn write(&self, file: &mut File, full: &Path, undo: bool) -> Result<(), RepoError> {
            self.write_runs(file, full, undo)?;
            self.verify_after_write(file, full, undo)
        }

        fn verify_after_write(
            &self,
            file: &mut File,
            full: &Path,
            undo: bool,
        ) -> Result<(), RepoError> {
            let stamp = self.identify(file, full)?;
            let mut input = crate::store::extents::Extents::new(file)?;
            let mut buf = vec![0; self.size.min(WINDOW as u64) as usize];
            let mut hash = Hasher::new();
            let mut remaining = self.size;
            while remaining > 0 {
                let n = remaining.min(buf.len() as u64) as usize;
                input.read_exact(&mut buf[..n])?;
                hash.update(&buf[..n]);
                remaining -= n as u64;
            }
            let expected = if undo { self.before } else { self.after };
            if self.identify(file, full)? != stamp || hash.finalize() != expected {
                return Err(invalid("in-place file failed verification"));
            }
            Ok(())
        }

        fn rollback(&self, file: &mut File, full: &Path, journal: &Path) -> Result<(), RepoError> {
            self.preflight_undo(file, full)?;
            self.write(file, full, true)?;
            remove_journal(journal)
        }
    }

    impl Repository {
        pub(super) fn recover_one(&self, path: &Path) -> Result<String, RepoError> {
            let info = fs::symlink_metadata(path)?;
            if !info.is_file() || info.len() > MAX_FILE {
                return Err(invalid("invalid update journal"));
            }
            let mut bytes = Vec::new();
            File::open(path)?
                .take(MAX_FILE + 1)
                .read_to_end(&mut bytes)?;
            let name = format!("{}.undo", Hasher::hash(&bytes));
            if bytes.len() as u64 > MAX_FILE || path.file_name() != Some(name.as_ref()) {
                return Err(invalid("update journal failed its checksum"));
            }
            if bytes.starts_with(stream::VERSION) {
                return stream::recover(self, path, &bytes);
            }
            let update = Undo::decode(&bytes)?;
            let full = self.resolve_worktree_path(&update.path)?;
            if !regular(&fs::symlink_metadata(&full)?) {
                return Err(invalid("cannot recover a non-regular or linked file"));
            }
            let mut file =
                open_locked(&full)?.ok_or_else(|| invalid("cannot lock file for rollback"))?;
            update.rollback(&mut file, &full, path)?;
            Ok(update.path)
        }

        /// Return None only before writing anything. A caller may then use
        /// the verified sibling-file publication strategy.
        pub(in crate::store) fn patch_file(
            &self,
            path: &str,
            entry: &ManifestEntry,
            expected: Option<Hash>,
        ) -> Result<Option<u64>, RepoError> {
            validate_path(path)?;
            let full = self.resolve_worktree_path(path)?;
            let metadata = fs::symlink_metadata(&full)?;
            if !regular(&metadata)
                || metadata.len() != entry.size
                || is_executable(&metadata) != (entry.mode == FileMode::Executable)
            {
                return Ok(None);
            }
            let stamp = Fingerprint::of(&metadata);
            let Some(mut file) = open_locked(&full)? else {
                return Ok(None);
            };
            let mut update = Undo {
                path:   path.into(),
                device: metadata.dev(),
                inode:  metadata.ino(),
                size:   entry.size,
                before: Hash::ZERO,
                after:  entry.content_hash,
                runs:   Vec::new(),
            };
            if update.identify(&file, &full)? != stamp {
                return Err(invalid("working file changed before comparison"));
            }
            let mut target = self.open_entry(entry)?;
            let mut input = crate::store::extents::Extents::new(&mut file)?;
            let mut before = Hasher::new();
            let mut old = vec![0; entry.size.min(WINDOW as u64) as usize];
            let mut new = vec![0; old.len()];
            let mut offset = 0;
            let mut changed = 0u64;
            let budget = (MAX_CHANGED as u64).min(entry.size / 4);
            while offset < entry.size {
                let n = (entry.size - offset).min(old.len() as u64) as usize;
                input.read_exact(&mut old[..n])?;
                target.read_exact(&mut new[..n])?;
                before.update(&old[..n]);
                if !differences(
                    &mut update.runs,
                    &mut changed,
                    budget,
                    offset,
                    &old[..n],
                    &new[..n],
                ) {
                    return Ok(None);
                }
                offset += n as u64;
            }
            target.verify_to_end()?;
            update.before = before.finalize();
            if expected.is_some_and(|v| v != update.before)
                || update.identify(&file, &full)? != stamp
            {
                return Err(invalid("working file changed during comparison"));
            }
            if changed == 0 {
                return Ok(Some(0));
            }
            let journal = update.publish(self.state_dir())?;
            if update.identify(&file, &full)? != stamp {
                remove_journal(&journal)?;
                return Err(invalid("working file changed before update"));
            }
            if let Err(error) = update.write(&mut file, &full, false) {
                if let Err(rollback) = update.rollback(&mut file, &full, &journal) {
                    return Err(invalid(format!(
                        "{error}. Rollback could not complete ({rollback}). Preserve the file and \
                         run 'dits recover'"
                    )));
                }
                return Err(error);
            }
            remove_journal(&journal)?;
            Ok(Some(changed))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn interruption() -> (tempfile::TempDir, Repository, Undo, PathBuf) {
            let temp = tempfile::tempdir().unwrap();
            let repo = Repository::init(temp.path()).unwrap();
            let file = temp.path().join("clip.raw");
            fs::write(&file, b"abcdefghijkl").unwrap();
            let m = fs::metadata(&file).unwrap();
            let update = Undo {
                path:   "clip.raw".to_string(),
                device: m.dev(),
                inode:  m.ino(),
                size:   m.len(),
                before: Hasher::hash(b"abcdefghijkl"),
                after:  Hasher::hash(b"aABCefghZ1kl"),
                runs:   vec![
                    Run { offset: 1, old: b"bcd".to_vec(), new: b"ABC".to_vec() },
                    Run { offset: 8, old: b"ij".to_vec(), new: b"Z1".to_vec() },
                ],
            };
            let journal = update.publish(repo.state_dir()).unwrap();
            fs::write(&file, b"aABdefghZ1kl").unwrap();
            (temp, repo, update, journal)
        }

        #[test]
        fn recovery_undoes_partial_and_complete_writes_and_is_repeatable() {
            for writing in [b"abcdefghijkl", b"aABdefghZ1kl", b"aABCefghZ1kl"] {
                let (temp, repo, update, journal) = interruption();
                let path = temp.path().join("clip.raw");
                fs::write(&path, writing).unwrap();
                assert!(repo.lock().is_err());
                let reopened = Repository::open_read_only(temp.path()).unwrap();
                assert_eq!(reopened.recover_updates().unwrap(), ["clip.raw"]);
                assert!(reopened.recover_updates().unwrap().is_empty());
                assert!(!journal.exists());
                assert_eq!(fs::read(&path).unwrap(), b"abcdefghijkl");
                assert_eq!(fs::metadata(&path).unwrap().ino(), update.inode);
                repo.lock().unwrap();
            }
        }

        #[test]
        fn recovery_never_overwrites_unrelated_edits_or_other_inodes() {
            for writing in [b"aABdefghZ1k?", b"a?BdefghZ1kl"] {
                let (temp, repo, _, journal) = interruption();
                let path = temp.path().join("clip.raw");
                fs::write(&path, writing).unwrap();
                assert!(repo.recover_updates().is_err());
                assert_eq!(fs::read(&path).unwrap(), writing);
                assert!(journal.is_file());
            }
            let (temp, repo, _, _) = interruption();
            let path = temp.path().join("clip.raw");
            fs::rename(&path, temp.path().join("moved")).unwrap();
            fs::write(&path, b"aABdefghZ1kl").unwrap();
            assert!(repo.recover_updates().is_err());
            assert_eq!(fs::read(&path).unwrap(), b"aABdefghZ1kl");
        }

        #[test]
        fn reject_damaged_unknown_or_escaping_journals() {
            let (temp, repo, mut update, journal) = interruption();
            let mut bytes = update.encode();
            for i in 0..bytes.len() {
                assert!(Undo::decode(&bytes[..i]).is_err());
            }
            assert_eq!(Undo::decode(&bytes).unwrap().encode(), bytes);
            bytes[7] = 9;
            assert!(Undo::decode(&bytes).is_err());
            bytes.push(4);
            fs::write(&journal, bytes).unwrap();
            assert!(repo.recover_updates().is_err());
            assert_eq!(fs::read(temp.path().join("clip.raw")).unwrap(), b"aABdefghZ1kl");
            for path in ["../clip.raw", ".dits/index", "x/.git/HEAD", "/tmp/clip.raw"] {
                update.path = path.into();
                assert!(Undo::decode(&update.encode()).is_err());
            }
        }
    }
}
