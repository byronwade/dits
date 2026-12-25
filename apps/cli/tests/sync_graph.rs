//! End-to-end verified graph exchange. No external network is required.
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use assert_cmd::Command;
use axum::{routing::get, Router};
use dits::{
    core::Hash,
    store::{remote_server::RepoServer, Peer, ReceiveMode, Repository},
};
use dits_core::recipe::{Edit, Transform};
use tempfile::TempDir;

fn changes(size: usize) -> Vec<u8> {
    let mut seed = 783921u32;
    (0..size)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect()
}

fn pair() -> (TempDir, Repository, Repository) {
    let folder = TempDir::new().unwrap();
    let open = |name: &str| {
        let dir = folder.path().join(name);
        fs::create_dir(&dir).unwrap();
        Repository::init(&dir).unwrap()
    };
    let (s, d) = (open("source"), open("destination"));
    (folder, s, d)
}

fn record(repo: &Repository, bytes: &[u8]) -> Hash {
    fs::write(repo.work_dir().join("master.raw"), bytes).unwrap();
    fs::write(repo.work_dir().join("note.txt"), b"shared text\n").unwrap();
    repo.add(".").unwrap();
    repo.commit("version").unwrap().hash
}

fn object(repo: &Repository, kind: &str, hash: Hash) -> PathBuf {
    let hex = hash.to_hex();
    repo.dits_dir()
        .join("objects")
        .join(kind)
        .join(&hex[..2])
        .join(&hex[2..])
}

fn snapshot(repo: &Repository) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    walkdir::WalkDir::new(repo.work_dir())
        .into_iter()
        .map(Result::unwrap)
        .filter(|e| e.file_type().is_file())
        .map(|e| (e.path().to_owned(), fs::read(e.path()).unwrap()))
        .collect()
}

async fn serve(router: Router) -> String {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
    format!("http://{address}")
}

#[tokio::test]
async fn a_remote_grade_transfers_only_the_new_program_tree_and_commit() {
    let (temp, source, dest) = pair();
    let raw = changes(1_100_040);
    let first = record(&source, &raw);
    let api = Arc::new(RepoServer::new(temp.path().to_owned())).router();
    let remote = Peer::http(&format!("{}/repos/source/", serve(api).await)).unwrap();
    let initial = dest
        .receive(&remote, "main", "main", ReceiveMode::Advance, None)
        .await
        .unwrap();
    assert_eq!(initial.text_bytes, 12);
    assert_eq!(initial.chunk_bytes, raw.len() as u64);
    assert_eq!(fs::read(dest.work_dir().join("note.txt")).unwrap(), b"shared text\n");
    let mut edit = Edit::source(
        source.load_commit(&first).unwrap().manifest,
        "master.raw".into(),
        raw.len() as u64,
    );
    edit.transform = Transform::Add { delta: 23, period: 1, active: 1 };
    let (commit, entry) = source
        .commit_edit(first, "color/sunset", edit, "grade")
        .unwrap();
    let before = snapshot(&dest);
    let plan = dest
        .receive(&remote, "color/sunset", "review", ReceiveMode::Plan, None)
        .await
        .unwrap();
    assert_eq!(before, snapshot(&dest));
    assert!(dest
        .receive(&remote, "color/sunset", "review", ReceiveMode::Advance, Some(1))
        .await
        .is_err());
    assert_eq!(before, snapshot(&dest));
    let update = dest
        .receive(&remote, "color/sunset", "review", ReceiveMode::Advance, Some(plan.bytes))
        .await
        .unwrap();
    assert!(update.ref_updated);
    assert_eq!(update.head, commit.hash.to_hex());
    assert_eq!(update.copied, 3);
    assert_eq!(update.bytes, plan.bytes);
    assert_eq!(update.chunk_bytes, entry.chunks[0].size);
    assert!(update.chunk_bytes < 128);
    assert!(update.http_body_bytes > update.bytes && update.http_body_bytes < update.bytes + 128);
    assert_eq!(update.text_bytes, 0);
    assert_eq!(dest.head().unwrap(), Some(first));
    assert!(fs::read(dest.work_dir().join("master.raw")).unwrap() == raw);
    assert!(
        dest.reconstruct_entry_bytes(&entry).unwrap()
            == raw.iter().map(|b| b.saturating_add(23)).collect::<Vec<_>>()
    );
    let none = dest
        .receive(&remote, "color/sunset", "review", ReceiveMode::Advance, Some(0))
        .await
        .unwrap();
    assert_eq!((none.copied, none.bytes, none.ref_updated), (0, 0, false));
    assert_eq!(none.http_body_bytes, update.http_body_bytes - update.bytes);
    // Restore a missing dependency, even on an already current branch.
    fs::remove_file(object(&dest, "chunks", entry.chunks[0].hash)).unwrap();
    let repair = dest
        .receive(&remote, "color/sunset", "review", ReceiveMode::Advance, None)
        .await
        .unwrap();
    assert_eq!((repair.copied, repair.bytes), (1, entry.chunks[0].size));
    assert!(!repair.ref_updated);
}

