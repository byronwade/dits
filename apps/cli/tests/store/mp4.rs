//! Restoring MP4 and MOV files exactly, whatever their structure.
//!
//! Dits stores the structure of these files separately from their media. That
//! is only allowed if both halves always go back together into the same bytes.

use crate::support::{media, Fixture};

fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut atom = (body.len() as u32 + 8).to_be_bytes().to_vec();
    atom.extend_from_slice(kind);
    atom.extend_from_slice(body);
    atom
}

fn large_atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut atom = 1u32.to_be_bytes().to_vec();
    atom.extend_from_slice(kind);
    atom.extend_from_slice(&(body.len() as u64 + 16).to_be_bytes());
    atom.extend_from_slice(body);
    atom
}

fn open_ended_atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut atom = 0u32.to_be_bytes().to_vec();
    atom.extend_from_slice(kind);
    atom.extend_from_slice(body);
    atom
}

fn ftyp() -> Vec<u8> {
    atom(b"ftyp", b"isom\0\0\x02\0isomiso2avc1mp41")
}

/// A movie header with one track whose chunk offsets are `offsets`.
fn moov(offsets: &[u64], wide: bool) -> Vec<u8> {
    let mut table = vec![0u8; 4];
    table.extend_from_slice(&(offsets.len() as u32).to_be_bytes());
    for offset in offsets {
        if wide {
            table.extend_from_slice(&offset.to_be_bytes());
        } else {
            table.extend_from_slice(&(*offset as u32).to_be_bytes());
        }
    }
    let stbl = atom(b"stbl", &atom(if wide { b"co64" } else { b"stco" }, &table));
    let minf = atom(b"minf", &stbl);
    let mdia = atom(b"mdia", &[atom(b"hdlr", &[0; 24]), minf].concat());
    let trak = atom(b"trak", &[atom(b"tkhd", &[0; 84]), mdia].concat());
    atom(b"moov", &[atom(b"mvhd", &[0; 100]), trak].concat())
}

#[track_caller]
fn assert_round_trip(name: &str, content: &[u8]) {
    let fixture = Fixture::new();
    let commit = fixture.commit_file(name, content);
    // Through a full restore.
    fixture.remove(name);
    fixture.repo.checkout(&commit).unwrap();
    assert!(fixture.read(name) == content, "checkout changed {name}");
    // Through the in-memory path that diff, archive, and the mount use.
    let tree = fixture.repo.manifest_of(&commit).unwrap();
    let bytes = fixture
        .repo
        .reconstruct_entry_bytes(tree.get(name).unwrap())
        .unwrap();
    assert!(bytes == content, "reading changed {name}");
    // Through the reader that gives access to any part.
    let mut reader = fixture.repo.open_entry(tree.get(name).unwrap()).unwrap();
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut reader, &mut bytes).unwrap();
    assert!(bytes == content, "streaming changed {name}");
    fixture.assert_clean();
}

