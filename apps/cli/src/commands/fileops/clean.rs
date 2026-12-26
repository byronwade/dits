//! Paths and presentation for `dits clean`.

use anyhow::Result;

use crate::commands::workspace::Workspace;
pub use crate::store::{CleanOptions, CleanResult};

pub fn clean(mut options: CleanOptions) -> Result<CleanResult> {
    let workspace = Workspace::open_read_only()?;
    options.paths = workspace.paths(&options.paths)?;
    let mut result = workspace.repo.clean(&options, &workspace.path(".")?)?;
    for path in result
        .removed_files
        .iter_mut()
        .chain(&mut result.removed_dirs)
    {
        *path = workspace.display(path);
    }
    Ok(result)
}
/// Print clean results
pub fn print_results(result: &CleanResult, dry_run: bool) {
    let prefix = if dry_run {
        "Would remove "
    } else {
        "Removing "
    };

    for file in &result.removed_files {
        println!("{}{}", prefix, file);
    }

    for dir in &result.removed_dirs {
        println!("{}{}/", prefix, dir);
    }

    if result.removed_files.is_empty() && result.removed_dirs.is_empty() {
        println!("Nothing to clean.");
    } else if dry_run {
        let total = result.removed_files.len() + result.removed_dirs.len();
        println!("\nWould remove {} item(s). Use -f to actually remove.", total);
    } else {
        let total = result.removed_files.len() + result.removed_dirs.len();
        println!("\nRemoved {} item(s).", total);
    }
}
