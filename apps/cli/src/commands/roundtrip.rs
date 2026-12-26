//! Reassemble the original MP4 atom order and headers. Publish only a new
//! file whose stored bytes match the checked streaming reconstruction.

use std::path::Path;

use anyhow::{ensure, Context, Result};

use crate::{
    store::{hash_file, roundtrip_mp4},
    util::metadata_component,
};

pub fn roundtrip(input: &str, output: &str) -> Result<()> {
    let dest = Path::new(output);
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let dest = parent.join(dest.file_name().context("expected output filename")?);
    ensure!(
        metadata_component(&dest.to_string_lossy().replace('\\', "/")).is_none(),
        "cannot export to repository metadata"
    );
    ensure!(
        !dest.try_exists()? && dest.symlink_metadata().is_err(),
        "refusing to replace {}",
        dest.display()
    );
    let mut temp = tempfile::NamedTempFile::new_in(&parent)?;
    let checked = roundtrip_mp4(Path::new(input), temp.as_file_mut())?;
    temp.as_file().sync_all()?;
    ensure!(hash_file(temp.path())? == checked, "reconstructed file failed verification");
    temp.persist_noclobber(&dest).map_err(|error| error.error)?;
    println!("Verified {} identical bytes, BLAKE3 {}", checked.1, checked.0);
    println!("Wrote {}", dest.display());
    Ok(())
}
