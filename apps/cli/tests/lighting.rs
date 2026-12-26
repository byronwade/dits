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

#[test]
fn graded_y4m_is_seekable_across_unaligned_words_and_rejects_a_bad_marker() {
    use std::io::{Read, Seek, SeekFrom};
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let repo = Repository::init(dir).unwrap();
    let name = "master.y4m";
    let head = b"YUV4MPEG2 W256 H128 C422p10 Ip F25:1\n";
    let mut base = head.to_vec();
    if base.len() % 2 == 0 {
        base.insert(base.len() - 1, b' ');
    }
    let first = base.len();
    let mut expected = base.clone();
    for t in 0..36 {
        for target in [&mut base, &mut expected] {
            target.extend(b"FRAME\n");
        }
        for i in 0..65536 {
            let code = ((t * 913 + i) % 1024) as u16;
            let value = if i < 32768 && (13..=34).contains(&t) {
                (code + 17).min(1023)
            } else {
                code
            };
            base.extend(code.to_le_bytes());
            expected.extend(value.to_le_bytes());
        }
    }
    assert_eq!(base.len() % 2, 1);
    fs::write(dir.join(name), &base).unwrap();
    repo.add(name).unwrap();
    repo.commit("10 bit YUV with odd start").unwrap();
    cli(dir, &["cat", name, "--verify-only", "--build-index"]).success();
    cli(
        dir,
        &[
            "grade",
            name,
            "--format",
            "y4m",
            "--key",
            "13:17",
            "--key",
            "34:17",
            "-b",
            "brighter",
            "--indexed",
        ],
    )
    .success();
    let entry = repo
        .manifest_of(&repo.find_revision("brighter").unwrap())
        .unwrap()
        .remove(name)
        .unwrap();
    assert_eq!(entry.content_hash, Hasher::hash(&expected));
    assert!(repo.reconstruct_entry_bytes(&entry).unwrap() == expected);
    assert!(fs::read(dir.join(name)).unwrap() == base);
    let mut reader = repo.open_entry(&entry).unwrap();
    for at in [
        first + 13 * 131078 + 7,
        first + 33 * 131078 + 4,
        4194303,
        4194304,
        4194305,
        expected.len() - 1,
    ] {
        let n = (expected.len() - at).min(57);
        reader.seek(SeekFrom::Start(at as u64)).unwrap();
        let mut bytes = vec![0; n];
        reader.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, &expected[at..at + n]);
    }
    base[first + 32 * 131078] = b'G';
    fs::write(dir.join(name), &base).unwrap();
    repo.add(name).unwrap();
    repo.commit("damaged marker").unwrap();
    cli(dir, &["grade", name, "--format", "y4m", "--brightness", "-23", "-b", "invalid"]).failure();
    assert!(repo.find_revision("invalid").is_err());
}

#[test]
fn explicit_row_pitch_preserves_padding_and_matches_container_geometry() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let repo = Repository::init(dir).unwrap();
    let name = "scan.pgm";
    let mut base = b"P5\n4 3\n255\n".to_vec();
    let head = base.len();
    base.extend([101; 12]);
    fs::write(dir.join(name), &base).unwrap();
    repo.add(name).unwrap();
    repo.commit("pixels").unwrap();
    cli(dir, &["grade", name, "--format", "pgm", "--brightness", "-23", "-b", "full"]).success();
    cli(
        dir,
        &[
            "grade",
            name,
            "--layout",
            "gray8",
            "--width",
            "3",
            "--height",
            "3",
            "--address",
            &format!("{head}:4:12"),
            "--key",
            "0:17",
            "-b",
            "padded",
        ],
    )
    .success();
    for rev in ["full", "padded"] {
        let entry = repo
            .manifest_of(&repo.find_revision(rev).unwrap())
            .unwrap()
            .remove(name)
            .unwrap();
        let data = repo.reconstruct_entry_bytes(&entry).unwrap();
        assert_eq!(&data[..head], &base[..head]);
        for (i, &b) in data[head..].iter().enumerate() {
            assert_eq!(
                b,
                if rev == "full" {
                    78
                } else if i % 4 == 3 {
                    101
                } else {
                    118
                }
            );
        }
    }
    cli(dir, &["grade", name, "--format", "pgm", "--key", "1:1", "-b", "invalid"]).failure();
    cli(
        dir,
        &["grade", name, "--format", "pgm", "--layout", "gray8", "--key", "0:1", "-b", "invalid"],
    )
    .failure();
    assert!(repo.find_revision("invalid").is_err());
}
