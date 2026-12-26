//! Small, synthetic metadata vectors. Real decodes are in benchmarks/media.

use dits_core::{
    quantize::{atom, jpeg, ProRes, Scale, Scan},
    recipe::{Edit, Recipe, Transform},
    Hash,
};

fn atom_bytes(tag: &[u8; 4], contents: &[u8]) -> Vec<u8> {
    [
        ((contents.len() + 8) as u32).to_be_bytes().as_slice(),
        tag,
        contents,
    ]
    .concat()
}

fn numbers(nums: &[u32]) -> Vec<u8> {
    nums.iter().flat_map(|n| n.to_be_bytes()).collect()
}

fn movie(co64: bool) -> Vec<u8> {
    tables(co64, 32, [700, 531], false)
}

fn tables(co64: bool, at: u32, sizes: [u32; 2], uniform: bool) -> Vec<u8> {
    let mut entry = vec![0; 78];
    entry[7] = 1;
    entry[24..28].copy_from_slice(&[0, 160, 0, 96]);
    let stsd = [numbers(&[0, 1]), atom_bytes(b"apcn", &entry)].concat();
    let offsets = if co64 {
        atom_bytes(b"co64", &numbers(&[0, 2, 0, at, 0, at + sizes[0]]))
    } else {
        atom_bytes(b"stco", &numbers(&[0, 2, at, at + sizes[0]]))
    };
    let stbl = [
        atom_bytes(b"stsd", &stsd),
        atom_bytes(b"stsc", &numbers(&[0, 1, 1, 1, 1])),
        atom_bytes(
            b"stsz",
            &if uniform {
                numbers(&[0, sizes[0], 2])
            } else {
                numbers(&[0, 0, 2, sizes[0], sizes[1]])
            },
        ),
        offsets,
    ]
    .concat();
    let dref = [numbers(&[0, 1]), atom_bytes(b"url ", &numbers(&[1]))].concat();
    let minf = [
        atom_bytes(b"dinf", &atom_bytes(b"dref", &dref)),
        atom_bytes(b"stbl", &stbl),
    ]
    .concat();
    let mdia = [
        atom_bytes(b"hdlr", b"\0\0\0\0\0\0\0\0vide"),
        atom_bytes(b"minf", &minf),
    ]
    .concat();
    atom_bytes(b"trak", &atom_bytes(b"mdia", &mdia))
}

#[test]
fn sample_locations_are_verified_against_both_container_tables_and_frame_headers() {
    for co64 in [true, false] {
        let bytes = movie(co64);
        let track = ProRes::parse(&bytes, 32, 1231).unwrap();
        assert_eq!(track.sizes, [700, 531]);
        for n in 0..bytes.len() {
            assert!(ProRes::parse(&bytes[..n], 32, 1231).is_err());
        }
        assert!(ProRes::parse(&bytes, 32, 1230).is_err());
        assert!(ProRes::parse(&bytes, 33, 1231).is_err());
        assert!(ProRes::parse(&bytes.repeat(2), 32, 1231).is_err());
        let mut extra = bytes.clone();
        extra.extend(atom_bytes(b"mvex", &[]));
        assert!(ProRes::parse(&extra, 32, 1231).is_err());
        let mut header =
            b"\0\0\x02\xbcicpf\0\x94\0\0Lavc\0\xa0\0\x60\x80\0\x02\x02\x02\0\0\x03".to_vec();
        header.extend([4; 64]);
        header.extend([5; 64]);
        assert_eq!(track.luma(&header, 0).unwrap(), &[4; 64]);
        assert!(track.luma(&header, 1).is_err());
        for n in 0..header.len() {
            assert!(track.luma(&header[..n], 0).is_err());
        }
        for i in [3, 4, 8, 10, 17, 18, 20, 25, 27, 28, 92] {
            let mut bad = header.clone();
            bad[i] ^= if i == 20 || i == 28 {
                4
            } else if i == 92 {
                5
            } else {
                1
            };
            assert!(track.luma(&bad, 0).is_err(), "accepted wrong byte {i}");
        }
    }
    assert!(atom(&numbers(&[0, 1]), 100).is_err());
    assert!(atom(&numbers(&[1, 1, 0, 15]), 100).is_err());
    assert_eq!(
        atom(&numbers(&[1, 1, 1, 0]), 1u64 << 32).unwrap().length,
        1u64 << 32
    );
}

