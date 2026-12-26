//! Versioned, receiver-driven object reads. A peer can name a branch and
//! serve typed objects. It cannot choose a destination filename or send
//! executable Git configuration, hooks, packs or unverified partial files.

use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};

use super::{validate_ref_name, GitTextEngine, ObjectStore, ObjectType, Repository};
use crate::core::Hash;

pub(crate) const PROTOCOL: u32 = 1;
// Capability generation, independent of the binary recipe envelope.
// Generation two adds bounded history fusion and kind-4 reapplication.
// An older receiver rejects this at the tip before ingesting objects.
const RECIPE_GENERATION: u32 = 10;
const MAX_HEADER: u64 = 4096;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Tip {
    protocol: u32,
    recipe:   u32,
    head:     String,
}

impl Tip {
    pub(super) fn local(repo: &Repository, name: &str) -> Result<Self> {
        validate_ref_name(name)?;
        ensure!(name.len() <= 4096, "branch name too long");
        let hash = if name == "HEAD" {
            repo.head()?
        } else {
            repo.refs().get_branch(name)?
        }
        .with_context(|| format!("no commit on source branch '{name}'"))?;
        Ok(Self { protocol: PROTOCOL, recipe: RECIPE_GENERATION, head: hash.to_hex() })
    }

    fn parse(&self) -> Result<Hash> {
        ensure!(
            self.protocol == PROTOCOL && (1..=RECIPE_GENERATION).contains(&self.recipe),
            "incompatible sync or recipe version"
        );
        let hash = Hash::from_hex(&self.head)?;
        ensure!(hash.to_hex() == self.head, "noncanonical head");
        Ok(hash)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Payload {
    Cas(ObjectType, Hash),
    Text(git2::Oid),
}

impl Payload {
    pub(super) fn parse(kind: &str, id: &str) -> Result<Self> {
        let class = match kind {
            "chunks" => ObjectType::Chunk,
            "manifests" => ObjectType::Manifest,
            "commits" => ObjectType::Commit,
            "blobs" => ObjectType::Blob,
            "text" => return Self::text(id),
            _ => bail!("unsupported object kind"),
        };
        let hash = Hash::from_hex(id)?;
        ensure!(id == hash.to_hex(), "malformed object ID");
        Ok(Self::Cas(class, hash))
    }

    pub(super) fn text(id: &str) -> Result<Self> {
        let oid = GitTextEngine::parse_oid(id)?;
        ensure!(id == oid.to_string(), "noncanonical Git blob ID");
        Ok(Self::Text(oid))
    }

    pub(super) fn limit(self) -> u64 {
        match self {
            Self::Cas(kind, _) => kind.byte_limit(),
            Self::Text(_) => 32 << 20,
        }
    }

    fn kind(self) -> &'static str {
        match self {
            Self::Cas(kind, _) => kind.dir_name(),
            Self::Text(_) => "text",
        }
    }

    fn id(self) -> String {
        match self {
            Self::Cas(_, hash) => hash.to_hex(),
            Self::Text(oid) => oid.to_string(),
        }
    }

    pub(super) fn present(self, repo: &Repository) -> Result<bool> {
        Ok(match self {
            Self::Cas(ObjectType::Chunk, id) => repo.objects().has_chunk(&id),
            Self::Cas(kind, id) => repo.objects().has(kind, &id),
            Self::Text(id) => repo.text_engine()?.has_blob(id),
        })
    }

    pub(super) fn read(self, repo: &Repository) -> Result<Vec<u8>> {
        ensure!(
            !repo.objects().encryption_enabled(),
            "plaintext sync of encrypted repositories is disabled"
        );
        Ok(match self {
            Self::Cas(kind, id) => repo.objects().export(kind, &id)?,
            Self::Text(id) => repo.text_engine()?.read_blob(id)?,
        })
    }

    pub(super) fn verify(self, bytes: &[u8]) -> Result<()> {
        ensure!(bytes.len() as u64 <= self.limit(), "object is too large");
        match self {
            Self::Cas(kind, id) => ObjectStore::validate_payload(kind, &id, bytes)?,
            Self::Text(id) => ensure!(
                git2::Oid::hash_object(git2::ObjectType::Blob, bytes)? == id,
                "incorrect Git blob ID"
            ),
        }
        Ok(())
    }

    pub(super) fn store(self, repo: &Repository, bytes: &[u8]) -> Result<()> {
        match self {
            Self::Cas(kind, id) => {
                repo.objects().import(kind, &id, bytes)?;
            },
            Self::Text(id) => {
                self.verify(bytes)?;
                ensure!(
                    repo.text_engine()?.store_blob(bytes)? == id,
                    "stored Git text has the wrong ID"
                );
            },
        }
        Ok(())
    }
}

pub enum Peer<'a> {
    Local(&'a Repository),
    Http { base: Url, client: Client },
}

impl Peer<'_> {
    pub fn http(address: &str) -> Result<Self> {
        let base = Url::parse(address)?;
        ensure!(
            matches!(base.scheme(), "https" | "http")
                && base.has_host()
                && base.username().is_empty()
                && base.password().is_none()
                && base.fragment().is_none()
                && base.query().is_none(),
            "expected a repository HTTP(S) URL without credentials, query or fragment"
        );
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(120))
            .build()?;
        Ok(Self::Http { base, client })
    }

    fn endpoint(base: &Url, segments: &[&str]) -> Result<Url> {
        let mut url = base.clone();
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid base URL"))?
            .pop_if_empty()
            .push("v1")
            .extend(segments);
        Ok(url)
    }

    pub(super) async fn tip(&self, branch: &str) -> Result<(Hash, u64)> {
        validate_ref_name(branch)?;
        ensure!(branch.len() <= 4096, "branch name too long");
        match self {
            Self::Local(repo) => Ok((Tip::local(repo, branch)?.parse()?, 0)),
            Self::Http { base, client } => {
                let mut url = Self::endpoint(base, &["branch"])?;
                url.query_pairs_mut().append_pair("name", branch);
                let bytes = bounded(client.get(url), MAX_HEADER).await?;
                let tip: Tip = serde_json::from_slice(&bytes)?;
                Ok((tip.parse()?, bytes.len() as u64))
            },
        }
    }

    pub(super) async fn object(&self, key: Payload, budget: u64) -> Result<Vec<u8>> {
        let max = key.limit().min(budget);
        let bytes = match self {
            Self::Local(repo) => key.read(repo)?,
            Self::Http { base, client } => {
                let url = Self::endpoint(base, &[key.kind(), &key.id()])?;
                let bytes = bounded(client.get(url), max).await?;
                key.verify(&bytes)?;
                bytes
            },
        };
        ensure!(bytes.len() as u64 <= max, "object exceeds the remaining transfer budget");
        Ok(bytes)
    }

    /// Size of a structural object whose length is not in the manifest.
    pub(super) async fn length(&self, key: Payload) -> Result<u64> {
        let size = match self {
            Self::Local(repo) => key.read(repo)?.len() as u64,
            Self::Http { base, client } => {
                let url = Self::endpoint(base, &[key.kind(), &key.id()])?;
                let response = client.head(url).send().await?;
                ensure!(response.status() == StatusCode::OK, "object unavailable");
                response
                    .headers()
                    .get(reqwest::header::CONTENT_LENGTH)
                    .context("missing Content-Length")?
                    .to_str()?
                    .parse()?
            },
        };
        ensure!(size <= key.limit(), "oversized object");
        Ok(size)
    }
}

