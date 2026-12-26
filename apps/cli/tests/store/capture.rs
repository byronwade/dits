use std::io::{Cursor, Read};

use assert_cmd::Command;
use dits::{
    core::Hasher,
    store::{Capture, VerifyOnly},
};

use super::support::Fixture;

struct Segmented(Cursor<Vec<u8>>);
impl Read for Segmented {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let size = out.len().min(71);
        self.0.read(&mut out[..size])
    }
}

#[test]
fn capture_nonadjacent_reuse_short_last_block_and_ordinary_checkout() {
    let f = Fixture::new();
    let base = f.commit_file("readme.txt", "a master");
    f.write("pending", "not committed");
    f.add("pending");
    let staged = f.read(".dits/index");
    let mut bytes = Vec::new();
    for i in [1u8, 2, 3, 1, 1, 3, 2, 1, 2, 3] {
        bytes.extend(vec![i; 123_456]);
    }
    bytes.extend([7, 9]);
    let expected = Hasher::hash(&bytes);
    let (commit, entry, stats) = f
        .repo
        .capture(
            Capture {
                path:        "footage/take.gray",
                parent:      Some(base),
                branch:      "camera",
                message:     "camera stream",
                size:        bytes.len() as u64,
                block_bytes: 123_456,
                expected:    Some(expected),
            },
            Segmented(Cursor::new(bytes.clone())),
        )
        .unwrap();
    assert_eq!(entry.content_hash, expected);
    assert_eq!(stats.new_chunks, 4);
    assert_eq!(stats.dedup_chunks, 7);
    assert_eq!(stats.recipe_bytes, 13 + 10 * 40);
    assert_eq!(stats.new_bytes, 3 * 123_456 + 2 + stats.recipe_bytes);
    assert_eq!(commit.parent, Some(base));
    assert_eq!(f.head(), base);
    assert_eq!(f.read(".dits/index"), staged);
    assert!(!f.path("footage").exists());
    f.repo.materialize(&entry, &mut VerifyOnly).unwrap();
    assert!(f.repo.reachable().unwrap().problems.is_empty());
    f.switch("camera");
    assert!(f.read("footage/take.gray") == bytes);
    assert_eq!(f.read("pending"), b"not committed");
}

#[test]
fn capture_checks_length_digest_paths_and_publication_on_an_empty_repo() {
    let f = Fixture::new();
    let path = f.temp.path();
    let base = ["capture", "take.raw", "--bytes", "4", "--block-bytes", "2", "-b", "movie"];
    let command = |args: &[&str], input: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_dits"));
        cmd.current_dir(path).args(args).write_stdin(input).assert()
    };
    command(&base, "123").failure();
    command(&base, "12345").failure();
    command(&[&base[..], &["--expect", &"0".repeat(64)]].concat(), "1234").failure();
    for invalid in ["../outside", ".dits/config", "a/.git/HEAD", "."] {
        command(&["capture", invalid, "-b", "movie", "--bytes", "4"], "1234").failure();
    }
    assert!(!f.repo.branch_exists("movie").unwrap());
    let expected = Hasher::hash(b"1234").to_hex();
    command(&[&base[..], &["--expect", &expected]].concat(), "1234").success();
    let head = f.repo.find_revision("movie").unwrap();
    assert!(f.repo.head().unwrap().is_none());
    assert!(!f.path("take.raw").exists());
    command(&base, "4321").failure();
    assert_eq!(f.repo.find_revision("movie").unwrap(), head);
    command(&["cat", "take.raw", "-s", "movie"], "")
        .success()
        .stdout("1234");
    command(
        &["capture", "take.raw/nested", "--from", "movie", "-b", "conflict", "--bytes", "4"],
        "1234",
    )
    .failure();
    assert!(!f.repo.branch_exists("conflict").unwrap());
}

