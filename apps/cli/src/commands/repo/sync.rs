//! A receiver fast-forwards one branch. No remote write service is required.
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};

use crate::store::{Peer, ReceiveMode, RemoteStore, RemoteType, Repository, SyncReport};

pub(crate) fn configured(repo: &Repository, name: &str, push: bool) -> Result<RemoteType> {
    let remotes = RemoteStore::open(repo.dits_dir())?;
    let remote = remotes
        .get(name)
        .with_context(|| format!("Remote '{name}' not found"))?;
    Ok(RemoteType::parse(if push { remote.push_url() } else { &remote.url }))
}

pub(crate) fn local(repo: &Repository, path: &Path) -> Result<Repository> {
    let root = if path.is_absolute() {
        path.to_path_buf()
    } else {
        repo.work_dir().join(path)
    };
    open_root(root)
}

pub(crate) fn open_root(root: PathBuf) -> Result<Repository> {
    let root = root.canonicalize()?;
    ensure!(root.join(".dits").try_exists()?, "expected the root of a Dits repository");
    let other = Repository::open_read_only(&root)?;
    ensure!(other.work_dir() == root, "the given path is not the repository root");
    Ok(other)
}

pub(crate) fn selected(repo: &Repository, branch: Option<&str>) -> Result<String> {
    branch
        .map(str::to_string)
        .or(repo.current_branch()?)
        .context("specify a branch while HEAD is detached")
}

pub(crate) fn report(result: &SyncReport, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(result)?);
        return Ok(());
    }
    let action = if result.dry_run {
        "Would transfer"
    } else {
        "Transferred"
    };
    println!(
        "{action} {} object(s), {} bytes. Reused {} unique object(s).",
        result.copied, result.bytes, result.skipped
    );
    if result.http_body_bytes > 0 {
        println!(
            "HTTP response bodies including the branch lookup, {} bytes",
            result.http_body_bytes
        );
    }
    if result.built_index_bytes > 0 {
        println!("Built {} bytes of local verification indexes.", result.built_index_bytes);
    }
    if let Some(base) = &result.trusted_base {
        println!(
            "Trusted verified base {base}. Reused {} unchanged entries.",
            result.reused_entries
        );
        if result.indexed_files > 0 {
            println!(
                "Authenticated {} file(s) by index, replayed {} bytes across old and new blocks.",
                result.indexed_files, result.indexed_read_bytes
            );
        }
        if !result.dry_run {
            println!("Replayed {} additional file bytes in full.", result.verified_file_bytes);
        }
    }
    if result.patched_files > 0 {
        println!(
            "Updated {} file(s) in place, {} bytes written to media",
            result.patched_files, result.patched_bytes
        );
    }
    if let Some(branch) = &result.branch {
        if result.dry_run {
            println!(
                "Plan for {branch} at {}. No objects, files or references changed.",
                result.head
            );
        } else if result.ref_updated {
            println!("Advanced {branch} to {}", result.head);
        } else {
            println!("{branch} is up to date at {}", result.head);
        }
    } else {
        println!("Received graph at {}. References and working files unchanged.", result.head);
    }
    Ok(())
}

#[derive(Default)]
pub struct SyncOptions<'a> {
    pub into:        Option<&'a str>,
    pub force:       bool,
    pub dry_run:     bool,
    pub build_index: bool,
    pub index_hevc:  &'a [String],
    pub incremental: bool,
    pub indexed:     bool,
    pub max_bytes:   Option<u64>,
    pub json:        bool,
}

pub async fn sync(remote_name: &str, branch: Option<&str>, opts: SyncOptions<'_>) -> Result<()> {
    let SyncOptions {
        into,
        force,
        dry_run,
        build_index,
        index_hevc,
        incremental,
        indexed,
        max_bytes,
        json,
    } = opts;
    ensure!(!force, "forced updates are unsupported. Sync into a new branch and merge explicitly");
    let repo = Repository::open_read_only(Path::new("."))?;
    let branch = selected(&repo, branch)?;
    let into = into.unwrap_or(&branch);
    let source;
    let peer = match configured(&repo, remote_name, false)? {
        RemoteType::Local(path) => {
            source = local(&repo, &path)?;
            Peer::Local(&source)
        },
        RemoteType::Http(url) => Peer::http(&url)?,
        _ => bail!("use a repository path or a trusted Dits HTTP(S) endpoint"),
    };
    let mode = if indexed || incremental {
        ReceiveMode::Incremental { indexed, plan: dry_run }
    } else if dry_run {
        ReceiveMode::Plan
    } else if build_index {
        ReceiveMode::BuildIndex
    } else {
        ReceiveMode::Advance
    };
    let result = repo
        .receive_with_fields(&peer, &branch, into, mode, max_bytes, index_hevc)
        .await?;
    report(&result, json)
}
