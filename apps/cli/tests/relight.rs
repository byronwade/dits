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
