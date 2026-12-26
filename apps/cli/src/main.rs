#![allow(dead_code)]
//! Dits - Version control for video and large binary files.
//!
//! Architecture: Hybrid Universal Deduplication + File-Type Awareness
//!
//! Phases:
//! - Phase 1: Local chunking, deduplication, and commit/checkout
//! - Phase 2: Structure-aware MP4 parsing and offset patching
//! - Phase 3: GOP-aligned segmentation for partial re-encode deduplication
//! - Phase 4: Virtual filesystem (FUSE) for on-demand hydration

mod commands;
mod hooks;
mod telemetry;

// Compile the engine and storage implementation once in the canonical library
// crate. CLI-only dispatch, hooks, and telemetry remain in this binary crate;
// their existing `crate::<module>` paths resolve through these imports.
use std::sync::Arc;

use clap::{Parser, Subcommand};
#[cfg(feature = "fuser")]
pub(crate) use dits::vfs;
pub(crate) use dits::{config, core, facr, mp4, segment, store, stream, util};
use tokio::sync::Mutex;

#[derive(Parser)]
#[command(name = "dits")]
#[command(about = "Version control for video and large binary files")]
#[command(version)]
#[command(author)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize a new repository
    Init {
        /// Path to initialize (default: current directory)
        #[arg(default_value = ".")]
        path: String,
    },

    /// Record an exact, locally reproducible FFmpeg export receipt
    Derive(commands::delivery::DeriveArgs),
    /// Recreate a recorded export locally and verify its full byte identity
    Reproduce(commands::delivery::ReproduceArgs),
    /// Grade raw pixels, Y4M, BMP, PGM or PPM with constant or keyframed
    /// lighting
    Grade(commands::grade::GradeArgs),
    /// Shift luma in a progressive ProRes 422 MOV with a chosen byte budget
    DcShift(commands::dc_shift::DcShiftArgs),

    /// Prepare a new lossless, video-only MP4 for relight (FFmpeg and libx265)
    PrepareHevc(commands::prepare_hevc::PrepareArgs),

    /// Set brightness or color on an experimentally prepared HEVC MP4
    Relight(commands::relight::RelightArgs),
    /// Change output gain on an existing Ogg Opus stream without transcoding
    OpusGain(commands::opus_gain::OpusGainArgs),
    /// Scale PCM audio or 3D coordinates, or edit a repeated binary field
    Samples(commands::samples::SampleArgs),
    /// Mirror a photo or reverse complete PCM frames or fixed-width records
    Reverse(commands::reverse::ReverseArgs),
    /// Prepare a fresh coefficient-preserving JPEG for fixed-width shifts
    PrepareJpeg(commands::jpeg::PrepareJpegArgs),
    /// Shift luma in an existing or prepared baseline JPEG
    JpegShift(commands::jpeg::JpegShiftArgs),
    /// Scale JPEG or ProRes luma matrices for a header-only contrast effect
    MatrixScale(commands::matrix_scale::MatrixScaleArgs),
    /// Commit an RGB color table alongside an unchanged master
    Look(commands::look::LookArgs),
    /// Apply a recorded color table to raw pixels or decode a trusted source
    /// locally
    Render(commands::look::RenderArgs),
    /// Capture a known-length stream from stdin on a new branch
    Capture(commands::capture::CaptureArgs),

    /// Record an exact raw transform, trim, loop or byte splice on a new branch
    Edit(commands::media_edit::EditArgs),

    /// Compare two sibling edits and merge them only if both orders agree
    Combine(commands::combine::CombineArgs),

    /// Stream a recorded file or byte range without checking it out
    Cat(commands::media_edit::CatArgs),

    /// Serve one seekable file from a pinned revision on loopback
    View(commands::view::ViewArgs),

    /// Add files to the staging area
    Add {
        /// Files or directories to add
        #[arg(required = true)]
        files: Vec<String>,
    },

    /// Show repository status
    Status,

    /// Create a commit from staged changes
    Commit {
        /// Commit message (optional when finishing a merge, cherry-pick, or
        /// rebase)
        #[arg(short, long)]
        message: Option<String>,
    },

    /// Show commit history
    Log(commands::LogArgs),

    /// Checkout a commit or branch
    Checkout {
        /// Branch, tag, or commit
        target: String,
        /// What to restore
        #[arg(short, long, value_enum, default_value = "full")]
        mode:   commands::CheckoutMode,
        /// Discard local changes that are in the way
        #[arg(short, long)]
        force:  bool,
    },

    /// List, create, or delete branches
    Branch(commands::BranchArgs),

    /// Switch to a different branch
    Switch {
        /// Branch name to switch to
        branch: String,
        /// Create the branch first
        #[arg(short, long)]
        create: bool,
        /// Discard local changes that are in the way
        #[arg(short, long)]
        force:  bool,
    },

    /// Show changes between commits, working tree, etc.
    Diff(commands::DiffArgs),

    /// List, create, or delete tags
    Tag {
        /// Tag name to create or delete
        name:   Option<String>,
        /// Commit to tag (default: HEAD)
        #[arg(conflicts_with = "delete")]
        target: Option<String>,
        /// The same as TARGET
        #[arg(short, long, conflicts_with_all = ["target", "delete"], hide = true)]
        commit: Option<String>,
        /// Delete the tag
        #[arg(short, long)]
        delete: bool,
        /// Sort order for listing tags
        #[arg(long, value_enum, default_value = "name")]
        sort:   commands::TagSort,
    },

    /// Merge a branch into the current branch
    Merge {
        /// Branch, tag, or commit to merge into the current branch
        #[arg(conflicts_with = "Resume")]
        branch:  Option<String>,
        /// Merge commit message (used when a merge commit is created)
        #[arg(short, long, conflicts_with = "Resume")]
        message: Option<String>,
        #[command(flatten)]
        resume:  commands::Resume,
    },

    /// Show details of a commit
    Show {
        /// Commit to show (default: HEAD)
        #[arg(default_value = "HEAD")]
        object:      String,
        /// Show file statistics
        #[arg(long)]
        stat:        bool,
        /// Show only file names
        #[arg(long)]
        name_only:   bool,
        /// Show file names with change type
        #[arg(long)]
        name_status: bool,
        /// Don't show diff
        #[arg(long)]
        no_patch:    bool,
    },

    /// Show who changed what in a file
    Blame {
        /// File to blame along the first parent
        file:   String,
        /// Source branch, tag or revision
        #[arg(short, long, default_value = "HEAD")]
        source: String,
        /// Compare logical byte positions at this path, up to 4 MiB
        #[arg(long, value_name = "OFFSET:LENGTH", conflicts_with = "lines")]
        bytes:  Option<String>,
        /// Line range (e.g., "1,10" or "5,")
        #[arg(short = 'L')]
        lines:  Option<String>,
    },

    /// Show reference history (undo safety net)
    Reflog {
        /// Reference name (default: HEAD)
        #[arg(default_value = "HEAD")]
        ref_name: Option<String>,
        /// Number of entries to show
        #[arg(short = 'n', long, default_value = "20")]
        limit:    usize,
    },

    /// Binary search to find bug-introducing commit
    Bisect {
        /// Action: start, good, bad, current, status, resume or reset
        action:      Option<String>,
        /// Commit to mark (for good/bad)
        commit:      Option<String>,
        /// Start a search without changing HEAD, staged or working files
        #[arg(long)]
        no_checkout: bool,
    },

    /// Reapply commits on top of another base
    Rebase {
        /// Upstream branch to rebase onto
        #[arg(conflicts_with = "ResumeSequence")]
        upstream: Option<String>,
        /// Place the commits on this commit instead of on the upstream branch
        #[arg(long, requires = "upstream")]
        onto:     Option<String>,
        #[command(flatten)]
        resume:   commands::ResumeSequence,
    },

    /// Apply specific commits to current branch
    CherryPick {
        /// Commits to apply
        #[arg(conflicts_with = "ResumeSequence")]
        commits:   Vec<String>,
        /// Stage the changes without committing
        #[arg(long, requires = "commits")]
        no_commit: bool,
        #[command(flatten)]
        resume:    commands::ResumeSequence,
    },

    /// Reset HEAD to a specific state
    Reset(commands::ResetArgs),

    /// Restore working tree files or unstage
    Restore(commands::RestoreArgs),

    /// Roll back interrupted in-place updates in this working tree
    Recover,

    /// Get and set repository or global options
    Config {
        /// Config key (e.g., user.name)
        key:    Option<String>,
        /// Value to set
        value:  Option<String>,
        /// Use global config file
        #[arg(long)]
        global: bool,
        /// List all config values
        #[arg(short, long)]
        list:   bool,
        /// Unset a key
        #[arg(long)]
        unset:  bool,
    },

    /// Stash changes in working directory
    Stash {
        /// Action: push, pop, apply, list, drop, clear, show
        action:  Option<String>,
        /// Message for stash (with push)
        #[arg(short, long)]
        message: Option<String>,
        /// Stash index (for pop, apply, drop, show)
        #[arg(short, long)]
        index:   Option<usize>,
    },

    /// Inspect MP4 file structure and optionally compare the complete
    /// reconstruction
    Inspect {
        /// Path to MP4 file
        file:   String,
        /// Stream the reconstruction and check every byte
        #[arg(long)]
        verify: bool,
    },

    /// Stream and verify an MP4 reconstruction to a new file
    Roundtrip {
        /// Input MP4 file
        input:  String,
        /// Output MP4 file
        output: String,
    },

    /// Segment a video into GOP-aligned chunks (Phase 3)
    Segment {
        /// Video file to segment
        file:     String,
        /// Output directory for segments (default: <filename>.dits-segments)
        #[arg(short, long)]
        output:   Option<String>,
        /// Segment duration in seconds
        #[arg(short, long, default_value = "2.0")]
        duration: f64,
    },

    /// Reassemble a segmented video (Phase 3)
    Assemble {
        /// Segments directory containing manifest.json
        segments_dir: String,
        /// Output video file
        output:       String,
    },

    /// Mount a recorded tree read-only, rendering edited ranges on demand
    #[cfg(feature = "fuser")]
    Mount {
        /// Mount point path
        mount_point: String,
        /// Commit to mount (default: HEAD)
        #[arg(short, long)]
        commit:      Option<String>,
        /// Logical page cache limit in MiB (0 disables caching)
        #[arg(long, default_value = "256")]
        cache_mb:    u64,
    },

    /// Unmount a virtual filesystem
    #[cfg(feature = "fuser")]
    Unmount {
        /// Mount point to unmount
        mount_point: String,
    },

    /// Show cache statistics
    CacheStats,

    /// Demonstrate FACR frame-level dedup: commit a synthetic clip, re-grade
    /// some frames, and show that only the changed frames are stored
    /// (Phase: FACR)
    #[command(name = "facr-demo")]
    FacrDemo {
        /// Number of frames in the synthetic clip
        #[arg(long, default_value = "300")]
        frames:  usize,
        /// Number of frames to re-grade in the second version
        #[arg(long, default_value = "5")]
        regrade: usize,
    },

    /// Ingest a real video into the frame-addressable store (requires FFmpeg)
    #[command(name = "facr-add")]
    FacrAdd {
        /// Path to the input video
        input:       String,
        /// Frame store directory (default: .dits-facr)
        #[arg(long)]
        store:       Option<String>,
        /// Where to write the clip manifest (default: <input>.facr.json)
        #[arg(long)]
        manifest:    Option<String>,
        /// Per-frame codec: png, webp (lossless), or webp-vl
        /// (visually-lossless, ~85% smaller). Default: webp
        #[arg(long = "frame-codec")]
        frame_codec: Option<String>,
    },

    /// Reconstruct a playable video from a FACR manifest (requires FFmpeg)
    #[command(name = "facr-checkout")]
    FacrCheckout {
        /// Path to the clip manifest (.facr.json)
        manifest: String,
        /// Output video path
        output:   String,
        /// Frame store directory (default: .dits-facr)
        #[arg(long)]
        store:    Option<String>,
        /// Output codec: h264 (default), prores, or dnxhr (use a .mov output
        /// for the latter)
        #[arg(long)]
        codec:    Option<String>,
    },

    /// Non-destructively trim a FACR manifest to a frame range (stores ZERO new
    /// frames)
    #[command(name = "facr-trim")]
    FacrTrim {
        /// Path to the clip manifest (.facr.json)
        manifest: String,
        /// First frame to keep (0-based, inclusive)
        #[arg(long, default_value = "0")]
        start:    usize,
        /// Last frame to keep (exclusive); defaults to end of clip
        #[arg(long)]
        end:      Option<usize>,
        /// Output manifest path (default: <manifest>.trimmed.json)
        #[arg(long)]
        out:      Option<String>,
    },

    /// Import a CMX3600 EDL into a FACR manifest referencing a source clip (0
    /// new storage)
    #[command(name = "facr-import-edl")]
    FacrImportEdl {
        /// Path to the EDL file
        edl:    String,
        /// Source clip manifest (.facr.json) the EDL cuts reference
        source: String,
        /// Output manifest path
        out:    String,
        /// Frame rate override (defaults to the source manifest's rate)
        #[arg(long)]
        fps:    Option<u32>,
    },

    /// Import an OTIO timeline JSON into a FACR manifest referencing a source
    /// clip (0 new storage)
    #[command(name = "facr-import-otio")]
    FacrImportOtio {
        /// Path to the OTIO (.otio) JSON file
        otio:   String,
        /// Source clip manifest (.facr.json) the timeline clips reference
        source: String,
        /// Output manifest path
        out:    String,
    },

    /// End-to-end FACR incremental-streaming proof: ingest, re-grade a time
    /// window, re-encode only changed HLS segments, and serve a browser
    /// player (requires FFmpeg)
    #[command(name = "stream-demo")]
    StreamDemo {
        /// Input video (default: generate a 10s test clip)
        #[arg(long)]
        input:           Option<std::path::PathBuf>,
        /// Re-grade window start, seconds
        #[arg(long, default_value = "4.0")]
        grade_start:     f64,
        /// Re-grade window end, seconds
        #[arg(long, default_value = "6.0")]
        grade_end:       f64,
        /// Segment duration, seconds
        #[arg(long, default_value = "2.0")]
        segment_seconds: f64,
        /// Store canonical frames as true-lossless JPEG-XL (default:
        /// visually-lossless)
        #[arg(long)]
        lossless:        bool,
        /// Delta-push the segments to an in-process remote QUIC origin (only
        /// changed cross the wire)
        #[arg(long)]
        push:            bool,
        /// Per-segment VMAF-targeted encoding to this quality target (e.g. 93);
        /// single source rendition
        #[arg(long)]
        vmaf:            Option<f64>,
        /// Demonstrate edit-resilient reuse with content-defined boundaries:
        /// "insert" or "trim"
        #[arg(long)]
        edit:            Option<String>,
        /// Reconstruct an edit from a generated OpenTimelineIO timeline (0 new
        /// frames)
        #[arg(long)]
        otio:            bool,
        /// Reconstruct an edit from a real OTIO (.otio) file
        #[arg(long)]
        import:          Option<String>,
        /// Encrypt segments with AES-128 (deterministic; reuse + delta-push
        /// preserved)
        #[arg(long)]
        encrypt:         bool,
        /// Print the objective byte/reuse report and exit without starting the
        /// HTTP player
        #[arg(long)]
        report_only:     bool,
        /// HTTP port for the player
        #[arg(long, default_value = "8088")]
        port:            u16,
    },

    /// Store a photo once and start a non-destructive edit history (requires
    /// FFmpeg)
    #[command(name = "photo-add")]
    PhotoAdd {
        /// Path to the source image (jpg/png/tiff/etc.)
        input:    String,
        /// Object store directory (default: .dits-facr)
        #[arg(long)]
        store:    Option<String>,
        /// Where to write the photo manifest (default: <input>.photo.json)
        #[arg(long)]
        manifest: Option<String>,
    },

    /// Append non-destructive edits to a photo manifest (stores ZERO new image
    /// bytes)
    #[command(name = "photo-edit")]
    PhotoEdit {
        /// Path to the photo manifest (.photo.json)
        manifest:      String,
        /// Exposure adjustment in stops (e.g. 0.5)
        #[arg(long)]
        exposure:      Option<f32>,
        /// Contrast multiplier (1.0 = unchanged)
        #[arg(long)]
        contrast:      Option<f32>,
        /// Saturation multiplier (1.0 = unchanged)
        #[arg(long)]
        saturation:    Option<f32>,
        /// White balance in Kelvin
        #[arg(long = "white-balance")]
        white_balance: Option<f32>,
        /// Clockwise rotation in degrees (90/180/270)
        #[arg(long)]
        rotate:        Option<u16>,
        /// Crop rectangle as x,y,w,h
        #[arg(long)]
        crop:          Option<String>,
        /// Output manifest (default: overwrite input)
        #[arg(long)]
        out:           Option<String>,
    },

    /// Render a photo manifest into an image by applying its edit log (requires
    /// FFmpeg)
    #[command(name = "photo-render")]
    PhotoRender {
        /// Path to the photo manifest (.photo.json)
        manifest: String,
        /// Output image path
        output:   String,
        /// Object store directory (default: .dits-facr)
        #[arg(long)]
        store:    Option<String>,
    },

    /// Inspect one file and its complete payload dependencies
    InspectFile {
        /// Source branch, tag or commit
        #[arg(short, long, default_value = "HEAD")]
        source:  String,
        /// Measure payload missing from this snapshot
        #[arg(long)]
        compare: Option<String>,
        /// Path to tracked file
        path:    String,
        /// Show all chunk hashes
        #[arg(long)]
        chunks:  bool,
    },

    /// Show distinct raw payload bytes required for a snapshot
    RepoStats {
        /// Source branch, tag or commit
        #[arg(short, long, default_value = "HEAD")]
        source:  String,
        /// Measure payload missing from this snapshot
        #[arg(long)]
        compare: Option<String>,
        /// Show verbose per-file breakdown
        #[arg(short, long)]
        verbose: bool,
    },

    /// Check repository integrity (Phase 5)
    Fsck {
        /// Show verbose output
        #[arg(short, long)]
        verbose: bool,
    },

    /// Scan files and extract metadata (Phase 5)
    #[command(name = "meta-scan")]
    MetaScan {
        /// Show verbose output
        #[arg(short, long)]
        verbose: bool,
    },

    /// Show metadata for a file (Phase 5)
    #[command(name = "meta-show")]
    MetaShow {
        /// Path to file (relative to repo root)
        path: String,
    },

    /// List all stored metadata (Phase 5)
    #[command(name = "meta-list")]
    MetaList,

    /// Initialize a new video timeline project (Phase 5)
    #[command(name = "video-init")]
    VideoInit {
        /// Project name
        name: String,
    },

    /// Add a clip to a video timeline (Phase 5)
    #[command(name = "video-add-clip")]
    VideoAddClip {
        /// Project name
        project:  String,
        /// Path to video file (must be tracked)
        #[arg(long)]
        file:     String,
        /// In-point (seconds from source start)
        #[arg(long, name = "in")]
        in_point: f64,
        /// Out-point (seconds from source start)
        #[arg(long)]
        out:      f64,
        /// Start position on timeline (seconds)
        #[arg(long)]
        start:    f64,
        /// Track ID (optional, defaults to first video track)
        #[arg(long)]
        track:    Option<String>,
    },

    /// Show a video timeline (Phase 5)
    #[command(name = "video-show")]
    VideoShow {
        /// Project name
        name: String,
    },

    /// List all video projects (Phase 5)
    #[command(name = "video-list")]
    VideoList,

    /// Generate proxies for video files (Phase 6)
    #[command(name = "proxy-generate")]
    ProxyGenerate {
        /// Video files to generate proxies for
        files:      Vec<String>,
        /// Resolution: 1080, 720, 540, half, quarter
        #[arg(short, long)]
        resolution: Option<String>,
        /// Codec: h264, h265, prores, prores-lt, dnxhr, dnxhr-sq
        #[arg(short, long)]
        codec:      Option<String>,
        /// Preset: fast, hq, offline
        #[arg(short, long)]
        preset:     Option<String>,
        /// Generate proxies for all tracked video files
        #[arg(long)]
        all:        bool,
    },

    /// Show proxy generation status (Phase 6)
    #[command(name = "proxy-status")]
    ProxyStatus,

    /// List all generated proxies (Phase 6)
    #[command(name = "proxy-list")]
    ProxyList {
        /// Show verbose details
        #[arg(short, long)]
        verbose: bool,
    },

    /// Delete generated proxies (Phase 6)
    #[command(name = "proxy-delete")]
    ProxyDelete {
        /// Files to delete proxies for
        files: Vec<String>,
        /// Delete all proxies
        #[arg(long)]
        all:   bool,
    },

    /// Check dependencies for project files (Phase 7)
    #[command(name = "dep-check")]
    DepCheck {
        /// Project files to check (default: staged project files)
        files:  Vec<String>,
        /// Check all tracked project files
        #[arg(long)]
        all:    bool,
        /// Fail with error if dependencies are missing
        #[arg(long)]
        strict: bool,
    },

    /// Show dependency graph for a project file (Phase 7)
    #[command(name = "dep-graph")]
    DepGraph {
        /// Project file to analyze
        file:   String,
        /// Output format: tree, json, stats, list
        #[arg(short, long)]
        format: Option<String>,
    },

    /// List all project files in the repository (Phase 7)
    #[command(name = "dep-list")]
    DepList,

    /// Initialize lifecycle tracking for chunks (Phase 8)
    #[command(name = "freeze-init")]
    FreezeInit,

    /// Show storage tier status (Phase 8)
    #[command(name = "freeze-status")]
    FreezeStatus,

    /// Freeze chunks to colder storage tier (Phase 8)
    Freeze {
        /// Files to freeze
        files:        Vec<String>,
        /// Target tier: warm, cold, archive
        #[arg(short, long)]
        tier:         Option<String>,
        /// Apply lifecycle policy to all eligible chunks
        #[arg(long)]
        apply_policy: bool,
        /// Freeze all eligible chunks
        #[arg(long)]
        all:          bool,
    },

    /// Thaw chunks from cold/archive storage (Phase 8)
    Thaw {
        /// Files to thaw
        files: Vec<String>,
        /// Thaw all frozen chunks
        #[arg(long)]
        all:   bool,
    },

    /// Set or view lifecycle policy (Phase 8)
    #[command(name = "freeze-policy")]
    FreezePolicy {
        /// Policy name: default, aggressive, conservative
        name: Option<String>,
        /// List available policies
        #[arg(short, long)]
        list: bool,
    },

    /// Report that the incomplete repository-encryption experiment is disabled
    #[command(name = "encrypt-init")]
    EncryptInit {
        /// Password (will prompt if not provided)
        #[arg(short, long)]
        password: Option<String>,
    },

    /// Show experimental encryption/keystore status
    #[command(name = "encrypt-status")]
    EncryptStatus,

    /// Disabled: the experimental key cache is not a supported trust boundary
    Login {
        /// Password (will prompt if not provided)
        #[arg(short, long)]
        password: Option<String>,
    },

    /// Clear any legacy experimental cached keys
    Logout,

    /// Disabled while the encryption format and recovery policy are redesigned
    #[command(name = "change-password")]
    ChangePassword {
        /// Current password (will prompt if not provided)
        #[arg(long)]
        old: Option<String>,
        /// New password (will prompt if not provided)
        #[arg(long)]
        new: Option<String>,
    },

    /// Show audit log (Phase 9)
    Audit {
        /// Number of events to show (default: 20)
        #[arg(short = 'n', long, default_value = "20")]
        last:       usize,
        /// Filter by event type
        #[arg(short, long)]
        event_type: Option<String>,
    },

    /// Show audit statistics (Phase 9)
    #[command(name = "audit-stats")]
    AuditStats,

    /// Export audit log to JSON (Phase 9)
    #[command(name = "audit-export")]
    AuditExport {
        /// Output file (stdout if not specified)
        #[arg(short, long)]
        output: Option<String>,
    },

    /// Peer-to-peer repository sharing (Wormhole integration)
    #[command(name = "p2p")]
    P2p {
        #[command(subcommand)]
        command: crate::commands::p2p::P2pCommands,
    },

    /// Clone a repository
    Clone {
        /// Source repository (path or URL)
        source: String,
        /// Destination directory
        dest:   Option<String>,
        /// Branch to checkout after clone
        #[arg(short, long)]
        branch: Option<String>,
    },

    /// Manage remote repositories
    Remote {
        /// Action: add, remove, rm, rename, get-url, set-url, list
        action:  Option<String>,
        /// Remote name
        name:    Option<String>,
        /// Remote URL (for add/set-url)
        url:     Option<String>,
        /// Show verbose output
        #[arg(short, long)]
        verbose: bool,
        /// Apply to push URL (for get-url/set-url)
        #[arg(long)]
        push:    bool,
    },

    /// Fast-forward one branch in a local repository
    Push {
        /// Remote name (default: origin)
        remote: Option<String>,
        /// Branch to push (default: current branch)
        branch: Option<String>,
        /// Unsupported. Non-fast-forward pushes are refused
        #[arg(short, long)]
        force:  bool,
        /// Unsupported. Push one named branch at a time
        #[arg(long)]
        all:    bool,
    },

    /// Receive one named branch by verified fast-forward
    Pull {
        /// Remote name (default: origin)
        remote: Option<String>,
        /// Branch to pull
        branch: Option<String>,
        /// Unsupported. Inspect the branch before rebasing
        #[arg(short, long)]
        rebase: bool,
    },

    /// Fetch refs/objects from a named remote (fail-closed; use fetch-objects
    /// for local additive object copy, or local `clone` to copy a
    /// repository)
    Fetch {
        /// Remote name (default: origin)
        remote: Option<String>,
        /// Fetch from all remotes
        #[arg(long)]
        all:    bool,
        /// Prune remote-tracking refs that no longer exist
        #[arg(short, long)]
        prune:  bool,
    },

    /// Fetch a local or HTTP source HEAD and its dependencies without changing
    /// refs
    #[command(name = "fetch-objects")]
    FetchObjects {
        /// Path to the source dits repository
        source: String,
    },

    /// Lock a file (for binary files)
    Lock {
        /// Path to lock
        path:   String,
        /// Reason for locking
        #[arg(short, long)]
        reason: Option<String>,
        /// TTL in hours (default: 8)
        #[arg(long)]
        ttl:    Option<u64>,
        /// Force lock (override existing lock)
        #[arg(short, long)]
        force:  bool,
    },

    /// Unlock a file
    Unlock {
        /// Path to unlock
        path:  String,
        /// Force unlock (override ownership check)
        #[arg(short, long)]
        force: bool,
    },

    /// List all file locks
    Locks {
        /// Filter by owner
        #[arg(short, long)]
        owner:   Option<String>,
        /// Show verbose output
        #[arg(short, long)]
        verbose: bool,
    },

    /// Audit unreachable-object candidates (destructive GC is disabled)
    Gc {
        /// Required: run a read-only reachability report
        #[arg(long)]
        dry_run:    bool,
        /// Reserved; ignored in read-only mode
        #[arg(short, long)]
        prune:      bool,
        /// Reserved; ignored in read-only mode
        #[arg(long)]
        aggressive: bool,
    },

    /// Remove untracked files from the working tree
    Clean {
        /// Dry run (show what would be deleted)
        #[arg(short = 'n', long)]
        dry_run:        bool,
        /// Actually remove files
        #[arg(short, long)]
        force:          bool,
        /// Descend into untracked directories and remove them if empty
        #[arg(short = 'd')]
        directories:    bool,
        /// Remove ignored files as well
        #[arg(short = 'x')]
        remove_ignored: bool,
        /// Remove only ignored files
        #[arg(short = 'X')]
        only_ignored:   bool,
        /// Exclude patterns
        #[arg(short = 'e', long)]
        exclude:        Vec<String>,
        /// Paths to clean
        paths:          Vec<String>,
    },

    /// Search tracked files for patterns
    Grep {
        /// Pattern to search for
        pattern:            String,
        /// Show line numbers
        #[arg(short = 'n', long)]
        line_number:        bool,
        /// Case insensitive search
        #[arg(short, long)]
        ignore_case:        bool,
        /// Match whole words only
        #[arg(short, long)]
        word_regexp:        bool,
        /// Show count only
        #[arg(short, long)]
        count:              bool,
        /// Show filenames only
        #[arg(short = 'l', long)]
        files_with_matches: bool,
        /// Use fixed string (no regex)
        #[arg(short = 'F', long)]
        fixed_strings:      bool,
        /// Paths to search
        paths:              Vec<String>,
    },

    /// Manage multiple working trees
    Worktree {
        /// Action: add, list, remove, prune, lock, unlock
        action: String,
        /// Path or argument for action
        path:   Option<String>,
        /// Check out an existing branch. The default creates one named for the
        /// folder
        #[arg(short, long)]
        branch: Option<String>,
        /// Reuse an empty folder on add, or delete verified clean copies on
        /// remove
        #[arg(short, long)]
        force:  bool,
    },

    /// Manage sparse checkout
    #[command(name = "sparse-checkout")]
    SparseCheckout {
        /// Action: init, set, add, list, disable
        action:   String,
        /// Patterns to set/add
        patterns: Vec<String>,
        /// Use cone mode (directory-based)
        #[arg(long)]
        cone:     bool,
    },

    /// Manage Git hooks
    Hooks {
        /// Action: list, install, uninstall, run, show
        action: String,
        /// Hook name
        hook:   Option<String>,
        /// Force overwrite
        #[arg(short, long)]
        force:  bool,
        /// Additional arguments for run
        #[arg(last = true)]
        args:   Vec<String>,
    },

    /// Create archives from repository content
    Archive {
        /// Commit/branch/tag to archive
        #[arg(default_value = "HEAD")]
        tree_ish: String,
        /// Output format: tar, tar.gz, zip
        #[arg(long, default_value = "tar.gz")]
        format:   String,
        /// Prefix to add to paths
        #[arg(long)]
        prefix:   Option<String>,
        /// Output file
        #[arg(short, long)]
        output:   Option<String>,
        /// Specific paths to include
        #[arg(last = true)]
        paths:    Vec<String>,
    },

    /// Give a human-readable name to a commit
    Describe {
        /// Commit to describe
        commit: Option<String>,
        /// Use any tag, not just annotated
        #[arg(long)]
        tags:   bool,
        /// Use any ref
        #[arg(long)]
        all:    bool,
        /// Always use long format
        #[arg(long)]
        long:   bool,
        /// Add dirty suffix if modified
        #[arg(long)]
        dirty:  bool,
        /// Abbreviation length
        #[arg(long, default_value = "7")]
        abbrev: usize,
    },

    /// Summarize commit history by author
    Shortlog {
        /// Sort by number of commits
        #[arg(short = 'n', long)]
        numbered: bool,
        /// Show only counts
        #[arg(short, long)]
        summary:  bool,
        /// Show email addresses
        #[arg(short, long)]
        email:    bool,
        /// Number of commits to process
        #[arg(long, default_value = "0")]
        limit:    usize,
    },

    /// Repository maintenance tasks
    Maintenance {
        /// Action: start, stop, run, status
        action: String,
        /// Task to run (gc, commit-graph, etc.)
        task:   Option<String>,
    },

    /// Generate shell completions
    Completions {
        /// Shell to generate for: bash, zsh, fish, powershell
        shell: String,
    },

    /// Manage telemetry settings
    Telemetry {
        #[command(subcommand)]
        command: TelemetryCommands,
    },

    /// Start an unauthenticated local object/ref server (trusted networks only)
    Serve {
        /// Port to listen on
        #[arg(short, long, default_value = "8080")]
        port:     u16,
        /// Address to bind (default: loopback). Non-loopback binds expose
        /// repository bytes with no authentication — trusted/isolated networks
        /// only.
        #[arg(long, default_value = "127.0.0.1")]
        bind:     String,
        /// Base directory containing repositories
        #[arg(short, long)]
        base_dir: Option<String>,
    },

    /// Receive missing objects and fast-forward one branch from a trusted path
    /// or URL
    Sync {
        /// Remote name (default: origin)
        #[arg(default_value = "origin")]
        remote:      String,
        /// Branch to sync (default: current branch)
        branch:      Option<String>,
        /// Destination branch. Use a fresh name to leave the working tree alone
        #[arg(long)]
        into:        Option<String>,
        /// Stop before downloading more than this many object bytes
        #[arg(long)]
        max_bytes:   Option<u64>,
        /// During full verification, index tip files over 4 MiB for later edits
        #[arg(long, conflicts_with_all = ["indexed", "incremental"])]
        build_index: bool,
        /// Retain local verification data for this prepared HEVC path at
        /// the tip. Repeat for more movies. Use repository-relative paths.
        #[arg(long,value_name="FILE",conflicts_with_all=["indexed","incremental","build_index"])]
        index_hevc:  Vec<String>,
        /// Trust the previously verified destination tip and skip unchanged
        /// history
        #[arg(long)]
        incremental: bool,
        /// Incremental sync requiring local proofs for changed files over 4 MiB
        #[arg(long)]
        indexed:     bool,
        /// Print machine-readable transfer counts
        #[arg(long)]
        json:        bool,
        /// Unsupported. Divergent histories are refused
        #[arg(long)]
        force:       bool,
        /// Dry run - show what would be synced
        #[arg(long)]
        dry_run:     bool,
    },
}

