//! Fetch HEAD's immutable dependencies without updating references.
use std::path::Path;

use anyhow::{bail, Result};

use crate::{
    commands::repo::sync::{open_root, report},
    store::{Peer, ReceiveMode, RemoteType, Repository},
};

pub async fn fetch_objects(source: &str) -> Result<()> {
    let repo = Repository::open_read_only(Path::new("."))?;
    let other;
    let peer = match RemoteType::parse(source) {
        RemoteType::Local(path) => {
            other = open_root(path)?;
            Peer::Local(&other)
        },
        RemoteType::Http(url) => Peer::http(&url)?,
        _ => bail!("use a local path or a trusted Dits HTTP(S) endpoint"),
    };
    let result = repo
        .receive(&peer, "HEAD", "", ReceiveMode::Objects, None)
        .await?;
    report(&result, false)
}
