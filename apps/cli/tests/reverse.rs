use std::{fs, path::Path};

use assert_cmd::Command;
use dits::store::Repository;
use dits_core::recipe::Recipe;

fn run(d: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::new(env!("CARGO_BIN_EXE_dits"))
        .current_dir(d)
        .args(args)
        .assert()
}

#[test]
fn flips_odd_photos_from_a_recorded_branch_with_exact_undo_and_rejection() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let repo = Repository::init(root).unwrap();
    let mut source = b"P6\n127 19\n255\n".to_vec();
    let start = source.len();
    source.extend((0..127 * 19 * 3).map(|i| ((i * 97 + i / 11) % 256) as u8));
    fs::write(root.join("sky.ppm"), &source).unwrap();
    repo.add("sky.ppm").unwrap();
    let master = repo.commit("photo").unwrap();
    let mut flipped = source.clone();
    for row in flipped[start..].chunks_mut(127 * 3) {
        row.reverse();
        for pixel in row.chunks_mut(3) {
            pixel.reverse();
        }
    }
    fs::write(root.join("sky.ppm"), &flipped).unwrap();
    let add = repo.add("sky.ppm").unwrap();
    assert!(add.new_bytes < 120);
    repo.commit("mirror").unwrap();
    let e = repo.head_tree().unwrap().remove("sky.ppm").unwrap();
    assert!(matches!(repo.recipe(&e).unwrap(),Some(Recipe::Assembly(a)) if a.reversal().is_some()));
    let index = fs::read(root.join(".dits/index")).unwrap();
    run(root, &["reverse", "sky.ppm", "--mirror", "horizontal", "-b", "twice"]).success();
    run(root, &["cat", "sky.ppm", "-s", "twice"])
        .success()
        .stdout(source.clone());
    for flags in [
        &["--audio"][..],
        &["--mirror", "vertical", "--audio"],
        &["--unit-bytes", "0"],
        &["--unit-bytes", "10", "--within", "12:25"],
        &["--unit-bytes", "2", "--within", "120000:16"],
        &["--unit-bytes", "9999999999999999", "--items", "2000000"],
        &["--unit-bytes", "1", "--padding", "1"],
    ] {
        let mut args = vec!["reverse", "sky.ppm", "-b", "bad"];
        args.extend_from_slice(flags);
        run(root, &args).failure();
        assert!(repo.find_revision("bad").is_err());
    }
    run(
        root,
        &[
            "reverse",
            "sky.ppm",
            "--from",
            &master.hash.to_hex(),
            "--unit-bytes",
            "3",
            "--items",
            "127",
            "--within",
            &format!("{start}:{}", source.len() - start),
            "-b",
            "custom",
        ],
    )
    .success();
    run(root, &["cat", "sky.ppm", "-s", "custom"])
        .success()
        .stdout(flipped.clone());
    assert_eq!(fs::read(root.join("sky.ppm")).unwrap(), flipped);
    assert_eq!(fs::read(root.join(".dits/index")).unwrap(), index);
}

#[test]
fn reverse_pcm_sample_frames_without_exchanging_channels() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let repo = Repository::init(root).unwrap();
    let mut source = hex::decode(
        "524946462c00000057415645666d7420100000000100020080bb000000ee0200040010006461746108000000",
    )
    .unwrap();
    let mut expected = source.clone();
    source.extend([1, 2, 3, 4, 5, 6, 7, 8]);
    expected.extend([5, 6, 7, 8, 1, 2, 3, 4]);
    fs::write(root.join("two.wav"), &source).unwrap();
    repo.add("two.wav").unwrap();
    repo.commit("sample").unwrap();
    run(root, &["reverse", "two.wav", "--audio", "-b", "back"]).success();
    run(root, &["cat", "two.wav", "-s", "back"])
        .success()
        .stdout(expected);
}