#[derive(Subcommand)]
enum TelemetryCommands {
    /// Enable telemetry
    Enable,
    /// Disable telemetry
    Disable,
    /// Show telemetry status
    Status,
}

/// Stop without a panic report when nothing reads our output any more, as in
/// `dits log | head`.
fn stop_when_output_closes() {
    /// What a shell reports for a program that was ended by a closed pipe.
    const CLOSED_PIPE: i32 = 128 + 13;
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info.payload().downcast_ref::<String>();
        if message.is_some_and(|message| message.starts_with("failed printing to stdout")) {
            std::process::exit(CLOSED_PIPE);
        }
        report(info);
    }));
}

#[tokio::main]
async fn main() {
    stop_when_output_closes();
    let cli = Cli::parse();

    // Initialize telemetry (async operation)
    let config_path = crate::config::global_config_path();
    let telemetry_config = match crate::config::Config::load(&config_path) {
        Ok(config) => config,
        Err(error) => {
            eprintln!(
                "Warning: could not read global configuration at {}: {}. Telemetry is disabled \
                 for this invocation.",
                config_path.display(),
                error
            );
            if matches!(&cli.command, Commands::Telemetry { .. }) {
                eprintln!("Refusing the telemetry command until the file is repaired.");
                std::process::exit(1);
            }
            crate::config::Config::default()
        },
    };
    let config = Arc::new(Mutex::new(telemetry_config));
    let telemetry = Arc::new(telemetry::TelemetryManager::new(config.clone()));

    // Record command usage
    let command_name = match &cli.command {
        Commands::Init { .. } => "init",
        Commands::Add { .. } => "add",
        Commands::Derive(_) => "derive",
        Commands::Reproduce(_) => "reproduce",
        Commands::Grade(_) => "grade",
        Commands::DcShift(_) => "dc-shift",
        Commands::PrepareHevc(_) => "prepare-hevc",
        Commands::Relight(_) => "relight",
        Commands::OpusGain(_) => "opus-gain",
        Commands::Samples(_) => "samples",
        Commands::Reverse(_) => "reverse",
        Commands::PrepareJpeg(_) => "prepare-jpeg",
        Commands::JpegShift(_) => "jpeg-shift",
        Commands::MatrixScale(_) => "matrix-scale",
        Commands::Look(_) => "look",
        Commands::Render(_) => "render",
        Commands::Capture(_) => "capture",
        Commands::Combine(_) => "combine",
        Commands::Edit(_) => "edit",
        Commands::Cat(_) => "cat",
        Commands::View(_) => "view",
        Commands::Status => "status",
        Commands::Commit { .. } => "commit",
        Commands::Log { .. } => "log",
        Commands::Checkout { .. } => "checkout",
        Commands::Branch { .. } => "branch",
        Commands::Switch { .. } => "switch",
        Commands::Diff { .. } => "diff",
        Commands::Tag { .. } => "tag",
        Commands::Reset(..) => "reset",
        Commands::Restore { .. } => "restore",
        Commands::Recover => "recover",
        Commands::Stash { .. } => "stash",
        Commands::Clone { .. } => "clone",
        Commands::Push { .. } => "push",
        Commands::Pull { .. } => "pull",
        Commands::Fetch { .. } => "fetch",
        Commands::FetchObjects { .. } => "fetch-objects",
        Commands::Remote { .. } => "remote",
        Commands::Config { .. } => "config",
        #[cfg(feature = "fuser")]
        Commands::Mount { .. } => "mount",
        #[cfg(feature = "fuser")]
        Commands::Unmount { .. } => "unmount",
        Commands::Fsck { .. } => "fsck",
        Commands::Gc { .. } => "gc",
        Commands::Clean { .. } => "clean",
        Commands::Completions { .. } => "completions",
        Commands::Telemetry { .. } => "telemetry",
        Commands::Serve { .. } => "serve",
        Commands::Sync { .. } => "sync",
        Commands::Merge { .. } => "merge",
        Commands::Rebase { .. } => "rebase",
        Commands::CherryPick { .. } => "cherry-pick",
        Commands::Bisect { .. } => "bisect",
        Commands::Reflog { .. } => "reflog",
        Commands::Blame { .. } => "blame",
        Commands::Show { .. } => "show",
        Commands::Grep { .. } => "grep",
        Commands::Worktree { .. } => "worktree",
        Commands::SparseCheckout { .. } => "sparse-checkout",
        Commands::Hooks { .. } => "hooks",
        Commands::Archive { .. } => "archive",
        Commands::Describe { .. } => "describe",
        Commands::Shortlog { .. } => "shortlog",
        Commands::Maintenance { .. } => "maintenance",
        Commands::Inspect { .. } => "inspect",
        Commands::Roundtrip { .. } => "roundtrip",
        Commands::Segment { .. } => "segment",
        Commands::Assemble { .. } => "assemble",
        Commands::CacheStats => "cache-stats",
        Commands::FacrDemo { .. } => "facr-demo",
        Commands::StreamDemo { .. } => "stream-demo",
        Commands::FacrAdd { .. } => "facr-add",
        Commands::FacrCheckout { .. } => "facr-checkout",
        Commands::FacrTrim { .. } => "facr-trim",
        Commands::FacrImportEdl { .. } => "facr-import-edl",
        Commands::FacrImportOtio { .. } => "facr-import-otio",
        Commands::PhotoAdd { .. } => "photo-add",
        Commands::PhotoEdit { .. } => "photo-edit",
        Commands::PhotoRender { .. } => "photo-render",
        Commands::InspectFile { .. } => "inspect-file",
        Commands::RepoStats { .. } => "repo-stats",
        Commands::MetaScan { .. } => "meta-scan",
        Commands::MetaShow { .. } => "meta-show",
        Commands::MetaList => "meta-list",
        Commands::VideoInit { .. } => "video-init",
        Commands::VideoAddClip { .. } => "video-add-clip",
        Commands::VideoShow { .. } => "video-show",
        Commands::VideoList => "video-list",
        Commands::ProxyGenerate { .. } => "proxy-generate",
        Commands::ProxyStatus => "proxy-status",
        Commands::ProxyList { .. } => "proxy-list",
        Commands::ProxyDelete { .. } => "proxy-delete",
        Commands::DepCheck { .. } => "dep-check",
        Commands::DepGraph { .. } => "dep-graph",
        Commands::DepList => "dep-list",
        Commands::FreezeInit => "freeze-init",
        Commands::FreezeStatus => "freeze-status",
        Commands::Freeze { .. } => "freeze",
        Commands::Thaw { .. } => "thaw",
        Commands::FreezePolicy { .. } => "freeze-policy",
        Commands::EncryptInit { .. } => "encrypt-init",
        Commands::EncryptStatus => "encrypt-status",
        Commands::Login { .. } => "login",
        Commands::Logout => "logout",
        Commands::ChangePassword { .. } => "change-password",
        Commands::Audit { .. } => "audit",
        Commands::AuditStats => "audit-stats",
        Commands::AuditExport { .. } => "audit-export",
        Commands::P2p { .. } => "p2p",
        Commands::Lock { .. } => "lock",
        Commands::Unlock { .. } => "unlock",
        Commands::Locks { .. } => "locks",
    };

    let args = std::env::args().skip(1).collect::<Vec<_>>();
    telemetry::events::record_command_usage(&telemetry, command_name, &args).await;

    let result: anyhow::Result<()> = match cli.command {
        Commands::Init { path } => commands::init(&path),
        Commands::Add { files } => commands::add(&files),
        Commands::Derive(args) => commands::delivery::derive(args).await,
        Commands::Reproduce(args) => commands::delivery::reproduce(args).await,
        Commands::Grade(args) => commands::grade::record(args),
        Commands::DcShift(args) => commands::dc_shift::record(args),
        Commands::PrepareHevc(args) => commands::prepare_hevc::run(args),
        Commands::Relight(args) => commands::relight::record(args),
        Commands::OpusGain(args) => commands::opus_gain::record(args),
        Commands::Samples(args) => commands::samples::record(args),
        Commands::Reverse(args) => commands::reverse::record(args),
        Commands::PrepareJpeg(args) => commands::jpeg::prepare(args),
        Commands::JpegShift(args) => commands::jpeg::record(args),
        Commands::MatrixScale(args) => commands::matrix_scale::record(args),
        Commands::Look(args) => commands::look::record(args),
        Commands::Render(args) => commands::look::render(args).await,
        Commands::Capture(args) => commands::capture::capture(args),
        Commands::Combine(args) => commands::combine::combine(args),
        Commands::Edit(args) => commands::media_edit::edit(args),
        Commands::Cat(args) => commands::media_edit::cat(args),
        Commands::View(args) => commands::view::view(args).await,
        Commands::Status => commands::status(),
        Commands::Commit { message } => commands::commit(message.as_deref()),
        Commands::Log(args) => commands::log(&args),
        Commands::Checkout { target, mode, force } => commands::checkout(&target, mode, force),
        Commands::Branch(args) => commands::branch(&args),
        Commands::Switch { branch, create, force } => commands::switch(&branch, create, force),
        Commands::Diff(args) => commands::diff(&args),
        Commands::Tag { name, target, commit, delete, sort } => {
            commands::tag(name.as_deref(), target.or(commit).as_deref(), delete, sort)
        },
        Commands::Merge { branch, message, resume } => {
            commands::merge(branch.as_deref(), message.as_deref(), &resume)
        },
        Commands::Show { object, stat, name_only, name_status, no_patch } => {
            commands::show(&object, stat, name_only, name_status, no_patch)
        },
        Commands::Blame { file, source, lines, bytes } => {
            commands::blame(&file, &source, lines.as_deref(), bytes.as_deref())
        },
        Commands::Reflog { ref_name, limit } => commands::reflog(ref_name.as_deref(), limit),
        Commands::Bisect { action, commit, no_checkout } => {
            commands::bisect(action.as_deref(), commit.as_deref(), no_checkout)
        },
        Commands::Rebase { upstream, onto, resume } => {
            commands::rebase(upstream.as_deref(), onto.as_deref(), &resume)
        },
        Commands::CherryPick { commits, no_commit, resume } => {
            commands::cherry_pick(&commits, no_commit, &resume)
        },
        Commands::Reset(args) => commands::reset(&args),
        Commands::Restore(args) => commands::restore(&args),
        Commands::Recover => commands::recover(),
        Commands::Config { key, value, global, list, unset } => {
            commands::config(key.as_deref(), value.as_deref(), global, list, unset)
        },
        Commands::Stash { action, message, index } => {
            commands::stash(action.as_deref(), message.as_deref(), index)
        },
        Commands::Inspect { file, verify } => commands::inspect(&file, verify),
        Commands::Roundtrip { input, output } => commands::roundtrip(&input, &output),
        Commands::Segment { file, output, duration } => {
            commands::segment(&file, output.as_deref(), duration)
        },
        Commands::Assemble { segments_dir, output } => commands::assemble(&segments_dir, &output),
        #[cfg(feature = "fuser")]
        Commands::Mount { mount_point, commit, cache_mb } => {
            commands::mount(&mount_point, commit.as_deref(), cache_mb)
        },
        #[cfg(feature = "fuser")]
        Commands::Unmount { mount_point } => commands::unmount(&mount_point),
        Commands::CacheStats => commands::cache_stats(),
        Commands::FacrDemo { frames, regrade } => commands::facr_demo(frames, regrade),
        Commands::StreamDemo {
            input,
            grade_start,
            grade_end,
            segment_seconds,
            lossless,
            push,
            vmaf,
            edit,
            otio,
            import,
            encrypt,
            report_only,
            port,
        } => {
            commands::stream_demo(
                input,
                grade_start,
                grade_end,
                segment_seconds,
                lossless,
                push,
                vmaf,
                edit,
                otio,
                import,
                encrypt,
                report_only,
                port,
            )
            .await
        },
        Commands::FacrAdd { input, store, manifest, frame_codec } => commands::facr_add(
            &input,
            store.as_deref(),
            manifest.as_deref(),
            frame_codec.as_deref(),
        ),
        Commands::FacrCheckout { manifest, output, store, codec } => {
            commands::facr_checkout(&manifest, &output, store.as_deref(), codec.as_deref())
        },
        Commands::FacrImportEdl { edl, source, out, fps } => {
            commands::facr_import_edl(&edl, &source, &out, fps)
        },
        Commands::FacrImportOtio { otio, source, out } => {
            commands::facr_import_otio(&otio, &source, &out)
        },
        Commands::FacrTrim { manifest, start, end, out } => {
            commands::facr_trim(&manifest, start, end, out.as_deref())
        },
        Commands::PhotoAdd { input, store, manifest } => {
            commands::photo_add(&input, store.as_deref(), manifest.as_deref())
        },
        Commands::PhotoEdit {
            manifest,
            exposure,
            contrast,
            saturation,
            white_balance,
            rotate,
            crop,
            out,
        } => {
            let args = commands::PhotoEditArgs {
                exposure,
                contrast,
                saturation,
                white_balance,
                rotate,
                crop,
            };
            commands::photo_edit(&manifest, args, out.as_deref())
        },
        Commands::PhotoRender { manifest, output, store } => {
            commands::photo_render(&manifest, &output, store.as_deref())
        },
        Commands::InspectFile { path, chunks, source, compare } => {
            commands::inspect_file(&path, chunks, &source, compare.as_deref())
        },
        Commands::RepoStats { verbose, source, compare } => {
            commands::repo_stats(verbose, &source, compare.as_deref())
        },
        Commands::Fsck { verbose } => commands::fsck(verbose),
        Commands::MetaScan { verbose } => commands::meta_scan(verbose),
        Commands::MetaShow { path } => commands::meta_show(&path),
        Commands::MetaList => commands::meta_list(),
        Commands::VideoInit { name } => commands::video_init(&name),
        Commands::VideoAddClip { project, file, in_point, out, start, track } => {
            commands::video_add_clip(&project, &file, in_point, out, start, track.as_deref())
        },
        Commands::VideoShow { name } => commands::video_show(&name),
        Commands::VideoList => commands::video_list(),
        Commands::ProxyGenerate { files, resolution, codec, preset, all } => {
            commands::proxy_generate(
                &files,
                resolution.as_deref(),
                codec.as_deref(),
                preset.as_deref(),
                all,
            )
        },
        Commands::ProxyStatus => commands::proxy_status(),
        Commands::ProxyList { verbose } => commands::proxy_list(verbose),
        Commands::ProxyDelete { files, all } => commands::proxy_delete(&files, all),
        Commands::DepCheck { files, all, strict } => commands::dep_check(&files, all, strict),
        Commands::DepGraph { file, format } => commands::dep_graph(&file, format.as_deref()),
        Commands::DepList => commands::dep_list(),
        Commands::FreezeInit => commands::freeze_init(),
        Commands::FreezeStatus => commands::freeze_status(),
        Commands::Freeze { files, tier, apply_policy, all } => {
            commands::freeze(&files, tier.as_deref(), apply_policy, all)
        },
        Commands::Thaw { files, all } => commands::thaw(&files, all),
        Commands::FreezePolicy { name, list } => commands::freeze_policy(name.as_deref(), list),
        Commands::EncryptInit { password } => commands::encrypt_init(password.as_deref()),
        Commands::EncryptStatus => commands::encrypt_status(),
        Commands::Login { password } => commands::login(password.as_deref()),
        Commands::Logout => commands::logout(),
        Commands::ChangePassword { old, new } => {
            commands::change_password(old.as_deref(), new.as_deref())
        },
        Commands::Audit { last, event_type } => commands::audit_show(last, event_type.as_deref()),
        Commands::AuditStats => commands::audit_stats(),
        Commands::AuditExport { output } => commands::audit_export(output.as_deref()),
        Commands::P2p { command } => commands::handle_p2p_command(command),
        Commands::Clone { source, dest, branch } => {
            commands::clone(&source, dest.as_deref(), branch.as_deref()).await
        },
        Commands::Remote { action, name, url, verbose, push } => {
            commands::remote(action.as_deref(), name.as_deref(), url.as_deref(), verbose, push)
        },
        Commands::Push { remote, branch, force, all } => {
            commands::push(remote.as_deref(), branch.as_deref(), force, all).await
        },
        Commands::Pull { remote, branch, rebase } => {
            commands::pull(remote.as_deref(), branch.as_deref(), rebase).await
        },
        Commands::FetchObjects { source } => commands::fetch_objects(&source).await,
        Commands::Fetch { remote, all, prune } => {
            commands::fetch(remote.as_deref(), all, prune).await
        },
        Commands::Lock { path, reason, ttl, force } => {
            commands::lock_file(&path, reason.as_deref(), ttl, force)
        },
        Commands::Unlock { path, force } => commands::unlock(&path, force),
        Commands::Locks { owner, verbose } => commands::locks(owner.as_deref(), verbose),
        Commands::Gc { dry_run, prune, aggressive } => commands::gc(dry_run, prune, aggressive),
        Commands::Clean {
            dry_run,
            force,
            directories,
            remove_ignored,
            only_ignored,
            exclude,
            paths,
        } => {
            let options = commands::clean::CleanOptions {
                dry_run,
                force,
                directories,
                remove_ignored,
                only_ignored,
                exclude,
                paths,
            };
            commands::clean::clean(options).map(|result| {
                commands::clean::print_results(&result, dry_run);
            })
        },
        Commands::Grep {
            pattern,
            line_number,
            ignore_case,
            word_regexp,
            count,
            files_with_matches,
            fixed_strings,
            paths,
        } => {
            let options = commands::grep::GrepOptions {
                pattern,
                line_number,
                ignore_case,
                word_regexp,
                count,
                files_with_matches,
                fixed_strings,
                paths,
            };
            commands::grep::grep(&options)
        },
        Commands::Worktree { action, path, branch, force } => match action.as_str() {
            "list" => commands::worktree::list().map(|wts| {
                commands::worktree::print_list(&wts, false);
            }),
            "add" => match path {
                Some(p) => commands::worktree::add(&p, branch.as_deref(), force).map(|wt| {
                    println!("Created worktree at {}", wt.display());
                }),
                None => Err(anyhow::anyhow!("Path required for worktree add")),
            },
            "remove" | "rm" => match path {
                Some(p) => commands::worktree::remove(&p, force),
                None => Err(anyhow::anyhow!("Path required for worktree remove")),
            },
            "prune" => commands::worktree::prune(false).map(|pruned| {
                if pruned.is_empty() {
                    println!("Nothing to prune");
                } else {
                    for p in pruned {
                        println!("Pruned {}", p.display());
                    }
                }
            }),
            "lock" => match path {
                Some(p) => commands::worktree::lock(&p, None),
                None => Err(anyhow::anyhow!("Path required for worktree lock")),
            },
            "unlock" => match path {
                Some(p) => commands::worktree::unlock(&p),
                None => Err(anyhow::anyhow!("Path required for worktree unlock")),
            },
            _ => Err(anyhow::anyhow!(
                "Unknown worktree action: {}. Use: list, add, remove, prune, lock, unlock",
                action
            )),
        },
        Commands::SparseCheckout { action, patterns, cone } => match action.as_str() {
            "init" => commands::sparse_checkout::init(cone),
            "set" => commands::sparse_checkout::set(&patterns, cone),
            "add" => commands::sparse_checkout::add(&patterns, cone),
            "list" => commands::sparse_checkout::list().map(|patterns| {
                for p in patterns {
                    println!("{}", p);
                }
            }),
            "disable" => commands::sparse_checkout::disable(),
            "status" => commands::sparse_checkout::print_status(),
            _ => Err(anyhow::anyhow!(
                "Unknown sparse-checkout action: {}. Use: init, set, add, list, disable",
                action
            )),
        },
        Commands::Hooks { action, hook, force, args } => match action.as_str() {
            "list" => commands::hooks::list(),
            "install" => match hook {
                Some(h) => commands::hooks::install(&h, force),
                None => Err(anyhow::anyhow!("Hook name required")),
            },
            "uninstall" => match hook {
                Some(h) => commands::hooks::uninstall(&h),
                None => Err(anyhow::anyhow!("Hook name required")),
            },
            "run" => match hook {
                Some(h) => commands::hooks::run(&h, &args),
                None => Err(anyhow::anyhow!("Hook name required")),
            },
            "show" => match hook {
                Some(h) => commands::hooks::show(&h),
                None => Err(anyhow::anyhow!("Hook name required")),
            },
            _ => Err(anyhow::anyhow!(
                "Unknown hooks action: {}. Use: list, install, uninstall, run, show",
                action
            )),
        },
        Commands::Archive { tree_ish, format, prefix, output, paths } => {
            match commands::archive::ArchiveFormat::from_str(&format) {
                Some(fmt) => {
                    let options = commands::archive::ArchiveOptions {
                        format: fmt,
                        tree_ish,
                        prefix,
                        output: output.map(std::path::PathBuf::from),
                        paths,
                    };
                    commands::archive::archive(&options).map(|_| ())
                },
                None => Err(anyhow::anyhow!("Unknown format: {}. Use: tar, tar.gz, zip", format)),
            }
        },
        Commands::Describe { commit, tags, all, long, dirty, abbrev } => {
            let options =
                commands::describe::DescribeOptions { commit, tags, all, long, dirty, abbrev };
            commands::describe::describe(&options).map(|result| {
                commands::describe::print_result(&result);
            })
        },
        Commands::Shortlog { numbered, summary, email, limit } => {
            let options = commands::shortlog::ShortlogOptions { numbered, summary, email, limit };
            commands::shortlog::shortlog(&options).map(|entries| {
                commands::shortlog::print_shortlog(&entries, &options);
            })
        },
        Commands::Maintenance { action, task } => match action.as_str() {
            "start" => commands::maintenance::start(),
            "stop" => commands::maintenance::stop(),
            "run" => commands::maintenance::run(task.as_deref()),
            "status" => commands::maintenance::status(),
            _ => Err(anyhow::anyhow!(
                "Unknown maintenance action: {}. Use: start, stop, run, status",
                action
            )),
        },
        Commands::Completions { shell } => commands::completions::generate_completions(&shell),
        Commands::Telemetry { command } => match command {
            TelemetryCommands::Enable => match telemetry.enable().await {
                Ok(()) => {
                    println!("Telemetry enabled. Thank you for helping improve Dits!");
                    println!("You can disable telemetry anytime with: dits telemetry disable");
                    Ok(())
                },
                Err(e) => {
                    eprintln!("Failed to enable telemetry: {}", e);
                    Err(anyhow::anyhow!("Failed to enable telemetry"))
                },
            },
            TelemetryCommands::Disable => match telemetry.disable().await {
                Ok(()) => {
                    println!("Telemetry disabled.");
                    Ok(())
                },
                Err(e) => {
                    eprintln!("Failed to disable telemetry: {}", e);
                    Err(anyhow::anyhow!("Failed to disable telemetry"))
                },
            },
            TelemetryCommands::Status => match telemetry.status().await {
                Ok(status) => {
                    println!("Telemetry status:");
                    println!("  Enabled: {}", status.enabled);
                    println!("  User ID: {}", status.user_id);
                    if status.last_sent > 0 {
                        let datetime = std::time::UNIX_EPOCH
                            + std::time::Duration::from_secs(status.last_sent);
                        println!(
                            "  Last sent: {}",
                            chrono::DateTime::<chrono::Utc>::from(datetime)
                                .format("%Y-%m-%d %H:%M:%S UTC")
                        );
                    } else {
                        println!("  Last sent: Never");
                    }
                    println!();
                    println!(
                        "Telemetry helps us improve Dits by collecting anonymized usage data."
                    );
                    println!("No personal information or file contents are ever collected.");
                    println!("Enable with: dits telemetry enable");
                    println!("Disable with: dits telemetry disable");
                    Ok(())
                },
                Err(e) => {
                    eprintln!("Failed to get telemetry status: {}", e);
                    Err(anyhow::anyhow!("Failed to get telemetry status"))
                },
            },
        },
        Commands::Serve { port, bind, base_dir } => {
            use std::path::PathBuf;
            async {
                let base = match base_dir {
                    Some(base_dir) => PathBuf::from(base_dir),
                    None => std::env::current_dir().map_err(|error| {
                        anyhow::anyhow!("Failed to resolve the current directory: {error}")
                    })?,
                };

                crate::store::remote_server::start_server(base, &bind, port)
                    .await
                    .map_err(|error| {
                        eprintln!("Failed to start server: {}", error);
                        anyhow::anyhow!("Failed to start server")
                    })
            }
            .await
        },
        Commands::Sync {
            remote,
            branch,
            into,
            force,
            dry_run,
            build_index,
            index_hevc,
            incremental,
            indexed,
            max_bytes,
            json,
        } => {
            commands::sync(
                &remote,
                branch.as_deref(),
                commands::repo::sync::SyncOptions {
                    into: into.as_deref(),
                    force,
                    dry_run,
                    build_index,
                    index_hevc: &index_hevc,
                    incremental,
                    indexed,
                    max_bytes,
                    json,
                },
            )
            .await
        },
    };

    match result {
        Ok(_) => (),
        Err(e) => {
            // Include the complete anyhow context chain. A generic command
            // context must not hide integrity or fail-closed safety errors
            // such as malformed configuration or an unsupported keystore.
            eprintln!("Error: {:#}", e);
            std::process::exit(1);
        },
    }
}
