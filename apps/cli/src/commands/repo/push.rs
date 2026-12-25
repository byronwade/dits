//! Push one branch to a local receiver under its own publication lock.
use std::path::Path;

use anyhow::{bail, ensure, Result};

use super::sync::{configured, local, report, selected};
use crate::store::{Peer, ReceiveMode, RemoteType, Repository};

pub async fn push(
    remote_name: Option<&str>,
    branch: Option<&str>,
    force: bool,
    all: bool,
) -> Result<()> {
    ensure!(!force && !all, "push supports a single fast-forward only");
    let source = Repository::open_read_only(Path::new("."))?;
    let branch = selected(&source, branch)?;
    let RemoteType::Local(path) = configured(&source, remote_name.unwrap_or("origin"), true)?
    else {
        bail!(
            "network push is disabled. Run sync on the receiver against a trusted read-only server"
        );
    };
    let receiver = local(&source, &path)?;
    let stats = receiver
        .receive(&Peer::Local(&source), &branch, &branch, ReceiveMode::Advance, None)
        .await?;
    report(&stats, false)
}
