//! Reading any part of a recorded file without writing it anywhere.

use std::io::{Read, Seek, SeekFrom};

use dits::core::ManifestEntry;

use crate::support::{media, Fixture};

fn entry(fixture: &Fixture, path: &str) -> ManifestEntry {
    let tree = fixture.repo.head_tree().unwrap();
    tree.get(path).unwrap().clone()
}

/// Compare the reader with the real content at many positions and sizes.
#[track_caller]
fn assert_readable(fixture: &Fixture, path: &str, content: &[u8]) {
    let entry = entry(fixture, path);
    let mut reader = fixture.repo.open_entry(&entry).unwrap();
    assert_eq!(reader.size(), content.len() as u64);

    let mut complete = Vec::new();
    reader.read_to_end(&mut complete).unwrap();
    assert!(complete == content, "{path}: reading all of it gave something else");
    reader.verify_to_end().unwrap();

    let mut reader = fixture.repo.open_entry(&entry).unwrap();
    let map = fixture.repo.content_map(&entry).unwrap();
    let mut state = 7usize;
    for _ in 0..200 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        let start = (state >> 20) % (content.len() + 10);
        let length = (state >> 7) % 5_000;
        let expected = &content[start.min(content.len())..(start + length).min(content.len())];

        reader.seek(SeekFrom::Start(start as u64)).unwrap();
        let mut part = Vec::new();
        (&mut reader)
            .take(length as u64)
            .read_to_end(&mut part)
            .unwrap();
        assert!(part == expected, "{path}: wrong bytes at {start}+{length}");

        let mut buffer = vec![0; length];
        let count = map
            .read_at(fixture.repo.objects(), start as u64, &mut buffer)
            .unwrap();
        assert!(buffer[..count] == *expected, "{path}: wrong bytes at {start}+{length}");
    }
}

#[test]
fn every_kind_of_file_can_be_read_in_parts() {
    let fixture = Fixture::new();
    let text = "one line\n".repeat(3_000);
    let binary = media(1, 900_000);
    fixture.write("notes.txt", &text);
    fixture.write("take.raw", &binary);
    fixture.write("empty.raw", b"");
    fixture.commit("files");
    assert_readable(&fixture, "notes.txt", text.as_bytes());
    assert_readable(&fixture, "take.raw", &binary);
    assert_readable(&fixture, "empty.raw", b"");
}

#[test]
fn a_damaged_chunk_is_an_error_and_never_wrong_bytes() {
    let fixture = Fixture::new();
    fixture.commit_file("take.raw", media(2, 900_000));
    let entry = entry(&fixture, "take.raw");
    let damaged = &entry.chunks[1];
    let hex = damaged.hash.to_hex();
    let stored = walkdir::WalkDir::new(fixture.repo.dits_dir().join("objects"))
        .into_iter()
        .filter_map(Result::ok)
        .find(|file| {
            file.path()
                .to_string_lossy()
                .replace('/', "")
                .ends_with(&hex)
        })
        .unwrap()
        .into_path();
    let mut bytes = std::fs::read(&stored).unwrap();
    bytes[100] ^= 1;
    std::fs::remove_file(&stored).unwrap();
    std::fs::write(&stored, bytes).unwrap();

    let mut reader = fixture.repo.open_entry(&entry).unwrap();
    // What comes before the damage is fine.
    let mut before = vec![0; entry.chunks[0].size as usize];
    reader.read_exact(&mut before).unwrap();
    let error = reader.read_exact(&mut [0; 10]).unwrap_err();
    assert!(error.to_string().contains("take.raw"), "{error}");
}

#[test]
fn a_file_read_with_gaps_is_not_reported_as_verified() {
    let fixture = Fixture::new();
    fixture.commit_file("take.raw", media(3, 300_000));
    let entry = entry(&fixture, "take.raw");
    let mut reader = fixture.repo.open_entry(&entry).unwrap();
    reader.seek(SeekFrom::Start(1_000)).unwrap();
    assert!(reader.verify_to_end().is_err());

    // Starting over makes it whole again.
    let mut reader = fixture.repo.open_entry(&entry).unwrap();
    reader.seek(SeekFrom::Start(1_000)).unwrap();
    reader.rewind().unwrap();
    reader.verify_to_end().unwrap();
}

#[test]
fn seeking_before_the_start_is_refused() {
    let fixture = Fixture::new();
    fixture.commit_file("take.raw", media(4, 1_000));
    let mut reader = fixture
        .repo
        .open_entry(&entry(&fixture, "take.raw"))
        .unwrap();
    assert!(reader.seek(SeekFrom::Current(-1)).is_err());
    assert_eq!(reader.seek(SeekFrom::End(-10)).unwrap(), 990);
    let mut rest = Vec::new();
    reader.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, media(4, 1_000)[990..]);
}
