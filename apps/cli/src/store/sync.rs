//! Backwards-compatible entry points for an additive transfer. Only verified
//! objects reachable from the sender's HEAD are imported. No peer-provided
//! path is ever joined onto a local directory. See Repository::receive for
//! named branches, byte budgets and fast-forward transactions.

use std::{io, path::Path};

use anyhow::{ensure, Context, Result};

use super::{Peer, ReceiveMode, Repository, SyncReport};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TransferStats {
    pub copied:  usize,
    pub skipped: usize,
    /// Uncompressed object body bytes, excluding the branch handshake.
    pub bytes:   u64,
}

impl From<SyncReport> for TransferStats {
    fn from(report: SyncReport) -> Self {
        Self {
            copied:  report.copied as usize,
            skipped: report.skipped as usize,
            bytes:   report.bytes,
        }
    }
}

fn open(dits: &Path) -> Result<Repository> {
    let absolute = dits.canonicalize()?;
    ensure!(dits.symlink_metadata()?.is_dir(), "expected a real repository metadata directory");
    let repo = Repository::open_read_only(absolute.parent().context("missing working tree")?)?;
    ensure!(repo.dits_dir() == absolute, "wrong repository root");
    Ok(repo)
}

/// Synchronous convenience for local stores. Keep the executor separate
/// when this API is called from inside an existing async runtime.
pub fn transfer_objects(src_dits: &Path, dst_dits: &Path) -> io::Result<TransferStats> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| -> Result<TransferStats> {
                let src = open(src_dits)?;
                let dst = open(dst_dits)?;
                let runtime = tokio::runtime::Builder::new_current_thread().build()?;
                Ok(runtime
                    .block_on(dst.receive(
                        &Peer::Local(&src),
                        "HEAD",
                        "",
                        ReceiveMode::Objects,
                        None,
                    ))?
                    .into())
            })
            .join()
            .map_err(|_| io::Error::other("object transfer worker stopped"))?
            .map_err(io::Error::other)
    })
}

pub async fn transfer_objects_http(base_url: &str, dst_dits: &Path) -> Result<TransferStats> {
    let dst = open(dst_dits)?;
    Ok(dst
        .receive(&Peer::http(base_url)?, "HEAD", "", ReceiveMode::Objects, None)
        .await?
        .into())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use axum::{routing::get, Router};
    use tempfile::tempdir;

    use super::*;
    use crate::store::{peer::Payload, remote_server::RepoServer};

    fn pair() -> (tempfile::TempDir, Repository, Repository) {
        let root = tempdir().unwrap();
        let setup = |name: &str| {
            let path = root.path().join(name);
            fs::create_dir(&path).unwrap();
            Repository::init(&path).unwrap()
        };
        let src = setup("source");
        let dst = setup("dest");
        fs::write(src.work_dir().join("frame.raw"), [17u8; 5000]).unwrap();
        src.add(".").unwrap();
        src.commit("original").unwrap();
        (root, src, dst)
    }

    async fn serve(router: Router) -> String {
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
        format!("http://{address}")
    }

    #[test]
    fn transfers_only_missing_objects_and_is_free_on_resync() {
        let (_temp, src, dst) = pair();
        let first = transfer_objects(src.dits_dir(), dst.dits_dir()).unwrap();
        assert_eq!(first.copied, 3);
        assert!(first.bytes > 5000);
        let second = transfer_objects(src.dits_dir(), dst.dits_dir()).unwrap();
        assert_eq!(second, TransferStats { copied: 0, skipped: 3, bytes: 0 });
        assert!(dst.head().unwrap().is_none());
        assert!(!dst.work_dir().join("frame.raw").exists());
    }

    #[test]
    fn is_additive_never_overwrites_destination() {
        let (_temp, src, dst) = pair();
        transfer_objects(src.dits_dir(), dst.dits_dir()).unwrap();
        let tip = src.head().unwrap().unwrap().to_hex();
        let target = dst
            .dits_dir()
            .join("objects/commits")
            .join(&tip[..2])
            .join(&tip[2..]);
        fs::write(&target, "EXISTING").unwrap();
        assert!(transfer_objects(src.dits_dir(), dst.dits_dir()).is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "EXISTING");
    }

    #[test]
    fn validate_accepts_only_canonical_ids_and_known_types() {
        for key in ["chunks", "manifests", "commits", "blobs", "text"] {
            let len = if key == "text" { 40 } else { 64 };
            assert!(Payload::parse(key, &"a".repeat(len)).is_ok());
            for case in ["a".repeat(len - 1), "B".repeat(len), ".".repeat(len), "a".repeat(len + 1)]
            {
                assert!(Payload::parse(key, &case).is_err());
            }
        }
        assert!(Payload::parse("git", &"a".repeat(64)).is_err());
        assert!(Payload::parse("text", "a").is_err());
    }

    #[test]
    fn validate_rejects_traversal_and_unsafe_paths() {
        for input in [
            "",
            "../x",
            "/absolute",
            "C:/file",
            "foo:stream",
            "a/../b",
            "\\\\server\\share",
            "git/hooks/hook",
            "a\0b",
            "..\\file",
            "a//b",
            "COM1",
            "/etc/passwd",
        ] {
            assert!(Payload::parse(input, &"1".repeat(64)).is_err());
            assert!(Payload::parse("chunks", input).is_err());
        }
    }

    async fn rejects_path_list(entry: &'static str) {
        let (_temp, _src, dst) = pair();
        let fake = Router::new()
            .route("/object-list", get(move || async move { entry }))
            .route("/object/*path", get(|| async { "untrusted" }));
        let url = serve(fake).await;
        assert!(transfer_objects_http(&url, dst.dits_dir()).await.is_err());
        assert_eq!(dst.objects().count_objects().unwrap(), (0, 0, 0));
        assert!(!dst.work_dir().join("outside").exists());
    }

    #[tokio::test]
    async fn http_rejects_malicious_object_list_entry_and_creates_nothing_outside_store() {
        rejects_path_list("../../outside\n").await;
    }

    #[tokio::test]
    async fn http_rejects_absolute_object_path() {
        rejects_path_list("/etc/cron.d/evil\n").await;
    }

    #[tokio::test]
    async fn http_rejects_windows_style_object_path_on_unix() {
        rejects_path_list("..\\..\\outside\n").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn http_rejects_symlinked_ancestor_escaping_the_store() {
        let (root, _src, dst) = pair();
        let path = dst.dits_dir().join("objects/chunks");
        let escape = tempdir().unwrap();
        fs::remove_dir(&path).unwrap();
        std::os::unix::fs::symlink(escape.path(), path).unwrap();
        let url = serve(std::sync::Arc::new(RepoServer::new(root.path().into())).router()).await;
        assert!(transfer_objects_http(&format!("{url}/repos/source"), dst.dits_dir())
            .await
            .is_err());
        assert_eq!(fs::read_dir(escape.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn http_transfers_verified_objects_and_reuses_them() {
        let (root, _src, dst) = pair();
        let url = serve(std::sync::Arc::new(RepoServer::new(root.path().into())).router()).await;
        let url = format!("{url}/repos/source");
        let first = transfer_objects_http(&url, dst.dits_dir()).await.unwrap();
        assert_eq!(first.copied, 3);
        let second = transfer_objects_http(&url, dst.dits_dir()).await.unwrap();
        assert_eq!(second, TransferStats { copied: 0, skipped: 3, bytes: 0 });
    }
}
