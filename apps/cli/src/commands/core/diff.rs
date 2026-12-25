//! Diff command - show changes to files.

use std::{
    fs::{self, File},
    io::Read,
    time::Duration,
};

use anyhow::{Context, Result};
use clap::Args;
use console::style;
use similar::{ChangeTag, TextDiff};

use crate::{
    commands::workspace::Workspace,
    core::{FileMode, Hasher, Manifest, ManifestEntry, StorageStrategy, TreeChanges},
    store::Repository,
    util::{format_bytes, format_size_change, path_is_within},
};

/// Larger files are compared as a whole instead of line by line.
const LARGEST_TEXT: u64 = 16 * 1024 * 1024;
/// Files without common lines take quadratic time to compare exactly. After
/// this long the comparison settles for an approximation.
const PATIENCE: Duration = Duration::from_secs(3);

/// Arguments of `dits diff`.
#[derive(Args, Debug)]
pub struct DiffArgs {
    /// Show what is staged instead of what is not
    #[arg(long)]
    staged: bool,
    /// Compare with this commit, or compare two commits with FROM..TO
    #[arg(short, long)]
    commit: Option<String>,
    /// Only these files or folders
    files:  Vec<String>,
}

/// One side of a comparison.
enum Version<'a> {
    Missing,
    /// A version in the repository.
    Recorded(&'a ManifestEntry),
    /// The file in the working tree.
    Working,
}

/// Show changes between the working tree, the index, and commits.
pub fn diff(args: &DiffArgs) -> Result<()> {
    let workspace = Workspace::open_read_only()?;
    let repo = &workspace.repo;
    let scopes = workspace.paths(&args.files)?;
    let selected =
        |path: &str| scopes.is_empty() || scopes.iter().any(|scope| path_is_within(path, scope));

    let (old, new) = match args.commit.as_deref() {
        Some(range) if range.contains("..") => {
            let (from, to) = range.split_once("..").expect("the range contains two dots");
            let tree = |name: &str| -> Result<Manifest> {
                let name = if name.is_empty() { "HEAD" } else { name };
                Ok(repo.manifest_of(&repo.find_revision(name)?)?)
            };
            (tree(from)?, Some(tree(to)?))
        },
        Some(commit) => {
            let tree = repo.manifest_of(&repo.find_revision(commit)?)?;
            (tree, args.staged.then(|| repo.staged()).transpose()?)
        },
        None if args.staged => (repo.head_tree()?, Some(repo.staged()?)),
        None => (repo.staged()?, None),
    };

    let mut found = false;
    match &new {
        Some(new) => {
            for change in &TreeChanges::between(&old, new).0 {
                if selected(change.path) || change.from.is_some_and(&selected) {
                    found = true;
                    let version = |entry| match entry {
                        Some(entry) => Version::Recorded(entry),
                        None => Version::Missing,
                    };
                    print_file(
                        repo,
                        change.from.unwrap_or(change.path),
                        change.path,
                        &version(change.old),
                        &version(change.new),
                    )?;
                }
            }
        },
        None => {
            for path in repo.changed_files(&old)? {
                if selected(&path) {
                    found = true;
                    let before = match old.get(&path) {
                        Some(entry) => Version::Recorded(entry),
                        None => Version::Missing,
                    };
                    let present = repo.resolve_worktree_path(&path)?.is_file();
                    let after = if present {
                        Version::Working
                    } else {
                        Version::Missing
                    };
                    print_file(repo, &path, &path, &before, &after)?;
                }
            }
        },
    }
    if !found {
        println!("{}", style("No changes").dim());
    }
    Ok(())
}

fn print_file(
    repo: &Repository,
    old_path: &str,
    path: &str,
    old: &Version,
    new: &Version,
) -> Result<()> {
    println!("{} a/{old_path} b/{path}", style("diff --dits").cyan().bold());
    match (old, new) {
        (Version::Missing, _) => println!("{}", style("new file").green()),
        (_, Version::Missing) => println!("{}", style("deleted file").red()),
        _ if old_path != path => println!("{}", style("moved file").cyan()),
        _ => {},
    }
    if let Some(change) = mode_change(repo, path, old, new)? {
        println!("{}", style(change).yellow());
    }

    if let (Some(before), Some(after)) = (text(repo, old_path, old)?, text(repo, path, new)?) {
        print_lines(old_path, path, &before, &after);
    } else if !same_content(repo, path, old, new)? {
        let size = |path: &str, version: &Version| -> Result<Option<u64>> {
            Ok(match version {
                Version::Missing => None,
                Version::Recorded(entry) => Some(entry.size),
                Version::Working => Some(fs::metadata(repo.resolve_worktree_path(path)?)?.len()),
            })
        };
        let sizes = match (size(old_path, old)?, size(path, new)?) {
            (Some(old), Some(new)) => format_size_change(new, old),
            (Some(size), None) | (None, Some(size)) => format_bytes(size),
            (None, None) => String::new(),
        };
        println!("{} {sizes}", style("Binary content differs:").yellow());
    }
    println!();
    Ok(())
}