#[test]
fn sequences_reconstruct_displaced_blocks_and_fail_before_reference_publication() {
    let f = Fixture::new();
    let root = f.temp.path();
    let path = f.path("map.json");
    let plain = b"34512345";
    let digest = Hasher::hash(plain).to_hex();
    let valid = r#"{"lengths":[2,3],"order":[1,0,1]}"#;
    let run = |map: &str, data: &[u8], hash: &str| {
        std::fs::write(&path, map).unwrap();
        Command::new(env!("CARGO_BIN_EXE_dits"))
            .current_dir(root)
            .args([
                "capture",
                "stream.raw",
                "--sequence",
                "map.json",
                "--bytes",
                "8",
                "--expect",
                hash,
                "--build-index",
                "-b",
                "joined",
            ])
            .write_stdin(data.to_vec())
            .assert()
    };
    for map in [
        "{}",
        r#"{"lengths":[2,3],"order":[1,0,2]}"#,
        r#"{"lengths":[2,3,9],"order":[1,0,1]}"#,
        r#"{"lengths":[2,3],"order":[1,0,1],"x":0}"#,
        r#"{"lengths":[2,3],"order":[1,0]}"#,
        r#"{"lengths":[0,8],"order":[0,1]}"#,
        r#"{"lengths":[16777217],"order":[0]}"#,
    ] {
        run(map, b"12345", &digest).failure();
        assert!(f.repo.find_revision("joined").is_err());
    }
    for data in [b"1234".as_slice(), b"12345 ", b"12346"] {
        run(valid, data, &digest).failure();
        assert!(f.repo.find_revision("joined").is_err());
    }
    run(valid, b"12345", &Hasher::hash(b"12345").to_hex()).failure();
    assert!(f.repo.find_revision("joined").is_err());
    run(valid, b"12345", &digest).success();
    assert!(!f.path("stream.raw").exists());
    let entry = f
        .repo
        .manifest_of(&f.repo.find_revision("joined").unwrap())
        .unwrap()
        .remove("stream.raw")
        .unwrap();
    assert_eq!(f.repo.reconstruct_entry_bytes(&entry).unwrap(), plain);
}

#[test]
fn sequence_index_is_based_on_replayed_bytes_and_merges_equal_slots() {
    use dits::store::Sequence;
    let f = Fixture::new();
    let n = 1_300_000;
    let bytes = vec![42u8; n * 4];
    let id = Hasher::hash(&bytes);
    let go = |hash| {
        f.repo.capture_sequence(
            Capture {
                path:        "indexed.raw",
                branch:      "ordered",
                parent:      None,
                message:     "four blocks",
                size:        bytes.len() as u64,
                expected:    hash,
                block_bytes: 0,
            },
            Segmented(Cursor::new(vec![42; n * 2])),
            Sequence { lengths: vec![n as u32; 2], order: vec![1, 1, 0, 1] },
            true,
        )
    };
    assert!(go(None).is_err());
    assert!(go(Some(Hasher::hash(b"wrong"))).is_err());
    assert!(f.repo.find_revision("ordered").is_err());
    let (_, entry, stats) = go(Some(id)).unwrap();
    assert_eq!(stats.recipe_bytes, 53);
    assert!(f.repo.reconstruct_entry_bytes(&entry).unwrap() == bytes);
    let parent = f.repo.find_revision("ordered").unwrap();
    let tree = f.repo.load_commit(&parent).unwrap().manifest;
    let mut edit = dits_core::recipe::Edit::source(tree, "indexed.raw".into(), entry.size);
    edit.patches.push(dits_core::recipe::Patch {
        at:     entry.size - 1,
        remove: 1,
        data:   vec![7],
    });
    let (_, changed) = f
        .repo
        .commit_indexed_edit(parent, "one", edit, "one byte")
        .unwrap();
    let mut want = bytes;
    *want.last_mut().unwrap() = 7;
    assert_eq!(changed.content_hash, Hasher::hash(&want));
}
