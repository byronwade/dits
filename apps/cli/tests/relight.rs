//! Two tiny 160x96, 24 fps prepared MP4s from weighted.prepare.
//! Frame i of 14 has constant Y=48+6i, Cb=Cr=128. Multiply by
//! four for Main 10. They span two GOPs. No runtime encoder needed.

use std::{fs, path::Path};

use assert_cmd::Command;
use dits::store::Repository;
use dits_core::{recipe::Recipe, Hasher};
use serde_json::Value;

const FILE: &str = "prepared.mp4";

fn sample(depth: u64) -> Vec<u8> {
    let text = match depth {
        8 => include_str!("fixtures/lift-8.hex"),
        10 => include_str!("fixtures/lift-10.hex"),
        _ => unreachable!(),
    };
    hex::decode(text.lines().collect::<String>()).unwrap()
}

fn invoke(root: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("dits")
        .unwrap()
        .current_dir(root)
        .args(["relight", FILE, "--json"])
        .args(args)
        .assert()
}

fn cli(root: &Path, args: &[&str]) -> Value {
    serde_json::from_slice(&invoke(root, args).success().get_output().stdout).unwrap()
}

#[test]
fn every_relight_is_seekable_and_history_does_not_increase_replay_depth() {
    for depth in [8, 10] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let repo = Repository::init(root).unwrap();
        let original = sample(depth);
        fs::write(root.join(FILE), &original).unwrap();
        repo.add(FILE).unwrap();
        repo.commit("source").unwrap();
        let id = repo.find_revision("main").unwrap();
        let manifest = repo.load_commit(&id).unwrap().manifest;
        let source = fs::read(root.join(".dits/index")).unwrap();
        let dry = cli(root, &["--dry-run", "--offset", "17"]);
        assert_eq!(dry["changed_positions"], 42);
        assert_eq!(dry["depth"], depth);
        assert!(dry["commit"].is_null());
        invoke(root, &["-b", "neutral", "--offset", "0"]).failure();
        invoke(root, &["-b", "bad", "--key", "1:1", "--key", "14:2"]).failure();
        let mut parent = "main".to_owned();
        for step in 0..15 {
            let branch = format!("v{step}");
            let (n, expected) = match (depth, step % 2) {
                (8, 0) => {
                    ("17", "e3a67074c47f45d61586e522a7ced6359e5a35f85c9d182b860f0f7398ad5cc0")
                },
                (8, _) => {
                    ("-128", "bc279c87adc9c4cda4ca3a6e7e83fa8f5f88262e58e660384aa47fe75a8a4d29")
                },
                (10, 0) => {
                    ("17", "06b78377696fa707197fb7aa3db80b138470c17359f1e8b9c61e7ce5b580c265")
                },
                _ => ("-128", "b170fc787d9514177b1242fe4e85fa36e39a0b4bf47ff6461733a2f8b3d22afa"),
            };
            let report = cli(root, &["--from", &parent, "-b", &branch, "--offset", n]);
            assert_eq!(report["changed_frames"], 14);
            assert_eq!(report["recipe_bytes"], dry["recipe_bytes"]);
            assert!(report["recipe_bytes"].as_u64().unwrap() < 110);
            let rev = repo.find_revision(&branch).unwrap();
            let entry = repo.manifest_of(&rev).unwrap().remove(FILE).unwrap();
            assert_eq!(entry.content_hash.to_hex(), expected);
            let Recipe::Assembly(plan) = repo.recipe(&entry).unwrap().unwrap() else {
                panic!()
            };
            assert_eq!(plan.manifest, manifest);
            let actual = repo.reconstruct_entry_bytes(&entry).unwrap();
            assert_eq!(actual.len(), original.len());
            assert_eq!(Hasher::hash(&actual), entry.content_hash);
            let map = repo.content_map(&entry).unwrap();
            for start in (0..actual.len()).step_by(17) {
                let mut data = [0; 19];
                let got = map
                    .read_at(repo.objects(), start as u64, &mut data)
                    .unwrap();
                assert_eq!(data[..got], actual[start..start + got]);
            }
            parent = branch;
        }
        let report =
            cli(root, &["--from", &parent, "-b", "ramp", "--key", "0:-13", "--key", "13:0"]);
        assert!(report["recipe_bytes"].as_u64().unwrap() < 900);
        let rev = repo.find_revision("ramp").unwrap();
        let entry = repo.manifest_of(&rev).unwrap().remove(FILE).unwrap();
        let actual = repo.reconstruct_entry_bytes(&entry).unwrap();
        let at = if depth == 8 { 1258 } else { 1256 };
        assert_eq!(&actual[at..at + 3], &[0x10, 0xe8, 0x6c]);
        assert_eq!(&actual[actual.len() - 8..actual.len() - 5], &[0x10, 0x27, 0xfc]);
        assert_eq!(fs::read(root.join(FILE)).unwrap(), original);
        assert_eq!(repo.find_revision("main").unwrap(), id);
        assert_eq!(fs::read(root.join(".dits/index")).unwrap(), source);
        for name in ["bad", "neutral"] {
            assert!(repo.find_revision(name).is_err())
        }
    }
}