/// The content of a version, if it can be compared line by line.
fn text(repo: &Repository, path: &str, version: &Version) -> Result<Option<Vec<u8>>> {
    let content = match version {
        Version::Missing => Vec::new(),
        Version::Recorded(entry) => {
            // Media is not worth loading just to find out that it is not text.
            let small = entry.size <= 64 * 1024 && entry.mp4_metadata.is_none();
            if entry.size > LARGEST_TEXT || !(small || entry.storage == StorageStrategy::GitText) {
                return Ok(None);
            }
            repo.reconstruct_entry_bytes(entry)
                .with_context(|| format!("reading '{path}'"))?
        },
        Version::Working => {
            let mut file = File::open(repo.resolve_worktree_path(path)?)?;
            if file.metadata()?.len() > LARGEST_TEXT {
                return Ok(None);
            }
            let mut content = Vec::new();
            (&mut file).take(8 * 1024).read_to_end(&mut content)?;
            if content.contains(&0) {
                return Ok(None);
            }
            file.read_to_end(&mut content)?;
            content
        },
    };
    let binary = content.iter().take(8 * 1024).any(|byte| *byte == 0);
    Ok((!binary).then_some(content))
}

fn same_content(repo: &Repository, path: &str, old: &Version, new: &Version) -> Result<bool> {
    Ok(match (old, new) {
        (Version::Recorded(old), Version::Recorded(new)) => old.content_hash == new.content_hash,
        (Version::Recorded(old), Version::Working) => {
            let mut file = File::open(repo.resolve_worktree_path(path)?)?;
            if file.metadata()?.len() != old.size {
                return Ok(false);
            }
            let mut hasher = Hasher::new();
            let mut buffer = vec![0; 1024 * 1024];
            loop {
                match file.read(&mut buffer)? {
                    0 => break,
                    count => hasher.update(&buffer[..count]),
                };
            }
            hasher.finalize() == old.content_hash
        },
        _ => false,
    })
}

fn mode_change(
    repo: &Repository,
    path: &str,
    old: &Version,
    new: &Version,
) -> Result<Option<&'static str>> {
    let executable = |version: &Version| -> Result<Option<bool>> {
        Ok(match version {
            Version::Missing => None,
            Version::Recorded(entry) => Some(entry.mode == FileMode::Executable),
            Version::Working => repo.is_file_executable(path)?,
        })
    };
    Ok(match (executable(old)?, executable(new)?) {
        (Some(false), Some(true)) => Some("now executable"),
        (Some(true), Some(false)) => Some("no longer executable"),
        _ => None,
    })
}

fn print_lines(old_path: &str, path: &str, old: &[u8], new: &[u8]) {
    if old == new {
        return;
    }
    // Text in other encodings is shown as well as possible.
    let (before, after) = (String::from_utf8_lossy(old), String::from_utf8_lossy(new));
    if before == after {
        println!("{}", style("Only characters that are not valid UTF-8 differ").yellow());
        return;
    }
    println!("{}", style(format!("--- a/{old_path}")).red());
    println!("{}", style(format!("+++ b/{path}")).green());
    let diff = TextDiff::configure()
        .timeout(PATIENCE)
        .diff_lines(before.as_ref(), after.as_ref());
    for hunk in diff.unified_diff().context_radius(3).iter_hunks() {
        println!("{}", style(hunk.header()).cyan());
        for change in hunk.iter_changes() {
            let line = change.value();
            let line = line.strip_suffix('\n').unwrap_or(line);
            match change.tag() {
                ChangeTag::Delete => println!("{}", style(format!("-{line}")).red()),
                ChangeTag::Insert => println!("{}", style(format!("+{line}")).green()),
                ChangeTag::Equal => println!(" {line}"),
            }
            if change.missing_newline() {
                println!("\\ No newline at end of file");
            }
        }
    }
}
