//! CLI table selection, immutable publication and exact byte replay.

use std::fs;

use assert_cmd::Command;
use dits::store::Repository;
use dits_core::recipe::{Recipe, Transform};

fn jpeg() -> Vec<u8> {
    // A single constant gray 8x8 block, two one-symbol Huffman trees.
    let mut data = b"\xff\xd8\xff\xdb\0\x43\x00".to_vec();
    data.extend([16; 64]);
    data.extend(b"\xff\xc0\0\x0b\x08\0\x08\0\x08\x01\x01\x11\0");
    data.extend(b"\xff\xc4\0\x26");
    for id in [0, 16] {
        data.extend([id, 1]);
        data.extend([0; 16]);
    }
    data.extend(b"\xff\xda\0\x08\x01\x01\0\0\x3f\0\x3f\xff\xd9");
    data
}

#[test]
fn changing_the_luma_table_never_rewrites_other_data_or_the_working_file() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::init(tmp.path()).unwrap();
    let path = tmp.path().join("photo.jpg");
    let bytes = jpeg();
    fs::write(&path, &bytes).unwrap();
    let mut damaged = bytes.clone();
    damaged.pop();
    fs::write(tmp.path().join("broken.jpg"), damaged).unwrap();
    repo.add("photo.jpg").unwrap();
    repo.add("broken.jpg").unwrap();
    repo.commit("base").unwrap();
    let run = |file, branch, format, scale| {
        Command::cargo_bin("dits")
            .unwrap()
            .current_dir(tmp.path())
            .args(["matrix-scale", file, "--format", format, "--scale", scale, "-b", branch])
            .assert()
    };
    run("photo.jpg", "scaled", "jpeg", "1500").success();
    let mut target = bytes.clone();
    target[7..71].fill(24);
    Command::cargo_bin("dits")
        .unwrap()
        .current_dir(tmp.path())
        .args(["cat", "photo.jpg", "-s", "scaled"])
        .assert()
        .success()
        .stdout(target);
    run("photo.jpg", "invalid", "jpeg", "1000").failure();
    run("photo.jpg", "invalid", "prores-mov", "1500").failure();
    run("broken.jpg", "invalid", "jpeg", "1500").failure();
    assert!(!repo.branch_exists("invalid").unwrap());
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn add_detects_many_irregular_repetitions_and_replays_them_as_one_pattern() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::init(tmp.path()).unwrap();
    let file = "opaque.materials";
    let mut data: Vec<u8> = (0..320000).map(|i| (i % 103) as u8).collect();
    fs::write(tmp.path().join(file), &data).unwrap();
    repo.add(file).unwrap();
    repo.commit("before").unwrap();
    for n in 0..1000 {
        let at = n * 300 + (n * 119) % 209;
        data[at..at + 15].fill(201);
    }
    fs::write(tmp.path().join(file), &data).unwrap();
    repo.add(file).unwrap();
    let commit = repo.commit("after").unwrap();
    let entry = repo
        .manifest_of(&commit.hash)
        .unwrap()
        .remove(file)
        .unwrap();
    let Some(Recipe::Edit(edit)) = repo.recipe(&entry).unwrap() else {
        panic!("expected a recipe")
    };
    let Transform::Sites(sites) = edit.transform else {
        panic!("expected shared pattern")
    };
    assert_eq!(sites.offsets().len(), 1000);
    assert_eq!(sites.pattern(), [201; 15]);
    assert!(entry.chunks[0].size < 2200);
    assert_eq!(repo.reconstruct_entry_bytes(&entry).unwrap(), data);
}

#[test]
fn jpeg_shift_refusals_dry_run_and_both_replay_kinds_leave_masters_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::init(tmp.path()).unwrap();
    let path = tmp.path().join("photo.jpg");
    let prepared = tmp.path().join("prepped.jpg");
    let data = jpeg();
    fs::write(&path, &data).unwrap();
    let command = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_dits"))
            .current_dir(tmp.path())
            .args(args)
            .assert()
    };
    command(&["prepare-jpeg", "photo.jpg", "photo.jpg"]).failure();
    command(&["prepare-jpeg", "photo.jpg", ".dits/unsafe.jpg"]).failure();
    assert!(!tmp.path().join(".dits/unsafe.jpg").exists());
    command(&["prepare-jpeg", "photo.jpg", "prepped.jpg", "--json"]).success();
    let base = fs::read(&prepared).unwrap();
    command(&["prepare-jpeg", "photo.jpg", "prepped.jpg"]).failure();
    repo.add("photo.jpg").unwrap();
    repo.add("prepped.jpg").unwrap();
    repo.commit("source").unwrap();
    let id = repo.head().unwrap();
    let index = fs::read(tmp.path().join(".dits/index")).unwrap();
    command(&["jpeg-shift", "photo.jpg", "--delta", "2", "--fixed", "-b", "fixed"]).failure();
    command(&["jpeg-shift", "photo.jpg", "--delta", "3", "--exact-dc", "-b", "fail"]).failure();
    assert!(repo.find_revision("fixed").is_err());
    assert!(repo.find_revision("fail").is_err());
    let dry =
        command(&["jpeg-shift", "photo.jpg", "--delta", "2", "--json", "--dry-run"]).success();
    let stats: serde_json::Value = serde_json::from_slice(&dry.get_output().stdout).unwrap();
    assert_eq!(stats["quantized_dc"], 1);
    assert_eq!(stats["codes_added"], 1);
    assert_eq!(stats["fixed"], false);
    assert!(stats["commit"].is_null());
    command(&["jpeg-shift", "photo.jpg", "--delta", "2", "--exact-dc", "-b", "bit"]).success();
    command(&["jpeg-shift", "prepped.jpg", "--delta", "-6", "--fixed", "-b", "fixed"]).success();
    for (branch, file, bytes, fixed) in
        [("bit", "photo.jpg", &data, false), ("fixed", "prepped.jpg", &base, true)]
    {
        let commit = repo.find_revision(branch).unwrap();
        let mut tree = repo.manifest_of(&commit).unwrap();
        let entry = tree.remove(file).unwrap();
        let recipe = repo.recipe(&entry).unwrap().unwrap();
        let actual = repo.reconstruct_entry_bytes(&entry).unwrap();
        if fixed {
            assert!(matches!(recipe, Recipe::Edit(_)));
            assert_eq!(actual.len(), bytes.len());
            assert!((1..=2).contains(&actual.iter().zip(bytes).filter(|(x, y)| x != y).count()));
        } else {
            assert!(matches!(recipe, Recipe::Assembly(_)));
            assert_eq!(actual.len(), bytes.len() + 1);
            assert_eq!(entry.content_hash.to_hex(), stats["expected_blake3"].as_str().unwrap());
            assert_eq!(actual[actual.len() - 3], 0xaf);
        }
        command(&["cat", file, "-s", branch])
            .success()
            .stdout(actual);
    }
    assert_eq!(repo.head().unwrap(), id);
    assert_eq!(fs::read(tmp.path().join(".dits/index")).unwrap(), index);
    assert_eq!(fs::read(&path).unwrap(), data);
    assert_eq!(fs::read(&prepared).unwrap(), base);
}
