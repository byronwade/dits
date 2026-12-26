use std::{fs, path::Path};

use assert_cmd::Command;
use dits::store::Repository;

// A real first page from a deterministic FFmpeg Opus stream, then a
// stand-in page. Audio decoding is tested on packets in opus_study.py.
fn data() -> Vec<u8> {
    let mut stream=hex::decode("4f6767530002000000000000000000000000000000001cd5c5f701134f707573486561640102380180bb0000000000").unwrap();
    stream.extend(b"OggS");
    stream.extend([0; 52]);
    stream
}
fn run(root: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::new(env!("CARGO_BIN_EXE_dits"))
        .current_dir(root)
        .args(args)
        .assert()
}
#[test]
fn gain_preserves_packets_and_master_and_refuses_bad_pages_and_overflow() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let repo = Repository::init(dir).unwrap();
    let clip = data();
    let mut broken = clip.clone();
    broken[30] ^= 7;
    for (file, buf) in [("mix.opus", &clip[..]), ("bad.opus", &broken), ("short.opus", &clip[..47])]
    {
        fs::write(dir.join(file), buf).unwrap();
        repo.add(file).unwrap();
    }
    repo.commit("source").unwrap();
    let head = repo.head().unwrap();
    let index = fs::read(dir.join(".dits/index")).unwrap();
    let preview =
        run(dir, &["opus-gain", "mix.opus", "--db", "3", "--dry-run", "--json"]).success();
    let guess: serde_json::Value = serde_json::from_slice(&preview.get_output().stdout).unwrap();
    assert_eq!(guess["changed_positions"], 5);
    assert_eq!(guess["to_q8"], 768);
    assert!(guess["commit"].is_null());
    run(dir, &["opus-gain", "mix.opus", "--db", "3", "-b", "louder"]).success();
    let actual = run(dir, &["cat", "mix.opus", "-s", "louder"]).success();
    let bytes = &actual.get_output().stdout;
    assert_eq!(&bytes[22..26], &[207, 138, 46, 133]);
    assert_eq!(&bytes[44..46], &[0, 3]);
    assert_eq!(&bytes[46..], &clip[46..]);
    assert_eq!(bytes.len(), clip.len());
    run(
        dir,
        &[
            "opus-gain",
            "mix.opus",
            "--db",
            "-3",
            "--relative",
            "--from",
            "louder",
            "-b",
            "original",
        ],
    )
    .success();
    run(dir, &["cat", "mix.opus", "-s", "original"])
        .success()
        .stdout(clip.clone());
    for (file, db) in [
        ("bad.opus", "1"),
        ("short.opus", "2"),
        ("mix.opus", "127"),
        ("mix.opus", "0"),
        ("mix.opus", "300"),
    ] {
        run(dir, &["opus-gain", file, "--db", db, "--relative", "--from", "louder", "-b", "no"])
            .failure();
        assert!(repo.find_revision("no").is_err());
    }
    assert_eq!(repo.head().unwrap(), head);
    assert_eq!(fs::read(dir.join(".dits/index")).unwrap(), index);
    assert_eq!(fs::read(dir.join("mix.opus")).unwrap(), clip);
}
#[test]
fn use_a_local_index_for_large_sources_and_preserve_the_tail() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let repo = Repository::init(dir).unwrap();
    let mut clip = data();
    clip.resize((4 << 20) + 17, 37);
    fs::write(dir.join("mix.opus"), &clip).unwrap();
    repo.add("mix.opus").unwrap();
    repo.commit("long").unwrap();
    let args = ["opus-gain", "mix.opus", "--db", "-0.5", "-b", "gentle", "--indexed", "--json"];
    run(dir, &args).failure();
    run(dir, &["cat", "mix.opus", "--verify-only", "--build-index"]).success();
    let done = run(dir, &args).success();
    let report: serde_json::Value = serde_json::from_slice(&done.get_output().stdout).unwrap();
    assert_eq!(report["indexed"], true);
    assert_eq!(report["to_q8"], -128);
    let entry = repo
        .manifest_of(&repo.find_revision("gentle").unwrap())
        .unwrap()
        .remove("mix.opus")
        .unwrap();
    let actual = repo.reconstruct_entry_bytes(&entry).unwrap();
    assert_eq!(&actual[46..], &clip[46..]);
    assert_eq!(&actual[44..46], &[128, 255]);
    assert_eq!(actual.len(), clip.len());
}
