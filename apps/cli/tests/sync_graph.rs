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

#[tokio::test]
async fn incremental_http_index_authenticates_the_tail_and_refuses_bad_proofs() {
    let (temp, source, dest) = pair();
    let mut raw = changes((8 << 20) + 587);
    let first = record(&source, &raw);
    let api = Arc::new(RepoServer::new(temp.path().to_owned())).router();
    let remote = Peer::http(&format!("{}/repos/source/", serve(api).await)).unwrap();
    let indexed = ReceiveMode::Incremental { indexed: true, plan: false };
    assert!(dest
        .receive(&remote, "main", "review", indexed, None)
        .await
        .is_err());
    dest.receive(&remote, "main", "review", ReceiveMode::Advance, None)
        .await
        .unwrap();
    let manifest = source.load_commit(&first).unwrap().manifest;
    let old = dest
        .load_manifest(&manifest)
        .unwrap()
        .remove("master.raw")
        .unwrap();
    let mut edit = Edit::source(manifest, old.path.clone(), old.size);
    edit.transform =
        Transform::Region { delta: 13, begin: 8 << 20, length: 83, period: 1, active: 1 };
    for sample in &mut raw[8 << 20..(8 << 20) + 83] {
        *sample = sample.saturating_add(13);
    }
    let (tip, target) = source
        .commit_edit(first, "shot", edit, "last frame")
        .unwrap();
    let plan = dest
        .receive(
            &remote,
            "shot",
            "review",
            ReceiveMode::Incremental { indexed: true, plan: true },
            None,
        )
        .await
        .unwrap();
    assert!(plan.dry_run && plan.copied == 3 && plan.reused_entries == 1);
    assert_eq!(plan.trusted_base, Some(first.to_hex()));
    assert!(dest
        .receive(&remote, "shot", "review", indexed, Some(plan.bytes - 1))
        .await
        .is_err());
    // Never silently fall back to a full scan if an explicit proof is
    // unavailable.
    assert!(dest
        .receive(&remote, "shot", "review", indexed, Some(plan.bytes))
        .await
        .is_err());
    assert_eq!(dest.refs().get_branch("review").unwrap(), Some(first));
    dest.build_verification_index(&old).unwrap();
    let cache = dest
        .dits_dir()
        .join("verification-v1")
        .join(old.content_hash.to_hex());
    let mut bytes = fs::read(&cache).unwrap();
    bytes[16] ^= 1;
    fs::write(&cache, &bytes).unwrap();
    assert!(dest
        .receive(&remote, "shot", "review", indexed, Some(0))
        .await
        .is_err());
    assert_eq!(dest.refs().get_branch("review").unwrap(), Some(first));
    bytes[16] ^= 1;
    fs::write(&cache, &bytes).unwrap();
    let result = dest
        .receive(&remote, "shot", "review", indexed, Some(0))
        .await
        .unwrap();
    assert_eq!(result.head, tip.hash.to_hex());
    assert_eq!(result.verified_file_bytes, 0);
    assert_eq!(result.indexed_files, 1);
    assert_eq!(result.indexed_read_bytes, 2 * 587);
    assert_eq!(result.indexed_file_bytes, old.size);
    assert!(result.ref_updated && dest.head().unwrap().is_none());
    assert!(dest.reconstruct_entry_bytes(&target).unwrap() == raw);
    let repeat = dest
        .receive(&remote, "shot", "review", indexed, Some(0))
        .await
        .unwrap();
    assert_eq!(repeat.indexed_read_bytes + repeat.verified_file_bytes + repeat.bytes, 0);
    assert!(dest
        .receive(&remote, "main", "review", indexed, None)
        .await
        .is_err());
}

