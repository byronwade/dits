//! Exact sparse comparisons must account for newly allocated data AND the
//! disappearance of a recorded extent, even if the rest of the file is empty.
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::{FileExt, MetadataExt},
};

use assert_cmd::Command;
use dits::{core::Hasher, store::Capture};
use dits_core::recipe::{Recipe, Transform};

use super::support::Fixture;

const SIZE: usize = (16 << 20) + 180;

fn recorded(f: &Fixture, source: &[u8]) -> dits::Hash {
    let (commit, entry, _) = f
        .repo
        .capture(
            Capture {
                path:        "clip.gray",
                branch:      "original",
                parent:      None,
                message:     "sparse",
                size:        source.len() as u64,
                block_bytes: 1 << 20,
                expected:    Some(Hasher::hash(source)),
            },
            source,
        )
        .unwrap();
    f.repo.build_verification_index(&entry).unwrap();
    commit.hash
}

#[test]
fn removed_and_created_extents_are_both_in_the_edit_and_the_undo() {
    let f = Fixture::new();
    let mut original = vec![0u8; SIZE];
    original[65536..65549].copy_from_slice(b"lost material");
    let master = recorded(&f, &original);
    let path = f.path("clip.gray");
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .unwrap();
    file.set_len(SIZE as u64).unwrap();
    let at = SIZE - 7;
    file.write_all_at(b"new end", at as u64).unwrap();
    let mut expected = vec![0; SIZE];
    expected[at..].copy_from_slice(b"new end");
    let before = file.metadata().unwrap().ino();
    let (edit, compared) = f.repo.sparse_edit(master, "clip.gray").unwrap();
    assert!((1 << 20..=SIZE as u64).contains(&compared));
    assert_eq!(edit.patches.len(), 2);
    let (change, entry) = f
        .repo
        .commit_indexed_edit(master, "external", edit, "captured")
        .unwrap();
    assert_eq!(entry.content_hash, Hasher::hash(&expected));
    assert!(f.repo.reconstruct_entry_bytes(&entry).unwrap() == expected);
    // An unrelated change outside the edit must never be overwritten.
    file.write_all_at(&[19], 8 << 20).unwrap();
    assert!(f
        .repo
        .restore_with_basis("clip.gray", change.hash, master)
        .is_err());
    expected[8 << 20] = 19;
    assert!(f.read("clip.gray") == expected);
    file.write_all_at(&[0], 8 << 20).unwrap();
    expected[8 << 20] = 0;
    assert_eq!(
        f.repo
            .restore_with_basis("clip.gray", change.hash, master)
            .unwrap(),
        20
    );
    assert!(f.read("clip.gray") == original);
    assert_eq!(
        f.repo
            .restore_with_basis("clip.gray", master, change.hash)
            .unwrap(),
        20
    );
    assert!(f.read("clip.gray") == expected);
    assert_eq!(fs::metadata(&path).unwrap().ino(), before);
    assert!(f
        .repo
        .restore_with_basis("clip.gray", master, change.hash)
        .is_err());
    assert!(f
        .repo
        .restore_with_basis("clip.gray", change.hash, change.hash)
        .is_err());
    fs::hard_link(&path, f.path("other")).unwrap();
    assert!(f.repo.sparse_edit(master, "clip.gray").is_err());
    assert!(f
        .repo
        .restore_with_basis("clip.gray", change.hash, master)
        .is_err());
    assert!(f.read("other") == expected);
}

#[test]
fn external_region_gets_a_small_exact_recipe_cli_and_bad_cache_fails_closed() {
    let f = Fixture::new();
    let original = vec![0u8; SIZE];
    let master = recorded(&f, &original);
    let path = f.path("clip.gray");
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .unwrap();
    file.set_len(SIZE as u64).unwrap();
    assert!(f.repo.sparse_edit(master, "clip.gray").is_err());
    let begin = (4 << 20) - 10;
    file.write_all_at(&[17; 8192], begin).unwrap();
    let run = |args: &[&str]| {
        Command::cargo_bin("dits")
            .unwrap()
            .args(args)
            .current_dir(f.temp.path())
            .assert()
    };
    run(&["edit", "clip.gray", "-b", "graded", "--from", "original", "--scan", "--indexed"])
        .success();
    let graded = f.repo.find_revision("graded").unwrap();
    let entry = f
        .repo
        .manifest_of(&graded)
        .unwrap()
        .remove("clip.gray")
        .unwrap();
    assert!(entry.chunks[0].size < 140);
    let Recipe::Edit(e) = f.repo.recipe(&entry).unwrap().unwrap() else {
        panic!()
    };
    assert!(matches!(e.transform, Transform::Region { delta: 17, length: 8192, .. }));
    let restore =
        ["restore", "clip.gray", "--in-place", "--source", "original", "--basis", "graded"];
    let table = f
        .repo
        .dits_dir()
        .join("verification-v1")
        .join(Hasher::hash(&original).to_hex());
    let bytes = fs::read(&table).unwrap();
    fs::write(&table, b"damaged").unwrap();
    run(&restore).failure();
    assert!(f.read("clip.gray")[begin as usize..begin as usize + 8192]
        .iter()
        .all(|&x| x == 17));
    fs::write(&table, &bytes).unwrap();
    run(&restore).success();
    assert!(f.read("clip.gray") == original);
    run(&["restore", "clip.gray", "--basis", "original", "--source", "graded"]).failure();
    run(&["edit", "clip.gray", "--scan", "-b", "other"]).failure();
    assert!(f.read("clip.gray") == original);
}