async fn bounded(request: reqwest::RequestBuilder, max: u64) -> Result<Vec<u8>> {
    let mut response = request.send().await?;
    ensure!(response.status() == StatusCode::OK, "sync request failed ({})", response.status());
    let expected = response
        .content_length()
        .context("v1 requires Content-Length")?;
    ensure!(expected <= max, "object exceeds size or transfer limit ({expected} > {max})");
    let mut body = Vec::with_capacity(expected.min(4 << 20) as usize);
    while let Some(chunk) = response.chunk().await? {
        ensure!(chunk.len() <= expected as usize - body.len(), "response exceeded declared length");
        body.extend_from_slice(&chunk);
    }
    ensure!(body.len() as u64 == expected, "truncated response");
    Ok(body)
}

#[cfg(test)]
mod tip_compatibility {
    use super::*;
    #[test]
    fn read_old_and_current_but_reject_unknown_program_generations() {
        for (generation, allowed) in [
            (0, false),
            (1, true),
            (2, true),
            (3, true),
            (4, true),
            (8, true),
            (9, true),
            (RECIPE_GENERATION, true),
            (RECIPE_GENERATION + 1, false),
        ] {
            let t = Tip { protocol: PROTOCOL, recipe: generation, head: Hash::ZERO.to_hex() };
            assert_eq!(t.parse().is_ok(), allowed);
        }
    }
}
