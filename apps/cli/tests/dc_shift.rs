//! A constant-luma synthetic ProRes table fixture. Decoded and per-byte
//! checks on real FFmpeg output also run in benchmarks/media/prores.py.

use std::fs;

use assert_cmd::Command;
use dits::store::Repository;
use dits_core::Hasher;

fn atom(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    [((8 + data.len()) as u32).to_be_bytes().as_slice(), kind, data].concat()
}

fn numbers(items: &[u32]) -> Vec<u8> {
    items.iter().flat_map(|v| v.to_be_bytes()).collect()
}

fn movie(first: &[u8], count: u32) -> Vec<u8> {
    sample_movie(first, count, false)
}

fn sample_movie(first: &[u8], count: u32, compact: bool) -> Vec<u8> {
    let mut sample = vec![0; 156];
    sample[4..8].copy_from_slice(b"icpf");
    sample[9] = 148;
    sample[17] = 16;
    sample[19] = 16;
    sample[20] = 128;
    sample[27] = 3;
    sample[28..].fill(4);
    let n = first.len() as u8;
    sample.extend([64, 0, 0, 0, 20 + n, 0, 1, 0, 0, 10 + n, 48, 1, 0, n, 0, 2]);
    sample.extend(first);
    sample.extend([130, 0, 130, 0]);
    let size = sample.len() as u32;
    sample[..4].copy_from_slice(&size.to_be_bytes());
    let mut entry = vec![0; 78];
    entry[7] = 1;
    entry[24..28].copy_from_slice(&[0, 16, 0, 16]);
    let sizes = if compact {
        numbers(&[0, size, count])
    } else {
        [numbers(&[0, 0, count]), numbers(&vec![size; count as usize])].concat()
    };
    let stbl = [
        atom(b"stsd", &[numbers(&[0, 1]), atom(b"apcn", &entry)].concat()),
        atom(b"stsc", &numbers(&[0, 1, 1, count, 1])),
        atom(b"stco", &numbers(&[0, 1, 24])),
        atom(b"stsz", &sizes),
    ]
    .concat();
    let dref = [numbers(&[0, 1]), atom(b"url ", &numbers(&[1]))].concat();
    let minf = [atom(b"dinf", &atom(b"dref", &dref)), atom(b"stbl", &stbl)].concat();
    let mdia = [atom(b"hdlr", b"\0\0\0\0\0\0\0\0vide"), atom(b"minf", &minf)].concat();
    [
        atom(b"ftyp", b"qt  \0\0\0\0"),
        atom(b"mdat", &sample.repeat(count as usize)),
        atom(b"moov", &atom(b"trak", &atom(b"mdia", &mdia))),
    ]
    .concat()
}

#[test]
fn fresh_branches_have_exact_seeks_correct_table_sizes_and_no_master_writes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = Repository::init(root).unwrap();
    let file = "clip.mov";
    let original = movie(&[0x82, 0x30], 1024);
    fs::write(root.join(file), &original).unwrap();
    repo.add(file).unwrap();
    repo.commit("initial").unwrap();
    let start = fs::read(root.join(".dits/index")).unwrap();
    let cli = |mode: &str, options: &[&str]| {
        Command::cargo_bin("dits")
            .unwrap()
            .current_dir(root)
            .args(["dc-shift", file, "--delta", "17", "--policy", mode, "--json"])
            .args(options)
            .assert()
    };
    cli("prefix", &["-b", "bad", "--max-dc-error", "2"]).failure();
    assert!(repo.find_revision("bad").is_err());
    for (policy, expected) in [
        ("prefix", &[0xfa, 0x30][..]),
        ("plane", &[0x3f, 0xa3]),
        ("frame", &[0x3f, 0xa3]),
        ("nearest", &[0x13, 0x08, 0xc0]),
    ] {
        let dry = cli(policy, &["--dry-run"]).success();
        let estimate: serde_json::Value = serde_json::from_slice(&dry.get_output().stdout).unwrap();
        assert!(estimate["commit"].is_null());
        assert_eq!(estimate["shifted"], 1024);
        let done = cli(policy, &["-b", policy]).success();
        let result: serde_json::Value = serde_json::from_slice(&done.get_output().stdout).unwrap();
        assert_eq!(estimate["recipe_bytes"], result["recipe_bytes"]);
        let entry = repo
            .manifest_of(&repo.find_revision(policy).unwrap())
            .unwrap()
            .remove(file)
            .unwrap();
        let new = movie(expected, 1024);
        assert_eq!(entry.content_hash, Hasher::hash(&new));
        assert!(repo.reconstruct_entry_bytes(&entry).unwrap() == new);
        if policy != "nearest" {
            assert!(entry.chunks[0].size < 128);
        }
        let map = repo.content_map(&entry).unwrap();
        for i in 1..=250 {
            let at = if i == 250 {
                new.len() - 1
            } else {
                (i * 13739) % new.len()
            };
            let mut read = [0u8; 257];
            let size = map.read_at(repo.objects(), at as u64, &mut read).unwrap();
            assert_eq!(read[..size], new[at..at + size]);
        }
    }
    cli("prefix", &["-b", "nested", "--from", "plane"]).failure();
    assert!(repo.find_revision("nested").is_err());
    assert!(fs::read(root.join(file)).unwrap() == original);
    assert_eq!(start, fs::read(root.join(".dits/index")).unwrap());
}
#[test]
fn repeated_frames_can_retain_a_single_size_in_the_container() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = Repository::init(root).unwrap();
    let file = "matching.mov";
    let original = sample_movie(&[0x82, 0x30], 2, true);
    fs::write(root.join(file), &original).unwrap();
    repo.add(file).unwrap();
    repo.commit("original").unwrap();
    Command::cargo_bin("dits")
        .unwrap()
        .current_dir(root)
        .args(["dc-shift", file, "--delta", "17", "--policy", "nearest", "-b", "result"])
        .assert()
        .success();
    let entry = repo
        .manifest_of(&repo.find_revision("result").unwrap())
        .unwrap()
        .remove(file)
        .unwrap();
    assert_eq!(
        repo.reconstruct_entry_bytes(&entry).unwrap(),
        sample_movie(&[0x13, 0x08, 0xc0], 2, true)
    );
    assert_eq!(fs::read(root.join(file)).unwrap(), original);
}
