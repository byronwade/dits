//! Read-only Unix views over the repository range reader. The optional
//! mount caches logical pages in memory. The separate chunk cache is
//! available to library callers and is not required for mounting.

mod cache;
mod entry;

#[cfg(feature = "fuser")]
mod fuse;

#[cfg(feature = "fuser")]
pub use fuse::{mount, unmount};
#[allow(unused_imports)]
pub use {
    cache::{CacheConfig, ChunkCache},
    entry::{VfsEntry, VfsEntryType, VfsTree},
};

/// Errors from VFS operations.
#[derive(Debug, thiserror::Error)]
pub enum VfsError {
    #[error("Entry not found: {0}")]
    NotFound(String),

    #[error("Not a directory: {0}")]
    NotADirectory(String),

    #[error("Not a file: {0}")]
    NotAFile(String),

    #[error("Chunk not found: {0}")]
    ChunkNotFound(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Cache error: {0}")]
    Cache(String),

    #[error("Mount error: {0}")]
    Mount(String),
}
