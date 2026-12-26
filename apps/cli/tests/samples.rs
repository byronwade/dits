//! Exact structured transforms across internal read windows and arbitrary
//! seeks. Targets here are generated independently of the recipe arithmetic.

use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

use assert_cmd::Command;
use dits::store::Repository;
use dits_core::{
    recipe::{Recipe, Transform},
    samples::Format,
};

fn run(dir: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("dits")
        .unwrap()
        .current_dir(dir)
        .args(args)
        .assert()
}

fn assert_ranges(repo: &Repository, rev: &str, file: &str, expected: &[u8], stride: usize) {
    let entry = repo
        .manifest_of(&repo.find_revision(rev).unwrap())
        .unwrap()
        .remove(file)
        .unwrap();
    assert!(entry.chunks[0].size < 160);
    let mut reader = repo.open_entry(&entry).unwrap();
    let mut window = [0; 19];
    for i in (0..stride * 3)
        .chain((expected.len() - 2 * stride)..expected.len())
        .chain(4194295..4194314)
    {
        if i >= expected.len() {
            continue;
        }
        reader.seek(SeekFrom::Start(i as u64)).unwrap();
        let n = window.len().min(expected.len() - i);
        reader.read_exact(&mut window[..n]).unwrap();
        assert_eq!(&window[..n], &expected[i..i + n]);
    }
    assert_eq!(repo.reconstruct_entry_bytes(&entry).unwrap(), expected);
}

#[test]
fn unaligned_binary_mesh_crosses_windows_with_header_attribute_and_one_ulp_correction() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::init(tmp.path()).unwrap();
    let count = 323_345;
    let header = format!(
        "ply\nformat binary_little_endian 1.0\nelement vertex {count}\nproperty float x\nproperty \
         float y\nproperty float z\nproperty uchar red\nend_header\n"
    );
    let mut original = header.as_bytes().to_vec();
    let mut scaled = original.clone();
    let mut red = original.clone();
    for i in 0..count {
        for value in [i as f32, -(i as f32), i as f32 / 700.] {
            original.extend(value.to_le_bytes());
            red.extend(value.to_le_bytes());
            scaled.extend(((f64::from(value) * 41. / 40.) as f32).to_le_bytes());
        }
        original.push(i as u8);
        scaled.push(i as u8);
        red.push((i as u8).saturating_add(33));
    }
    let file = "sphere.ply";
    let path = tmp.path().join(file);
    fs::write(&path, &original).unwrap();
    repo.add(file).unwrap();
    repo.commit("input").unwrap();
    for (action, value, branch, expected) in
        [("--scale-ppm", "1025000", "xyz", &scaled), ("--shift", "33", "red", &red)]
    {
        run(tmp.path(), &["samples", file, "--format", "ply", action, value, "-b", branch])
            .success();
        assert_ranges(&repo, branch, file, expected, 13);
    }
    assert_eq!(fs::read(&path).unwrap(), original);
    scaled[header.len() + 13 * 323_340] ^= 1;
    fs::write(&path, &scaled).unwrap();
    repo.add(file).unwrap();
    let commit = repo.commit("external scale").unwrap();
    let entry = repo
        .manifest_of(&commit.hash)
        .unwrap()
        .remove(file)
        .unwrap();
    let Some(Recipe::Edit(edit)) = repo.recipe(&entry).unwrap() else {
        panic!("expected edit")
    };
    let Transform::Samples(x) = edit.transform else {
        panic!("expected sample transform")
    };
    assert_eq!(x.amount, 1025000);
    assert_eq!(x.field.format, Format::F32Le);
    assert_eq!(edit.patches.len(), 1);
    assert_ranges(&repo, "HEAD", file, &scaled, 13);
}

#[test]
fn integer_audio_handles_odd_offsets_and_rejects_incompatible_arguments() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repository::init(tmp.path()).unwrap();
    let mut original = vec![77, 88];
    let mut expected = original.clone();
    for i in -100..100_i32 {
        let v = i * 80001;
        original.extend(&v.to_be_bytes()[1..]);
        expected.extend(&(v * 2).clamp(-8388608, 8388607).to_be_bytes()[1..]);
        original.push(255);
        expected.push(255);
    }
    let file = "custom.bin";
    let path = tmp.path().join(file);
    fs::write(&path, &original).unwrap();
    repo.add(file).unwrap();
    repo.commit("input").unwrap();
    run(
        tmp.path(),
        &[
            "samples",
            file,
            "--format",
            "s24be",
            "--gain-q16",
            "131072",
            "--field",
            "2:200:4:3",
            "-b",
            "louder",
        ],
    )
    .success();
    assert_ranges(&repo, "louder", file, &expected, 4);
    for (fmt, action, q, field) in [
        ("f32le", "--gain-q16", "65537", "1:1:4:4"),
        ("s24be", "--scale-ppm", "1025000", "2:200:4:3"),
        ("s24le", "--gain-q16", "65536", "2:200:4:3"),
        ("s24le", "--gain-q16", "12345", "2:201:4:3"),
        ("s24le", "--gain-q16", "12345", "2:200:4:4"),
        ("wav", "--gain-q16", "12345", "0:1:2:2"),
        ("u8", "--shift", "1", "0:1:2:2:3"),
        ("u8", "--shift", "1", "0:1:2"),
    ] {
        run(
            tmp.path(),
            &["samples", file, "--format", fmt, action, q, "--field", field, "-b", "invalid"],
        )
        .failure();
    }
    run(tmp.path(), &["samples", file, "--format", "wav", "--gain-q16", "12345", "-b", "invalid"])
        .failure();
    assert!(!repo.branch_exists("invalid").unwrap());
    assert_eq!(fs::read(path).unwrap(), original);
}
