//! FUSE filesystem implementation for Dits.
//!
//! This module provides a read-only FUSE filesystem that exposes
//! a repository commit as a virtual directory structure.

use std::{
    collections::{HashMap, VecDeque},
    ffi::OsStr,
    path::Path,
    sync::Arc,
    time::Duration,
};

use fuser::{
    FileAttr, FileType, Filesystem, ReplyAttr, ReplyData, ReplyDirectory, ReplyEntry, Request,
};
use libc::{EISDIR, ENOENT, ENOTDIR};

use super::{
    cache::CacheConfig,
    entry::{VfsEntry, VfsEntryType, VfsTree},
};
use crate::{
    core::{FileMode, Manifest, ManifestEntry},
    store::{ContentMap, Repository},
};

/// TTL for cached attributes.
const TTL: Duration = Duration::from_secs(60);

/// Convert VfsEntry to FUSE FileAttr.
fn entry_to_attr(entry: &VfsEntry) -> FileAttr {
    let kind = match entry.entry_type {
        VfsEntryType::File => FileType::RegularFile,
        VfsEntryType::Directory => FileType::Directory,
        VfsEntryType::Symlink { .. } => FileType::Symlink,
    };

    let nlink = if entry.is_dir() {
        2 + entry.children.len() as u32
    } else {
        1
    };

    FileAttr {
        ino: entry.inode,
        size: entry.size,
        blocks: entry.size.div_ceil(512),
        atime: entry.atime,
        mtime: entry.mtime,
        ctime: entry.ctime,
        crtime: entry.ctime,
        kind,
        perm: (entry.mode & 0o555) as u16,
        nlink,
        uid: unsafe { libc::getuid() },
        gid: unsafe { libc::getgid() },
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

const PAGE: u64 = 1 << 20;

/// All media, including MP4, text and recipes, use the canonical content
/// map. Keep one resolved map and a bounded FIFO of verified logical pages.
/// Nothing in this cache is persisted or supplied by an untrusted disk cache.
pub struct DitsFS {
    tree:       VfsTree,
    repository: Arc<Repository>,
    files:      HashMap<u64, ManifestEntry>,
    current:    Option<(u64, ContentMap)>,
    pages:      HashMap<(u64, u64), Vec<u8>>,
    order:      VecDeque<(u64, u64)>,
    capacity:   u64,
}

impl DitsFS {
    pub fn new(
        manifest: &Manifest,
        repository: Arc<Repository>,
        cache: CacheConfig,
    ) -> std::io::Result<Self> {
        if manifest.file_used_as_directory().is_some() {
            return Err(std::io::Error::other("conflicting file and directory names"));
        }
        let mut tree = VfsTree::from_manifest(manifest);
        let mut files = HashMap::new();
        for (name, file) in manifest.iter() {
            crate::util::validate_repo_relative_path(name).map_err(std::io::Error::other)?;
            if crate::util::metadata_component(name).is_some() || name != &file.path {
                return Err(std::io::Error::other("unsafe manifest path"));
            }
            let inode = tree
                .lookup(Path::new(name))
                .ok_or_else(|| std::io::Error::other("missing manifest path"))?
                .inode;
            if let Some(entry) = tree.get_mut(inode) {
                entry.mode = if file.mode == FileMode::Executable {
                    0o555
                } else {
                    0o444
                };
                // Addressing is exclusively through the canonical reader.
                entry.chunks = Vec::new();
                entry.mp4_metadata = None;
            }
            files.insert(inode, file.clone());
        }
        Ok(Self {
            tree,
            repository,
            files,
            current: None,
            pages: HashMap::new(),
            order: VecDeque::new(),
            capacity: cache.l1_max_bytes / PAGE,
        })
    }

    fn read_file(&mut self, ino: u64, mut offset: u64, size: u32) -> Option<Vec<u8>> {
        let entry = self.files.get(&ino)?;
        let length = entry.size.saturating_sub(offset).min(u64::from(size));
        if length > 32 << 20 {
            return None;
        }
        if length == 0 {
            return Some(Vec::new());
        }
        if self.current.as_ref().is_none_or(|(last, _)| *last != ino) {
            self.current = Some((ino, self.repository.content_map(entry).ok()?));
        }
        let map = &self.current.as_ref()?.1;
        let mut result = vec![0; length as usize];
        let objects = self.repository.objects();
        if self.capacity == 0 {
            let n = map.read_at(objects, offset, &mut result).ok()?;
            return (n == result.len()).then_some(result);
        }
        let mut position = 0;
        while position < result.len() {
            let start = offset / PAGE * PAGE;
            let key = (ino, start);
            if !self.pages.contains_key(&key) {
                let n = (entry.size - start).min(PAGE) as usize;
                let mut page = vec![0; n];
                if map.read_at(objects, start, &mut page).ok()? != n {
                    return None;
                }
                if self.order.len() as u64 >= self.capacity {
                    let oldest = self.order.pop_front()?;
                    self.pages.remove(&oldest);
                }
                self.pages.insert(key, page);
                self.order.push_back(key);
            }
            let page = self.pages.get(&key)?;
            let first = (offset - start) as usize;
            let count = (page.len() - first).min(result.len() - position);
            result[position..position + count].copy_from_slice(&page[first..first + count]);
            position += count;
            offset += count as u64;
        }
        Some(result)
    }
}

impl Filesystem for DitsFS {
    /// Look up a directory entry by name.
    fn lookup(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let name_str = name.to_string_lossy();

        if let Some(entry) = self.tree.lookup_child(parent, &name_str) {
            let attr = entry_to_attr(entry);
            reply.entry(&TTL, &attr, 0);
        } else {
            reply.error(ENOENT);
        }
    }

    /// Get file attributes.
    fn getattr(&mut self, _req: &Request, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        if let Some(entry) = self.tree.get(ino) {
            let attr = entry_to_attr(entry);
            reply.attr(&TTL, &attr);
        } else {
            reply.error(ENOENT);
        }
    }

    /// Read directory contents.
    fn readdir(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        if let Some(entries) = self.tree.readdir(ino) {
            for (i, (name, inode, entry_type)) in entries.iter().enumerate().skip(offset as usize) {
                let file_type = match entry_type {
                    VfsEntryType::File => FileType::RegularFile,
                    VfsEntryType::Directory => FileType::Directory,
                    VfsEntryType::Symlink { .. } => FileType::Symlink,
                };

                // Reply buffer is full
                if reply.add(*inode, (i + 1) as i64, file_type, name) {
                    break;
                }
            }
            reply.ok();
        } else {
            reply.error(ENOTDIR);
        }
    }

    /// Read file data.
    fn read(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        if let Some(entry) = self.tree.get(ino) {
            if !entry.is_file() {
                reply.error(EISDIR);
                return;
            }

            if offset < 0 {
                reply.error(libc::EINVAL);
                return;
            }
            let data = self.read_file(ino, offset as u64, size);
            if let Some(data) = data {
                reply.data(&data);
            } else {
                reply.error(libc::EIO);
            }
        } else {
            reply.error(ENOENT);
        }
    }

    /// Open a file (no-op for read-only fs).
    fn open(&mut self, _req: &Request, ino: u64, _flags: i32, reply: fuser::ReplyOpen) {
        if let Some(entry) = self.tree.get(ino) {
            if entry.is_file() {
                if _flags & libc::O_ACCMODE != libc::O_RDONLY {
                    reply.error(libc::EROFS);
                    return;
                }
                // An immutable commit is safe for kernel caching and mmap.
                reply.opened(0, 0);
            } else {
                reply.error(EISDIR);
            }
        } else {
            reply.error(ENOENT);
        }
    }

    /// Open a directory (no-op for read-only fs).
    fn opendir(&mut self, _req: &Request, ino: u64, _flags: i32, reply: fuser::ReplyOpen) {
        if let Some(entry) = self.tree.get(ino) {
            if entry.is_dir() {
                reply.opened(0, 0);
            } else {
                reply.error(ENOTDIR);
            }
        } else {
            reply.error(ENOENT);
        }
    }

    /// Get filesystem statistics.
    fn statfs(&mut self, _req: &Request, _ino: u64, reply: fuser::ReplyStatfs) {
        reply.statfs(
            0,                      // blocks
            0,                      // bfree
            0,                      // bavail
            self.tree.len() as u64, // files
            0,                      // ffree
            4096,                   // bsize
            255,                    // namelen
            4096,                   // frsize
        );
    }
}

/// Mount a Dits repository as a FUSE filesystem.
///
/// This function blocks until the filesystem is unmounted.
pub fn mount(
    manifest: &Manifest,
    repository: Arc<Repository>,
    mount_point: &Path,
    cache_config: CacheConfig,
) -> Result<(), super::VfsError> {
    // Ensure mount point exists
    if !mount_point.exists() {
        std::fs::create_dir_all(mount_point)
            .map_err(|e| super::VfsError::Mount(format!("Failed to create mount point: {}", e)))?;
    }

    if !mount_point.symlink_metadata()?.is_dir()
        || mount_point.read_dir()?.next().is_some()
        || mount_point
            .canonicalize()?
            .starts_with(repository.dits_dir())
    {
        return Err(super::VfsError::Mount(
            "use an empty, real directory outside repository metadata".into(),
        ));
    }
    let fs = DitsFS::new(manifest, repository, cache_config)
        .map_err(|e| super::VfsError::Mount(format!("Failed to create filesystem: {}", e)))?;

    // Mount options
    let options = vec![
        fuser::MountOption::RO, // Read-only
        fuser::MountOption::FSName("dits".to_string()),
        fuser::MountOption::NoDev,
        fuser::MountOption::NoSuid,
        fuser::MountOption::NoExec,
    ];

    println!("Mounting Dits filesystem at {}", mount_point.display());
    println!("  Files: {}", fs.tree.len());
    println!("  Press Ctrl+C to unmount");

    // Mount (blocks until unmounted)
    fuser::mount2(fs, mount_point, &options)
        .map_err(|e| super::VfsError::Mount(format!("FUSE mount failed: {}", e)))?;

    Ok(())
}

/// Unmount a FUSE filesystem.
pub fn unmount(mount_point: &Path) -> Result<(), super::VfsError> {
    // On macOS, use diskutil
    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("diskutil")
            .args(["unmount", "force"])
            .arg(mount_point)
            .output()
            .map_err(|e| super::VfsError::Mount(format!("Failed to run diskutil: {}", e)))?;

        if !output.status.success() {
            // Try umount as fallback
            let output = std::process::Command::new("umount")
                .arg(mount_point)
                .output()
                .map_err(|e| super::VfsError::Mount(format!("Failed to run umount: {}", e)))?;

            if !output.status.success() {
                return Err(super::VfsError::Mount(format!(
                    "Failed to unmount: {}",
                    String::from_utf8_lossy(&output.stderr)
                )));
            }
        }
    }

    // On Linux, use fusermount
    #[cfg(target_os = "linux")]
    {
        let do_unmount = |binary: &str| {
            std::process::Command::new(binary)
                .args(["-u", "--"])
                .arg(mount_point)
                .output()
        };
        let output = do_unmount("fusermount3")
            .or_else(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    do_unmount("fusermount")
                } else {
                    Err(e)
                }
            })
            .map_err(|e| super::VfsError::Mount(format!("Failed to run fusermount: {e}")))?;

        if !output.status.success() {
            return Err(super::VfsError::Mount(format!(
                "Failed to unmount: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::core::{Chunk, ChunkRef, Hash, ManifestEntry};

    fn create_test_manifest() -> (Manifest, Repository, tempfile::TempDir) {
        let temp = tempdir().unwrap();
        let store = Repository::init(temp.path()).unwrap();

        // Create some test chunks
        let chunk1_data = vec![0u8; 1000];
        let chunk1 = Chunk::new(chunk1_data);
        store.objects().store_chunk(&chunk1).unwrap();

        let chunk2_data = vec![1u8; 500];
        let chunk2 = Chunk::new(chunk2_data);
        store.objects().store_chunk(&chunk2).unwrap();

        // Create manifest
        let mut manifest = Manifest::new();
        manifest.add(ManifestEntry::new(
            "test.txt".to_string(),
            1500,
            Hash::ZERO,
            vec![ChunkRef::new(chunk1.hash, 0, 1000), ChunkRef::new(chunk2.hash, 1000, 500)],
        ));
        manifest.add(ManifestEntry::new(
            "dir/nested.txt".to_string(),
            1000,
            Hash::ZERO,
            vec![ChunkRef::new(chunk1.hash, 0, 1000)],
        ));

        (manifest, store, temp)
    }

    #[test]
    fn test_ditsfs_creation() {
        let (manifest, store, _temp) = create_test_manifest();
        let config = CacheConfig::default();

        let fs = DitsFS::new(&manifest, Arc::new(store), config).unwrap();
        assert_eq!(fs.tree.len(), 4); // root + dir + 2 files
    }

    #[test]
    fn virtual_files_expose_the_same_graded_ranges_and_git_text_as_cat() {
        use dits_core::recipe::{Edit, Transform};
        let temp = tempdir().unwrap();
        let repo = Repository::init(temp.path()).unwrap();
        std::fs::write(temp.path().join("take.raw"), [49u8; 96]).unwrap();
        std::fs::write(temp.path().join("notes.txt"), "notes").unwrap();
        repo.add(".").unwrap();
        let parent = repo.commit("master").unwrap();
        let mut edit = Edit::source(parent.manifest, "take.raw".into(), 96);
        edit.repeat = 30_000;
        edit.transform = Transform::Add { delta: 11, period: 4, active: 3 };
        let (commit, _) = repo
            .commit_edit(parent.hash, "graded", edit, "grade")
            .unwrap();
        let tree = repo.manifest_of(&commit.hash).unwrap();
        let repo = Arc::new(repo);
        for capacity in [0, PAGE, 2 * PAGE] {
            let mut fs = DitsFS::new(
                &tree,
                repo.clone(),
                CacheConfig { l1_max_bytes: capacity, ..CacheConfig::default() },
            )
            .unwrap();
            let take = fs.tree.lookup(Path::new("take.raw")).unwrap().inode;
            let text = fs.tree.lookup(Path::new("notes.txt")).unwrap().inode;
            for offset in [PAGE - 4, 0, 2 * PAGE, 2_880_000 - 8] {
                assert_eq!(
                    fs.read_file(take, offset, 8).unwrap(),
                    [60, 60, 60, 49, 60, 60, 60, 49]
                );
                assert_eq!(fs.read_file(text, 1, 100).unwrap(), b"otes");
            }
            assert!(fs.pages.len() <= fs.capacity as usize);
            assert_eq!(fs.read_file(take, u64::MAX, 1).unwrap(), b"");
        }
    }

    #[test]
    fn test_tree_structure() {
        let (manifest, _store, _temp) = create_test_manifest();
        let tree = VfsTree::from_manifest(&manifest);

        // Check root
        let root = tree.get(1).unwrap();
        assert!(root.is_dir());
        assert_eq!(root.children.len(), 2); // test.txt and dir/

        // Check file
        let file = tree.lookup(Path::new("test.txt")).unwrap();
        assert!(file.is_file());
        assert_eq!(file.size, 1500);

        // Check nested
        let nested = tree.lookup(Path::new("dir/nested.txt")).unwrap();
        assert!(nested.is_file());
        assert_eq!(nested.size, 1000);
    }
}
