use std::{
    fs,
    io::{Seek, SeekFrom, Write},
};

use super::support::Project;

fn atom(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
    [((body.len() + 8) as u32).to_be_bytes().as_slice(), tag, body].concat()
}

#[test]
fn inspect_and_roundtrip_restore_original_order_headers_offsets_and_padding() {
    let p = Project::new();
    for (i, header) in [
        b"\0\0\0\x0cmdat".to_vec(),
        b"\0\0\0\x01mdat\0\0\0\0\0\0\0\x14".to_vec(),
        b"\0\0\0\0mdat".to_vec(),
    ]
    .into_iter()
    .enumerate()
    {
        let ftyp = atom(b"ftyp", b"isom\0\0\0\0isom");
        let free = atom(b"free", b"first");
        let payload = [header, b"data".to_vec()].concat();
        let moov = atom(
            b"moov",
            &[
                atom(b"stco", b"\0\0\0\0\0\0\0\x01\0\0\0\xa0"),
                atom(b"co64", b"\0\0\0\0\0\0\0\x01\x80\0\0\0\0\0\0\0"),
            ]
            .concat(),
        );
        let source = if i == 0 {
            [ftyp, payload, free, moov].concat()
        } else {
            [ftyp, moov, free, payload].concat()
        };
        let name = format!("v{i}.mov");
        let out = format!("copy{i}.mov");
        p.write(&name, &source);
        assert!(p.ok(&["inspect", &name]).contains("structure only"));
        assert!(p
            .ok(&["inspect", &name, "--verify"])
            .contains(&dits::core::Hasher::hash(&source).to_string()));
        p.ok(&["roundtrip", &name, &out]);
        assert_eq!(fs::read(p.path(&out)).unwrap(), source);
        p.fails(&["roundtrip", &name, &name]);
        p.fails(&["roundtrip", &name, &out]);
        p.fails(&["roundtrip", &name, ".dits/forbidden"]);
        assert_eq!(fs::read(p.path(&name)).unwrap(), source);
        assert!(!p.exists(".dits/forbidden"));
    }
}

#[test]
fn refuse_bad_layouts_without_publishing_an_output_or_loading_oversized_atoms() {
    let p = Project::new();
    let ftyp = atom(b"ftyp", b"test");
    let mut nested = atom(b"moov", b"");
    for _ in 0..128 {
        nested = atom(b"moov", &nested);
    }
    for malformed in [
        nested,
        atom(b"moov", &atom(b"stco", b"\0\0\0\0\xff\xff\xff\xff")),
        b"\0\0\0\x01moov\xff\xff\xff\xff\xff\xff\xff\xff".to_vec(),
        [atom(b"moov", b""), atom(b"mdat", b"unaccounted")].concat(),
    ] {
        p.write("bad.mp4", [ftyp.clone(), malformed, atom(b"mdat", b"bytes")].concat());
        p.fails(&["roundtrip", "bad.mp4", "partial"]);
        p.fails(&["inspect", "bad.mp4", "--verify"]);
        assert!(!p.exists("partial"));
    }
    let mut huge = fs::File::create(p.path("sparse.mp4")).unwrap();
    huge.write_all(&ftyp).unwrap();
    huge.write_all(&atom(b"moov", b"")).unwrap();
    huge.write_all(b"\0\0\0\x01free").unwrap();
    huge.write_all(&1_000_000_000_000u64.to_be_bytes()).unwrap();
    huge.seek(SeekFrom::Current(1_000_000_000_000 - 16))
        .unwrap();
    huge.write_all(&atom(b"mdat", b"data")).unwrap();
    drop(huge);
    p.ok(&["inspect", "sparse.mp4"]);
    p.fails(&["roundtrip", "sparse.mp4", "partial"]);
    assert!(!p.exists("partial"));
}