#[tokio::test]
async fn a_dirty_receiver_refuses_publication_and_then_resumes_without_copying_again() {
    let (_temp, src, dst) = pair();
    let mut data = changes(100_000);
    let old = record(&src, &data);
    let peer = Peer::Local(&src);
    dst.receive(&peer, "main", "main", ReceiveMode::Advance, None)
        .await
        .unwrap();
    let file = dst.work_dir().join("master.raw");
    fs::write(&file, b"do not lose me").unwrap();
    let original = data.clone();
    data[8641] ^= 1;
    let new = record(&src, &data);
    assert!(dst
        .receive(&peer, "main", "main", ReceiveMode::Advance, None)
        .await
        .is_err());
    assert_eq!(dst.head().unwrap(), Some(old));
    assert_eq!(fs::read(&file).unwrap(), b"do not lose me");
    fs::write(&file, original).unwrap();
    let retried = dst
        .receive(&peer, "main", "main", ReceiveMode::Advance, Some(0))
        .await
        .unwrap();
    assert_eq!(dst.head().unwrap(), Some(new));
    assert_eq!(retried.bytes, 0);
    #[cfg(unix)]
    assert_eq!(retried.patched_bytes, 1);
    assert!(fs::read(&file).unwrap() == data);
}

#[tokio::test]
async fn corruption_stops_publication_and_retries_use_already_verified_objects() {
    let (_temp, src, dst) = pair();
    let data = changes(350_000);
    let head = record(&src, &data);
    let peer = Peer::Local(&src);
    let tree = src.head_tree().unwrap();
    let id = tree.get("master.raw").unwrap().chunks.last().unwrap().hash;
    let input = object(&src, "chunks", id);
    let mut part = fs::read(&input).unwrap();
    part[0] ^= 1;
    fs::write(&input, &part).unwrap();
    assert!(dst
        .receive(&peer, "main", "main", ReceiveMode::Advance, None)
        .await
        .is_err());
    assert!(dst.head().unwrap().is_none());
    assert!(!dst.work_dir().join("master.raw").exists());
    part[0] ^= 1;
    fs::write(&input, &part).unwrap();
    let retried = dst
        .receive(&peer, "main", "main", ReceiveMode::Advance, None)
        .await
        .unwrap();
    assert!(retried.skipped >= 2);
    assert_eq!(dst.head().unwrap(), Some(head));
    part[0] ^= 1;
    let bad = object(&dst, "chunks", id);
    fs::write(&bad, &part).unwrap();
    assert!(dst
        .receive(&peer, "main", "main", ReceiveMode::Advance, None)
        .await
        .is_err());
    assert_eq!(fs::read(bad).unwrap(), part);
}

#[tokio::test]
async fn incompatible_server_or_wrong_object_never_writes_unverified_bytes() {
    let (_folder, src, dst) = pair();
    let hash = record(&src, &changes(512));
    let before = snapshot(&dst);
    for version in [1, 2] {
        let router = Router::new()
            .route(
                "/v1/branch",
                get(move || async move {
                    axum::Json(
                        serde_json::json!({"protocol":version,"recipe":1,"head":hash.to_hex()}),
                    )
                }),
            )
            .route("/v1/commits/:id", get(|| async { b"incorrect commit" }));
        let peer = Peer::http(&serve(router).await).unwrap();
        assert!(dst
            .receive(&peer, "main", "main", ReceiveMode::Advance, None)
            .await
            .is_err());
        assert_eq!(snapshot(&dst), before);
    }
}

#[test]
fn cli_push_pull_and_fetch_objects_use_the_root_and_leave_private_files_behind() {
    let (_folder, src, dst) = pair();
    let mut data = changes(75_000);
    let head = record(&src, &data);
    let nested = dst.work_dir().join("sub");
    fs::create_dir(&nested).unwrap();
    let run = |dir: &Path, args: &[&str]| {
        let mut cmd = Command::cargo_bin("dits").unwrap();
        cmd.current_dir(dir).args(args).assert().success();
    };
    let url = src.work_dir().to_str().unwrap();
    fs::write(src.dits_dir().join("objects/git/hooks/private"), "not an object").unwrap();
    run(&nested, &["fetch-objects", url]);
    assert!(dst.head().unwrap().is_none());
    assert!(!dst.dits_dir().join("objects/git/hooks/private").exists());
    assert!(!nested.join(".dits").exists());
    run(&nested, &["remote", "add", "origin", url]);
    run(&nested, &["sync", "origin", "main", "--json", "--max-bytes", "0"]);
    assert_eq!(dst.head().unwrap(), Some(head));
    data[300] ^= 1;
    let second = record(&src, &data);
    run(&nested, &["pull", "origin", "main"]);
    assert_eq!(dst.head().unwrap(), Some(second));
    data[500] ^= 1;
    let third = record(&src, &data);
    run(src.work_dir(), &["remote", "add", "peer", dst.work_dir().to_str().unwrap()]);
    run(src.work_dir(), &["push", "peer", "main"]);
    assert_eq!(dst.head().unwrap(), Some(third));
    assert!(fs::read(dst.work_dir().join("master.raw")).unwrap() == data);
}