#[tokio::test]
async fn indexed_sync_rejects_a_wrong_target_id_and_dense_edits() {
    let (_temp, source, dest) = pair();
    let raw = changes((4 << 20) + 1024);
    let first = record(&source, &raw);
    let remote = Peer::Local(&source);
    let full = dest
        .receive(&remote, "main", "review", ReceiveMode::BuildIndex, None)
        .await
        .unwrap();
    assert_eq!(full.built_index_bytes, 16 + 64);
    let manifest = source.load_commit(&first).unwrap().manifest;
    let mut tree = source.load_manifest(&manifest).unwrap();
    let old = tree.get("master.raw").unwrap();
    let indexed = ReceiveMode::Incremental { indexed: true, plan: false };
    let mut edit = Edit::source(manifest, old.path.clone(), old.size);
    edit.transform =
        Transform::Region { delta: 9, begin: 1234, length: 83, period: 1, active: 1 };
    let (_, mut target) = source
        .commit_edit(first, "local", edit.clone(), "shot")
        .unwrap();
    target.content_hash = old.content_hash;
    tree.add(target);
    let wrong = dits::Commit::new(
        Some(first),
        source.objects().store_manifest(&tree).unwrap(),
        "wrong digest",
        dits::Author::from_env(),
    );
    source.objects().store_commit(&wrong).unwrap();
    source.create_branch_at("wrong", &wrong.hash).unwrap();
    assert!(dest
        .receive(&remote, "wrong", "review", indexed, None)
        .await
        .is_err());
    edit.transform = Transform::Add { delta: -13, period: 1, active: 1 };
    source.commit_edit(first, "dense", edit, "grade").unwrap();
    assert!(dest
        .receive(&remote, "dense", "review", indexed, None)
        .await
        .is_err());
    assert_eq!(dest.refs().get_branch("review").unwrap(), Some(first));
    let strict_new = ReceiveMode::Incremental { indexed: false, plan: false };
    let dense = dest
        .receive(&remote, "dense", "review", strict_new, Some(0))
        .await
        .unwrap();
    assert_eq!(dense.verified_file_bytes, raw.len() as u64);
    assert_eq!(dense.reused_entries, 1);
    assert!(dense.ref_updated);
}

#[tokio::test]
async fn indexed_http_reuses_both_edits_and_verifies_each_intermediate_before_publication() {
    use dits::store::Combine;
    use dits_core::{
        recipe::{Patch, Recipe},
        Hasher,
    };
    let (temp, src, dst) = pair();
    let mut target = changes((8 << 20) + 123);
    let parent = record(&src, &target);
    let dir = Arc::new(RepoServer::new(temp.path().to_owned())).router();
    let http = Peer::http(&format!("{}/repos/source/", serve(dir).await)).unwrap();
    let name = "master.raw";
    let basis = src.load_commit(&parent).unwrap().manifest;
    let original = src.load_manifest(&basis).unwrap().remove(name).unwrap();
    src.build_verification_index(&original).unwrap();
    dst.receive(&http, "main", "review", ReceiveMode::BuildIndex, None)
        .await
        .unwrap();
    dst.create_branch_at("all", &parent).unwrap();
    let mut l = Edit::source(basis, name.into(), original.size);
    l.transform = Transform::Region { delta: 17, begin: 0, length: 33991, period: 1, active: 1 };
    for x in &mut target[..33991] {
        *x = x.saturating_add(17);
    }
    let mut r = Edit::source(basis, name.into(), original.size);
    r.patches
        .push(Patch { at: 6 << 20, remove: 1 << 20, data: vec![0x53; 1 << 20] });
    target[6 << 20..7 << 20].fill(0x53);
    let first = src
        .commit_indexed_edit(parent, "one", l, "one")
        .unwrap()
        .0
        .hash;
    let (second, input) = src.commit_indexed_edit(parent, "two", r, "two").unwrap();
    let old = snapshot(&src);
    let req = |branch| Combine {
        left: first,
        right: second.hash,
        branch,
        path: name,
        indexed: true,
        unit: None,
        commute: false,
        message: "two edits",
    };
    assert!(src.combine(req(None)).unwrap().accepted);
    assert!(old == snapshot(&src));
    let summary = src.combine(req(Some("joined"))).unwrap();
    assert!(summary.accepted);
    assert!(summary.recipe_bytes < 100);
    assert_eq!(summary.blake3, Some(Hasher::hash(&target).to_hex()));
    let join = src.find_revision("joined").unwrap();
    let composed = src.manifest_of(&join).unwrap().remove(name).unwrap();
    let Some(Recipe::Reapply(op)) = src.recipe(&composed).unwrap() else {
        panic!()
    };
    assert_eq!(op.operation, input.chunks[0].hash);
    let fast = ReceiveMode::Incremental { indexed: true, plan: false };
    let start = dst
        .receive(&http, "one", "review", fast, None)
        .await
        .unwrap();
    assert_eq!(start.indexed_files, 1);
    dst.create_branch_at("right", &parent).unwrap();
    dst.receive(&http, "two", "right", fast, None)
        .await
        .unwrap();
    let before = snapshot(&dst);
    let preview = dst
        .receive(
            &http,
            "joined",
            "review",
            ReceiveMode::Incremental { indexed: true, plan: true },
            None,
        )
        .await
        .unwrap();
    assert!(before == snapshot(&dst));
    assert_eq!(preview.copied, 3);
    assert_eq!(preview.chunk_bytes, summary.recipe_bytes);
    let found = dst
        .receive(&http, "joined", "review", fast, Some(preview.bytes))
        .await
        .unwrap();
    assert_eq!(found.chunk_bytes, summary.recipe_bytes);
    assert_eq!(found.indexed_files, 2);
    assert_eq!(found.verified_file_bytes, 0);
    assert_eq!(found.bytes, preview.bytes);
    assert_eq!(dst.find_revision("review").unwrap(), join);
    assert!(dst.reconstruct_entry_bytes(&composed).unwrap() == target);
    // When the common base is the sole trusted tip, both incoming parents
    // must precede the child's verification even if objects are local.
    let verified = dst
        .receive(&http, "joined", "all", fast, Some(0))
        .await
        .unwrap();
    assert_eq!(verified.indexed_files, 3);
    assert_eq!(verified.indexed_file_bytes, 3 * target.len() as u64);
    assert_eq!(verified.bytes, 0);
    assert!(dst.reachable().unwrap().chunks.contains(&op.operation));
    fs::write(object(&dst, "chunks", op.operation), b"damaged").unwrap();
    assert!(dst.reconstruct_entry_bytes(&composed).is_err());
    assert!(!dst.reachable().unwrap().problems.is_empty());
}

