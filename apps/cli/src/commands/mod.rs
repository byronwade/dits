//! CLI command implementations.

// Command categories
pub mod advanced;
pub mod branching;
pub mod core;
pub mod fileops;
pub mod repo;
pub mod special;

mod workspace;

// Standalone commands (flat modules not yet folded into a category)
pub mod bisect;
pub mod blame;
pub mod cache_stats;
pub mod capture;
pub mod combine;
pub mod dc_shift;
pub mod delivery;
pub mod describe;
pub mod facr;
pub mod facr_demo;
pub mod fetch_objects;
pub mod grade;
pub mod grep;
pub mod inspect;
pub mod inspect_file;
pub mod jpeg;
pub mod look;
pub mod matrix_scale;
pub mod media_edit;
pub mod opus_gain;
pub mod prepare_hevc;
pub mod relight;
pub mod reverse;
pub mod roundtrip;
pub mod samples;
pub mod shortlog;
pub mod stream_demo;
pub mod view;

// Re-export all command functions
pub use core::*;

pub use advanced::*;
pub use bisect::bisect;
pub use blame::blame;
pub use branching::*;
pub use cache_stats::cache_stats;
pub use facr::{
    facr_add, facr_checkout, facr_import_edl, facr_import_otio, facr_trim, photo_add, photo_edit,
    photo_render, PhotoEditArgs,
};
pub use facr_demo::facr_demo;
pub use fetch_objects::fetch_objects;
pub use fileops::*;
pub use inspect::inspect;
pub use inspect_file::inspect_file;
pub use repo::*;
pub use roundtrip::roundtrip;
pub use special::*;
pub use stream_demo::stream_demo;

/// Canonicalize the destination directory only. Never follow an
/// existing output symlink. Publication must also use no-clobber.
fn prepared_paths(
    source: &std::path::Path,
    output: &std::path::Path,
    extensions: &[&str],
) -> anyhow::Result<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)> {
    use std::path::Path;

    use anyhow::{anyhow, ensure, Context};

    use crate::util::metadata_component;
    let input = source
        .canonicalize()
        .context("input must be a local file")?;
    ensure!(input.is_file(), "input must be a regular file");
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let target = parent.join(
        output
            .file_name()
            .ok_or_else(|| anyhow!("missing output filename"))?,
    );
    ensure!(
        target
            .extension()
            .is_some_and(|s| extensions.iter().any(|ext| s.eq_ignore_ascii_case(ext))),
        "choose a new .{} output path",
        extensions[0]
    );
    for path in [&input, &target] {
        ensure!(
            metadata_component(&path.to_string_lossy().replace('\\', "/")).is_none(),
            "cannot use repository metadata paths"
        );
    }
    ensure!(
        !target.try_exists()? && target.symlink_metadata().is_err(),
        "refusing to replace {}",
        target.display()
    );
    Ok((input, parent, target))
}
