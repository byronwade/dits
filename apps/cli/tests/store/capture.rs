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