#[tokio::test]
async fn conditional_residuals_travel_once_and_never_accept_damaged_data() {
    use dits_core::recipe::Recipe;
    let (temp, source, dest) = pair();
    let n = 1 << 20;
    let raw = changes(n);
    let first = record(&source, &raw);
    let api = Arc::new(RepoServer::new(temp.path().to_owned())).router();
    let remote = Peer::http(&format!("{}/repos/source/", serve(api).await)).unwrap();
    dest.receive(&remote, "main", "main", ReceiveMode::Advance, None)
        .await
        .unwrap();
    // Independent pseudo-random sign channel over the entire frame.
    let mut state = 0x5187_7a09_u32;
    let target = raw
        .iter()
        .map(|x| {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            x.wrapping_add(if state >> 31 == 0 { 16 } else { 18 })
        })
        .collect::<Vec<_>>();
    let next = record(&source, &target);
    let entry = source
        .manifest_of(&next)
        .unwrap()
        .remove("master.raw")
        .unwrap();
    let Some(Recipe::Residual(r)) = source.recipe(&entry).unwrap() else {
        panic!("expected entropy-coded changes")
    };
    assert_eq!(r.parts.len(), 1);
    let b = r.parts[0];
    assert!(b.bytes as usize <= n / 8 + 32);
    let plan = dest
        .receive(&remote, "main", "main", ReceiveMode::Plan, None)
        .await
        .unwrap();
    assert_eq!(plan.chunk_bytes, u64::from(b.bytes) + entry.chunks[0].size);
    assert!(plan.chunk_bytes <= n as u64 / 8 + 256);
    assert_eq!(dest.head().unwrap(), Some(first));
    let update = dest
        .receive(&remote, "main", "main", ReceiveMode::Advance, Some(plan.bytes))
        .await
        .unwrap();
    assert!(update.ref_updated);
    assert_eq!(update.bytes, plan.bytes);
    assert!(fs::read(dest.work_dir().join("master.raw")).unwrap() == target);
    assert!(dest.reachable().unwrap().chunks.contains(&b.hash));
    let repeat = dest
        .receive(&remote, "main", "main", ReceiveMode::Advance, Some(0))
        .await
        .unwrap();
    assert_eq!((repeat.copied, repeat.bytes), (0, 0));
    let path = object(&dest, "chunks", b.hash);
    let mut data = fs::read(&path).unwrap();
    data[20] ^= 1;
    fs::write(&path, data).unwrap();
    assert!(dest.reconstruct_entry_bytes(&entry).is_err());
    fs::remove_file(path).unwrap();
    assert!(dest.check_restorable(&entry).is_err());
    assert!(dest.reachable().unwrap().chunks.contains(&b.hash));
    let repaired = dest
        .receive(&remote, "main", "main", ReceiveMode::Advance, None)
        .await
        .unwrap();
    assert_eq!((repaired.copied, repaired.bytes), (1, u64::from(b.bytes)));
    assert!(dest.reconstruct_entry_bytes(&entry).unwrap() == target);
}
