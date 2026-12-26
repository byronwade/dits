//! Local object store for the .dits directory.
//!
//! ## Hybrid Storage Architecture (Phase 3.6)
//!
//! The storage layer now supports two engines:
//! - **GitTextEngine**: libgit2 for text files (line diff, merge, blame)
//! - **ObjectStore**: Dits CDC for binary/media files (chunking, dedup)
//!
//! Files are routed to the appropriate engine based on `StorageStrategy`.

mod atomic;
mod bisect;
mod capture;
mod clean;
mod combine;
mod delta;
mod extents;
mod field_index;
mod footprint;
mod git_engine;
mod ingest;
mod inplace;
mod linked;
pub mod locks;
mod long_cuts;
mod materialize;
pub mod movie;
mod mp4_layout;
mod objects;
mod operation;
mod peer;
mod range_index;
mod reachability;
mod reader;
mod receive;
mod recipe;
pub mod reflog;
mod refs;
pub mod remote;
pub mod remote_server;
mod repo_lock;
pub mod repository;
mod residual;
mod restore;
mod revision;
mod sparse;
mod stash;
mod stat_cache;
mod status;
pub mod sync;
mod tree_merge;
mod worktree;

pub use atomic::is_temporary_name;
pub(crate) use atomic::replace_file;
pub use bisect::BisectStatus;
pub use capture::{Capture, Sequence};
pub use clean::{CleanOptions, CleanResult};
pub use combine::{Combine, Combined};
pub use field_index::FieldReader;
// Phase 3.6: Git text engine for hybrid storage
#[allow(unused_imports)]
pub use git_engine::{
    BlameLine, BlameResult, DiffHunk, DiffLine, DiffLineType, DiffResult, DiffStats,
    GitEngineError, GitResult, GitStoreStats, GitTextEngine, MergeResult,
};
pub use ingest::roundtrip_mp4;
pub use linked::WorkingTree;
pub use peer::Peer;
pub use receive::{ReceiveMode, SyncReport};
pub use stat_cache::hash_file;
pub(crate) use stat_cache::Fingerprint;
#[allow(unused_imports)]
pub use {
    locks::{Lock, LockError, LockStore},
    materialize::{ContentSink, VerifyOnly},
    objects::{ObjectError, ObjectStore, ObjectType},
    operation::{Applied, Operation, OperationKind, Outcome, Side},
    reachability::Reachable,
    reader::{ContentMap, EntryReader},
    reflog::{Reflog, ReflogEntry},
    refs::{validate_new_ref_name, validate_ref_name, HeadRef, RefStore},
    remote::{Remote, RemoteError, RemoteStore, RemoteType},
    repo_lock::RepoLock,
    repository::{
        AddFailure, AddResult, CheckoutResult, FileDedupStats, FileStats, RepoDedupStats,
        RepoError, RepoStats, Repository, Status,
    },
    restore::{ResetMode, RestoreRequest, RestoreResult},
    revision::History,
    stash::{StashEntry, StashList, StashedTrees},
    tree_merge::{ConflictKind, MergeLabels, TreeConflict, TreeMerge},
    worktree::{OverwriteConflict, OverwritePolicy, OverwriteReason, PathState},
};
