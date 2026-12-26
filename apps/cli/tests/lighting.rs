//! A repeated input, a changing grade, and a local proof are different
//! operations. Exercise them on the same repository and compare full bytes.

use std::{fs, path::Path};

use assert_cmd::Command;
use dits::store::Repository;
use dits_core::Hasher;

fn cli(path: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("dits")
        .unwrap()
        .current_dir(path)
        .args(args)
        .assert()
}

#[test]
fn temporal_plateaus_and_crossings_over_repeated_frames_verified_by_independent_loop() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let repo = Repository::init(dir).unwrap();
    let name = "loop.yuv";
    let y = 128 * 128;
    let frame = y * 2;
    let raw = (0..frame * 2)
        .map(|i| ((i * 107 + i / frame * 43) % 256) as u8)
        .collect::<Vec<_>>();
    fs::write(dir.join(name), &raw).unwrap();
    repo.add(name).unwrap();
    let original = repo.commit("two frames").unwrap();
    cli(dir, &["edit", name, "-b", "movie", "--repeat", "256"]).success();
    let before = raw.repeat(256);
    let mut after = before.clone();
    for (t, data) in after.chunks_exact_mut(frame).enumerate() {
        let t = t as i32;
        let adjustment = match t {
            0..=127 => -5,
            128..=319 => 13,
            _ => (13 * (511 - t) - 9 * (t - 319) + 96).div_euclid(192),
        };
        for p in &mut data[..y] {
            *p = (i32::from(*p) + adjustment).clamp(0, 255) as u8;
        }
    }
    cli(
        dir,
        &[
            "grade", name, "--from", "movie", "-b", "ramp", "--layout", "yuv422p", "--width",
            "128", "--height", "128", "--key", "0:-5", "--key", "127:-5", "--key", "128:13",
            "--key", "319:13", "--key", "511:-9",
        ],
    )
    .success();
    let entry = repo
        .manifest_of(&repo.find_revision("ramp").unwrap())
        .unwrap()
        .remove(name)
        .unwrap();
    assert_eq!(entry.content_hash, Hasher::hash(&after));
    assert!(repo.reconstruct_entry_bytes(&entry).unwrap() == after);
    assert!(entry.chunks[0].size < 256);
    // A different, local operation crosses an authentication boundary.
    cli(dir, &["cat", name, "-s", "movie", "--verify-only", "--build-index"]).success();
    cli(
        dir,
        &[
            "grade",
            name,
            "--from",
            "movie",
            "-b",
            "spot",
            "--indexed",
            "--layout",
            "yuv422p",
            "--width",
            "128",
            "--height",
            "128",
            "--rect",
            "125:126:3:2",
            "--key",
            "127:23",
            "--key",
            "128:23",
        ],
    )
    .success();
    let mut expected = before;
    for t in 127..=128 {
        for row in 126..128 {
            let i = t * frame + 128 * row + 125;
            for p in &mut expected[i..i + 3] {
                *p = p.saturating_add(23);
            }
        }
    }
    let local = repo
        .manifest_of(&repo.find_revision("spot").unwrap())
        .unwrap()
        .remove(name)
        .unwrap();
    assert_eq!(local.content_hash, Hasher::hash(&expected));
    assert!(repo.reconstruct_entry_bytes(&local).unwrap() == expected);
    assert_eq!(repo.head().unwrap(), Some(original.hash));
    assert_eq!(fs::read(dir.join(name)).unwrap(), raw);
}

#[test]
fn high_precision_odd_byte_reads_and_invalid_keyframes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let repo = Repository::init(dir).unwrap();
    let name = "image.rgb";
    let original = [0u16, 1, 257, 0, 255, 65535]
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    fs::write(dir.join(name), &original).unwrap();
    repo.add(name).unwrap();
    repo.commit("rgb").unwrap();
    let grade = |branch, value| {
        cli(
            dir,
            &[
                "grade", name, "-b", branch, "--layout", "rgb48le", "--width", "2", "--height",
                "1", "--key", value,
            ],
        )
    };
    grade("ok", "0:-17,257,-17,257").success();
    let after = [0u16, 0, 240, 257, 512, 65535]
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    cli(dir, &["cat", name, "-s", "ok", "--offset", "1", "--length", "9"])
        .success()
        .stdout(after[1..10].to_vec());
    for bad in ["0:65536", "0:0", "1:1", "0:1,2", "0:1,2,3,4", "0:1,2,3,4,5", "0:", "-1:-2"] {
        grade("bad", bad).failure();
        assert!(!repo.branch_exists("bad").unwrap());
    }
    assert_eq!(fs::read(dir.join(name)).unwrap(), original);
}