#[test]
fn unknown_profiles_wrong_lengths_and_unrecognized_controls_fail_closed() {
    let original = sample(8);
    let locate = |b: &[u8]| original.windows(b.len()).position(|s| s == b).unwrap();
    for pos in [
        locate(b"hvc1"),
        locate(b"hvcC"),
        locate(b"\x44\x01\xd1\x71\xa1\x12") + 2,
        1258 - 9,
        1258 - 3,
        1258,
        1292 + 6,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let repo = Repository::init(root).unwrap();
        let mut bytes = original.clone();
        bytes[pos] ^= 0x7f;
        fs::write(root.join(FILE), &bytes).unwrap();
        repo.add(FILE).unwrap();
        repo.commit("corrupt").unwrap();
        invoke(root, &["--offset", "-9", "-b", "bad"]).failure();
        assert!(repo.find_revision("bad").is_err());
        assert_eq!(fs::read(root.join(FILE)).unwrap(), bytes);
    }
}
// Keep the table positions, picture boundaries and prefix syntax of the
// small fixture, with large opaque payloads. This stresses sparse coverage
// without requiring a video encoder. This synthetic file is not for playback.
fn scattered() -> (Vec<u8>, Vec<usize>) {
    let source = sample(8);
    let find = |s: &[u8]| source.windows(s.len()).position(|w| w == s).unwrap();
    let table = find(b"stsz") + 16;
    let start = find(b"mdat") + 4;
    let mut at = start;
    let mut result = source[..start].to_vec();
    let mut positions = Vec::new();
    for i in 0..28 {
        let slot = table + 4 * i;
        let n = u32::from_be_bytes(source[slot..slot + 4].try_into().unwrap()) as usize;
        if i % 2 == 0 {
            let boundary = result.len() + n + 360_000 + (i * 251);
            let end = if i == 0 {
                boundary.next_multiple_of(1024) - 10
            } else {
                boundary
            };
            let size = (end - result.len()) as u32;
            result[slot..slot + 4].copy_from_slice(&size.to_be_bytes());
            result.extend((size - 4).to_be_bytes());
            result.extend(&source[at + 4..at + n]);
            result.resize(end, 0x55);
        } else {
            positions.push(result.len() + 9);
            result.extend(&source[at..at + n]);
        }
        at += n;
    }
    assert_eq!(at, source.len());
    let mdat = (result.len() - start + 8) as u32;
    result[start - 8..start - 4].copy_from_slice(&mdat.to_be_bytes());
    assert_eq!(positions[0] % 1024, 1023);
    (result, positions)
}