#[test]
fn jpeg_rejects_shared_or_redefined_tables_and_secondary_scans() {
    let mut data = b"\xff\xd8\xff\xdb\0\x84\0".to_vec();
    data.extend([7; 64]);
    data.push(1);
    data.extend([11; 64]);
    let frame = data.len();
    data.extend(b"\xff\xc0\0\x11\x08\0\x10\0\x10\x03\x01\x22\0\x02\x11\x01\x03\x11\x01");
    data.extend(b"\xff\xda\0\x0c\x03\x01\0\x02\x11\x03\x11\0\x3f\0");
    let header = jpeg(&data).unwrap();
    assert_eq!((header.offset, header.data_start), (7, data.len()));
    for n in 0..data.len() {
        assert!(jpeg(&data[..n]).is_err());
    }
    for (at, v) in [
        (frame + 1, 0xc2),
        (71, 0),
        (6, 16),
        (7, 0),
        (frame + 15, 0),
        (frame + 10, 2),
    ] {
        let mut bad = data.clone();
        bad[at] = v;
        assert!(jpeg(&bad).is_err(), "accepted wrong byte {at}");
    }
    let mut scan = Scan::default();
    for part in [&[3, 7, 255][..], &[0, 4, 255], &[0xd0, 255], &[0xd9]] {
        scan.feed(part).unwrap();
    }
    scan.finish().unwrap();
    for markers in [
        &[0xff, 0xd9][..],
        &[1, 0xff, 0xda],
        &[1, 0xff, 0xd9, 0],
        &[1, 0xff, 0xdb],
        &[1, 2],
    ] {
        let mut scan = Scan::default();
        assert!(scan.feed(markers).and_then(|_| scan.finish()).is_err());
    }
}

#[test]
fn repeated_and_adaptive_matrices_choose_exact_deterministic_representations() {
    for bad in [0, 499, 1000, 2001] {
        assert!(Scale::new(bad).is_err());
    }
    for adaptive in [false, true] {
        let mut scale = Scale::new(1500).unwrap();
        let mut data = vec![0; 100_000];
        let mut expected = data.clone();
        for i in 0..1000 {
            let at = i * 100 + i % 7;
            let value = (if adaptive { i % 249 + 5 } else { 11 }) as u8;
            scale.push(at as u64, &[value; 64]).unwrap();
            data[at..at + 64].fill(value);
            expected[at..at + 64].fill((value as u16 * 3).div_ceil(2).min(255) as u8);
        }
        let mut edit = Edit::source(Hash::ZERO, "media.mov".into(), data.len() as u64);
        assert_eq!(scale.finish(&mut edit).unwrap(), 64000);
        let Transform::Sites(s) = &edit.transform else {
            panic!("missing sites")
        };
        assert_eq!(s.is_lookup(), adaptive);
        let encoded = Recipe::Edit(edit).encode().unwrap();
        assert!(encoded.len() < 1500);
        let Recipe::Edit(decoded) = Recipe::decode(&encoded).unwrap() else {
            panic!("incorrect kind")
        };
        for (i, part) in data.chunks_mut(257).enumerate() {
            decoded.transform.apply((i * 257) as u64, part).unwrap();
        }
        assert!(data == expected);
    }
}
#[test]
fn repair_movie_sizes_and_offsets_even_when_a_uniform_table_must_grow() {
    for co64 in [false, true] {
        for wide in [false, true] {
            for (media, origin) in [(32u32, 4096u64), (4096, 16)] {
                for common in [false, true] {
                    let old = [700; 2];
                    let bytes = tables(co64, media, old, common);
                    let track = ProRes::parse(&bytes, u64::from(media), 1400).unwrap();
                    let wrap = |b: &[u8]| {
                        if wide {
                            [
                                numbers(&[1]),
                                b"moov".to_vec(),
                                ((b.len() + 16) as u64).to_be_bytes().to_vec(),
                                b.to_vec(),
                            ]
                            .concat()
                        } else {
                            atom_bytes(b"moov", b)
                        }
                    };
                    assert!(track.resize(origin, wide, &[100]).is_err());
                    assert!(track.resize(origin, wide, &[700, 0]).is_err());
                    assert!(track.resize(origin, wide, &old).unwrap().is_empty());
                    for (new, stays_common) in [
                        ([701, 699], false),
                        ([729, 739], false),
                        ([727, 727], common),
                    ] {
                        let mut result = wrap(&bytes);
                        let header = (result.len() - bytes.len()) as u64;
                        let mut edits = track.resize(origin, wide, &new).unwrap();
                        edits.sort_by_key(|item| std::cmp::Reverse(item.at));
                        for edit in edits {
                            let p = (edit.at + header - origin) as usize;
                            result.splice(p..p + edit.remove, edit.data);
                        }
                        let extra = if common && !stays_common && origin < u64::from(media) {
                            8
                        } else {
                            0
                        };
                        let expected = tables(co64, media + extra, new, stays_common);
                        assert_eq!(result, wrap(&expected));
                        let roundtrip = ProRes::parse(
                            &result[header as usize..],
                            u64::from(media + extra),
                            u64::from(new[0] + new[1]),
                        )
                        .unwrap();
                        assert_eq!(roundtrip.sizes, new);
                    }
                }
            }
        }
    }
}
