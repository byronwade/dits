use dits_core::{
    assemble::{Assembly, Piece},
    recipe::{Recipe, MAX_LOGICAL},
    reverse::{photo, Axis, Reverse},
    Hash,
};

#[test]
fn generation_ten_vector_and_malformed_declarations() {
    let spec = Reverse::new(0, 3, 2, 1, 2).unwrap();
    let plan = Assembly::reverse(Hash::ZERO, "r".into(), 14, spec).unwrap();
    assert_eq!(plan.reversal(), Some(spec));
    let value = Recipe::Assembly(plan);
    let bytes = hex::decode(format!(
        "444954535243500103{}0100720e0000000000000001000000060003020102",
        "00".repeat(32)
    ))
    .unwrap();
    assert_eq!(value.encode().unwrap(), bytes);
    assert_eq!(Recipe::decode(&bytes).unwrap(), value);
    for n in 0..bytes.len() {
        assert!(Recipe::decode(&bytes[..n]).is_err());
    }
    for (pos, x) in [(0, 0), (1, 1), (2, 0), (3, 1), (4, 2), (5, 0)] {
        let mut bad = bytes.clone();
        bad[bytes.len() - 6 + pos] = x;
        assert!(Recipe::decode(&bad).is_err(), "{pos}");
    }
    let mut long = bytes.clone();
    long.splice(bytes.len() - 5..bytes.len() - 4, [128, 0]);
    assert!(Recipe::decode(&long).is_err());
    assert!(Assembly::reverse(Hash::ZERO, "a".into(), 13, spec).is_err());
    for (at, unit, items, pad, groups) in [
        (0, 0, 2, 0, 1),
        (0, 1, 0, 0, 1),
        (0, 1, 2, 0, 0),
        (u64::MAX, 1, 2, 0, 1),
        (0, u64::MAX, 2, 0, 1),
        (0, 3, 2, u64::MAX, 1),
        (0, 2, 3, 0, u64::MAX),
        (0, 1, MAX_LOGICAL, 0, 2),
    ] {
        assert!(Reverse::new(at, unit, items, pad, groups).is_err());
    }
    let mut changing = Assembly::reverse(
        Hash::ZERO,
        "r".into(),
        32,
        Reverse::new(3, 1, 3, 0, 4).unwrap(),
    )
    .unwrap();
    assert_eq!(changing.output_size().unwrap(), 32);
    changing.pieces[0] = Piece::Copy { at: 1, length: 3 };
    assert!(changing.output_size().is_err());
    changing.pieces[0] = Piece::Copy { at: 0, length: 3 };
    changing.pieces[2] = Piece::Literal(vec![0; 17]);
    assert!(changing.output_size().is_err());
}

#[test]
fn seek_at_every_byte_including_padding_across_multiple_groups() {
    for unit in 1..=7 {
        for width in 2..=7 {
            for pad in 0..=4 {
                let row = unit * width + pad;
                let n = row * 5;
                let op = Reverse::new(11, unit as u64, width as u64, pad as u64, 5).unwrap();
                let original: Vec<_> = (0..n + 20).map(|i| (i * 43 + 17) as u8).collect();
                let mut expected = original.clone();
                for r in 0..5 {
                    for c in 0..width {
                        let index = 11 + r * row + c * unit;
                        let at = 11 + r * row + (width - 1 - c) * unit;
                        expected[index..index + unit].copy_from_slice(&original[at..at + unit]);
                    }
                }
                assert!(op.matches(&original, &expected));
                assert!(!op.matches(&original, &original));
                assert!(op.matches(&expected, &original));
                for at in 0..=n {
                    for amount in [0, 1, 2, 5, row + 1, 2 * row + unit, n] {
                        let mut target = vec![0xa5; amount];
                        let mut calls = 0;
                        let mut received = 0;
                        let size = op
                            .read(at as u64, &mut target, |offset, bytes| {
                                calls += 1;
                                received += bytes.len();
                                let start = offset as usize;
                                bytes.copy_from_slice(&original[start..start + bytes.len()]);
                                Ok::<_, ()>(())
                            })
                            .unwrap();
                        assert!(calls <= 7);
                        assert_eq!(received, size);
                        assert_eq!(size, amount.min(n - at));
                        assert_eq!(target[..size], expected[11 + at..11 + at + size]);
                        assert!(target[size..].iter().all(|&x| x == 0xa5));
                    }
                }
            }
        }
    }
}

#[test]
fn a_reverse_seek_into_a_terabyte_needs_only_the_requested_bytes() {
    let unit = 500_000_000_000;
    let op = Reverse::new(0, unit, 2, 0, 1).unwrap();
    let mut out = [0; 7];
    let mut visits = Vec::new();
    assert_eq!(
        op.read(unit - 2, &mut out, |at, b| {
            visits.push((at, b.len()));
            Ok::<_, ()>(())
        }),
        Ok(7)
    );
    assert_eq!(visits, [(2 * unit - 2, 2), (0, 5)]);
    assert_eq!(op.read(44, &mut out, |_, _| Err("read")), Err("read"));
    assert_eq!(op.read(u64::MAX, &mut out, |_, _| Err("read")), Ok(0));
}

#[test]
fn reject_inconsistent_rasters_and_preserve_rows() {
    let head = b"P6\n3 2\n255\n";
    let size = head.len() as u64 + 18;
    assert_eq!(
        photo(head, size, Axis::Horizontal).unwrap().parameters(),
        [size - 18, 3, 3, 0, 2]
    );
    assert_eq!(
        photo(head, size, Axis::Vertical).unwrap().parameters(),
        [size - 18, 9, 2, 0, 1]
    );
    assert!(photo(head, size - 1, Axis::Horizontal).is_err());
    for bad in [
        &b"II*\0\xff\xff\xff\xff"[..],
        b"MM\0*\0\0\0\x08\x03\0",
        b"II*\0",
        b"P5\n0 1\n255\n",
    ] {
        assert!(photo(bad, 4096, Axis::Horizontal).is_err());
    }
}

#[test]
fn infer_whole_records_rows_or_planes_without_a_format() {
    for (unit, items, groups) in [
        (1, 4, 1321),
        (3, 257, 128),
        (7680, 23, 4),
        (1_009_193, 3, 1),
        (50, 27, 15),
    ] {
        let n = unit * items * groups;
        let input: Vec<_> = (0..n)
            .map(|i| (i * 117 + i / 15 + i / 65_537) as u8)
            .collect();
        let mut output: Vec<u8> = input
            .chunks_exact(unit * items)
            .flat_map(|group| group.rchunks_exact(unit).flatten().copied())
            .collect();
        let found = dits_core::reverse::infer_packed(&input, &output).unwrap();
        assert_eq!(
            found.parameters(),
            [0, unit as u64, items as u64, 0, groups as u64]
        );
        output[n / 3] ^= 1;
        assert!(dits_core::reverse::infer_packed(&input, &output).is_none());
    }
}