#[test]
fn every_arrangement_of_atoms_is_restored_exactly() {
    let payload = media(1, 200_000);
    let ftyp = ftyp();
    let head = moov(&[0, 1_000, 2_000], false).len() as u64;
    let fast_start = |offset: u64| moov(&[offset, offset + 1_000, offset + 2_000], false);
    let start = ftyp.len() as u64 + head + 8;

    let cases: Vec<(&str, Vec<Vec<u8>>)> = vec![
        ("movie header first", vec![ftyp.clone(), fast_start(start), atom(b"mdat", &payload)]),
        (
            "media first",
            vec![ftyp.clone(), atom(b"mdat", &payload), fast_start(ftyp.len() as u64 + 8)],
        ),
        (
            "64-bit media size",
            vec![ftyp.clone(), fast_start(start + 8), large_atom(b"mdat", &payload)],
        ),
        (
            "media to the end of the file",
            vec![ftyp.clone(), fast_start(start), open_ended_atom(b"mdat", &payload)],
        ),
        (
            "64-bit chunk offsets",
            vec![ftyp.clone(), moov(&[start + 12, start + 1_012], true), atom(b"mdat", &payload)],
        ),
        (
            "two media atoms",
            vec![
                ftyp.clone(),
                fast_start(start),
                atom(b"mdat", &payload),
                atom(b"mdat", &media(2, 200_000)),
            ],
        ),
        (
            "equal atoms with different content",
            vec![
                ftyp.clone(),
                atom(b"free", &[b'A'; 200]),
                atom(b"free", &[b'B'; 200]),
                atom(b"uuid", &[1; 40]),
                atom(b"uuid", &[2; 40]),
                fast_start(start + 512),
                atom(b"mdat", &payload),
            ],
        ),
        (
            "fragments",
            vec![
                ftyp.clone(),
                moov(&[], false),
                atom(b"moof", &[3; 200]),
                atom(b"mdat", &payload[..50_000]),
                atom(b"moof", &[4; 200]),
                atom(b"mdat", &payload[50_000..]),
                atom(b"mfra", &[5; 100]),
            ],
        ),
        (
            "bytes after the last atom",
            vec![ftyp.clone(), fast_start(start), atom(b"mdat", &payload), b"JUNK".to_vec()],
        ),
        ("no file type", vec![fast_start(head + 8), atom(b"mdat", &payload)]),
        (
            "wide padding",
            vec![ftyp.clone(), atom(b"wide", b""), atom(b"mdat", &payload), fast_start(40)],
        ),
        ("empty media", vec![ftyp.clone(), fast_start(start), atom(b"mdat", b"")]),
        (
            "offsets that point outside the media",
            vec![ftyp.clone(), moov(&[3, u64::from(u32::MAX), 0], false), atom(b"mdat", &payload)],
        ),
        ("only a file type", vec![ftyp.clone()]),
        ("not an MP4 at all", vec![payload.clone()]),
        ("nothing", vec![]),
    ];
    for (name, parts) in cases {
        println!("{name}");
        for extension in ["mp4", "MOV", "m4a"] {
            assert_round_trip(&format!("clip.{extension}"), &parts.concat());
        }
    }
}

#[test]
fn arbitrary_structures_are_restored_exactly() {
    let mut seed = 0x1234_5678_9abc_def1u64;
    let mut random = move |limit: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % limit
    };
    let kinds = [b"ftyp", b"moov", b"mdat", b"free", b"skip", b"uuid", b"wide", b"moof", b"udta"];
    for _ in 0..120 {
        let mut file = Vec::new();
        for _ in 0..random(7) {
            let length = random(3_000) as usize;
            let body = match random(4) {
                0 => moov(&[random(5_000), random(5_000)], random(2) == 0)[8..].to_vec(),
                _ => media(random(1 << 40), length),
            };
            let kind = kinds[random(kinds.len() as u64) as usize];
            file.extend(match random(5) {
                0 => large_atom(kind, &body),
                1 => open_ended_atom(kind, &body),
                _ => atom(kind, &body),
            });
        }
        // Damage a few of them.
        if random(3) == 0 && !file.is_empty() {
            let position = random(file.len() as u64) as usize;
            file[position] ^= 1 << random(8);
        }
        if random(4) == 0 {
            file.truncate(random(file.len() as u64 + 1) as usize);
        }
        assert_round_trip("clip.mp4", &file);
    }
}

#[test]
fn editing_the_structure_does_not_store_the_media_again() {
    let payload = media(1, 2_000_000);
    let ftyp = ftyp();
    let build = |padding: usize| {
        let free = atom(b"free", &vec![0; padding]);
        let start = (ftyp.len() + moov(&[0], false).len() + free.len() + 8) as u64;
        [ftyp.clone(), moov(&[start], false), free, atom(b"mdat", &payload)].concat()
    };
    let fixture = Fixture::new();
    fixture.commit_file("clip.mp4", build(100));
    // Every byte of the media moves, and so does every chunk offset.
    fixture.write("clip.mp4", build(977));
    let result = fixture.repo.add("clip.mp4").unwrap();
    assert_eq!(result.new_chunks, 0);
    assert!(result.new_bytes < 5_000, "{} new bytes", result.new_bytes);
}