#[tokio::test]
async fn indexed_fields_match_flat_bytes_after_repeated_sync_and_refuse_damaged_hints() {
    use dits::store::{Peer, ReceiveMode};
    let send = tempfile::tempdir().unwrap();
    let recv = tempfile::tempdir().unwrap();
    let sender = Repository::init(send.path()).unwrap();
    let receiver = Repository::init(recv.path()).unwrap();
    let peer = Peer::Local(&sender);
    let (bytes, positions) = scattered();
    let original_hash = Hasher::hash(&bytes).to_hex();
    fs::write(send.path().join(FILE), &bytes).unwrap();
    sender.add(FILE).unwrap();
    let first = sender.commit("base").unwrap().hash;
    receiver
        .receive(&peer, "main", "review", ReceiveMode::Advance, None)
        .await
        .unwrap();
    let mode = ReceiveMode::Incremental { indexed: true, plan: false };
    invoke(send.path(), &["-b", "noindex", "--offset", "17", "--indexed"]).failure();
    assert!(sender.find_revision("noindex").is_err());
    let info = cli(send.path(), &["--build-index"]);
    assert_eq!(info["content_hash"], original_hash);
    let cost = info["index_bytes"].as_u64().unwrap();
    assert!(cost < 65536);
    assert!(info["retained_bytes"].as_u64().unwrap() < cost);
    let mut parent = "main".to_string();
    for (i, n) in [17i8, -13, -128, 50, 0, 60, -47].iter().enumerate() {
        let name = format!("field-{i}");
        let offset = n.to_string();
        let data =
            cli(send.path(), &["--from", &parent, "-b", &name, "--offset", &offset, "--indexed"]);
        assert_eq!(data["index_bytes"], cost);
        let source = sender.find_revision(&name).unwrap();
        let branch = receiver.refs().get_branch("review").unwrap();
        if i == 0 {
            assert!(receiver
                .receive(&peer, &name, "review", mode, None)
                .await
                .is_err());
            assert_eq!(receiver.refs().get_branch("review").unwrap(), Some(first));
            let dst = cli(recv.path(), &["--from", "review", "--build-index"]);
            assert_eq!(dst, info);
        }
        if i == 3 {
            let file = receiver
                .dits_dir()
                .join("field-index-v1")
                .join(&original_hash);
            let clean = fs::read(&file).unwrap();
            for slot in [0, 8, 17, 30, clean.len() / 2, clean.len() - 1] {
                let mut bad = clean.clone();
                bad[slot] ^= 1;
                fs::write(&file, &bad).unwrap();
                assert!(receiver
                    .receive(&peer, &name, "review", mode, None)
                    .await
                    .is_err());
                assert_eq!(receiver.refs().get_branch("review").unwrap(), branch);
            }
            cli(recv.path(), &["--from", "review", "--build-index"]);
            assert_eq!(fs::read(&file).unwrap(), clean);
        }
        let report = receiver
            .receive(&peer, &name, "review", mode, None)
            .await
            .unwrap();
        assert!(report.ref_updated);
        assert_eq!(report.indexed_files, 1);
        assert_eq!(report.indexed_file_bytes, bytes.len() as u64);
        assert_eq!(report.field_index_bytes, cost);
        assert_eq!(report.verified_file_bytes, 0);
        assert_eq!(receiver.refs().get_branch("review").unwrap(), Some(source));
        let mut target = bytes.clone();
        for &at in &positions {
            target[at..at + 3].copy_from_slice(&dits_core::weighted::control(*n));
        }
        let entry = receiver.manifest_of(&source).unwrap().remove(FILE).unwrap();
        assert_eq!(entry.content_hash, Hasher::hash(&target));
        assert!(receiver.reconstruct_entry_bytes(&entry).unwrap() == target);
        parent = name;
    }
    assert!(!recv.path().join(FILE).exists());
    assert!(fs::read(send.path().join(FILE)).unwrap() == bytes);
    for repo in [sender, receiver] {
        assert_eq!(
            fs::read_dir(repo.dits_dir().join("field-index-v1"))
                .unwrap()
                .count(),
            1
        );
    }
}
#[test]
fn index_while_receiving_only_on_request_and_with_all_files_present() {
    let send = tempfile::tempdir().unwrap();
    let recv = tempfile::tempdir().unwrap();
    let sender = Repository::init(send.path()).unwrap();
    let receiver = Repository::init(recv.path()).unwrap();
    let (data, _) = scattered();
    fs::write(send.path().join(FILE), &data).unwrap();
    sender.add(FILE).unwrap();
    let original = sender.commit("raw").unwrap().hash;
    Command::cargo_bin("dits")
        .unwrap()
        .current_dir(recv.path())
        .args(["remote", "add", "origin"])
        .arg(send.path())
        .assert()
        .success();
    let sync = |args: &[&str]| {
        Command::cargo_bin("dits")
            .unwrap()
            .current_dir(recv.path())
            .args(["sync", "origin", "main", "--into", "review", "--json"])
            .args(args)
            .assert()
    };
    sync(&["--index-hevc", FILE, "--indexed"]).failure();
    sync(&["--index-hevc", FILE, "--dry-run"]).success();
    sync(&["--index-hevc", "missing.mp4"]).failure();
    assert!(receiver.refs().get_branch("review").unwrap().is_none());
    assert!(!receiver.dits_dir().join("field-index-v1").exists());
    let answer = sync(&["--index-hevc", FILE]).success();
    let info: Value = serde_json::from_slice(&answer.get_output().stdout).unwrap();
    assert_eq!(info["verified_file_bytes"], data.len());
    assert!(info["built_index_bytes"].as_u64().unwrap() < 65536);
    assert_eq!(receiver.refs().get_branch("review").unwrap(), Some(original));
    let report =
        cli(recv.path(), &["--from", "review", "--indexed", "--offset", "17", "--dry-run"]);
    assert_eq!(report["index_bytes"], info["built_index_bytes"]);
    assert_eq!(report["changed_positions"], 42);
    assert!(!recv.path().join(FILE).exists());
}
