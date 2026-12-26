use dits_core::{
    assemble::{Assembly, Piece},
    column::{Column, Key, Layout},
    recipe::{Recipe, MAX_LOGICAL},
    weighted::{control, palette, IDENTITY},
    Hash, Hasher,
};

fn layout() -> Layout {
    Layout {
        at: 16,
        length: 40,
        table: 0,
        records: 4,
        stride: 2,
        phase: 1,
        within: 2,
        width: 3,
    }
}

fn table(sizes: &[u32]) -> Vec<u8> {
    sizes.iter().flat_map(|n| n.to_be_bytes()).collect()
}

#[test]
fn canonical_vector_and_cross_generation_decoding() {
    let op = Column::new(layout(), vec![0xaa, 0xbb, 0xcc], vec![]).unwrap();
    let assembly = Assembly::column(Hash::ZERO, "v".into(), 56, op).unwrap();
    let recipe = Recipe::Assembly(assembly.clone());
    let bytes = hex::decode(format!(
        "444954535243500103{}01007638000000000000000200000000001004102800040201020300aabbcc",
        "00".repeat(32)
    ))
    .unwrap();
    assert_eq!(recipe.encode().unwrap(), bytes);
    assert_eq!(Recipe::decode(&bytes).unwrap(), recipe);
    for i in 0..bytes.len() {
        assert!(Recipe::decode(&bytes[..i]).is_err())
    }
    for (i, x) in [
        (7, 2),
        (44, 55),
        (58, 15),
        (59, 3),
        (59, 5),
        (60, 15),
        (61, 41),
        (62, 1),
        (63, 0),
        (64, 0),
        (65, 2),
        (67, 0),
        (68, 1),
    ] {
        let mut bad = bytes.clone();
        bad[i] = x;
        assert!(Recipe::decode(&bad).is_err(), "accepted {i}={x}");
    }
    let mut nonminimal = bytes.clone();
    nonminimal.splice(60..61, [144, 0]);
    assert!(Recipe::decode(&nonminimal).is_err());
    let mut invalid = assembly;
    invalid.pieces[0] = Piece::Fill {
        length: 16,
        value: 0,
    };
    assert!(invalid.output_size().is_err());
    // Generation 7's DC vector remains decodable.
    let old = hex::decode(format!(
        "444954535243500103{}0100767401000000000000020000000000100303110010e40208020201",
        "00".repeat(32)
    ))
    .unwrap();
    assert_eq!(Recipe::decode(&old).unwrap().encode().unwrap(), old);
}

#[test]
fn all_partial_reads_match_and_only_selected_records_change() {
    let field = Column::new(layout(), vec![41, 42, 43], vec![]).unwrap();
    let index = field.index(&table(&[8, 12, 15, 5])).unwrap();
    let original: Vec<u8> = (0..40).collect();
    let mut expected = original.clone();
    expected[10..13].copy_from_slice(&[41, 42, 43]);
    expected[37..40].copy_from_slice(&[41, 42, 43]);
    for i in 0..=40 {
        for j in i..=40 {
            let mut data = original[i..j].to_vec();
            index.apply(i as u64, &mut data);
            assert_eq!(data, expected[i..j])
        }
    }
    assert_eq!(index.source_start(), 16);
    let mut data = [1; 10];
    index.apply(u64::MAX - 3, &mut data);
    assert_eq!(data, [1; 10]);
}

#[test]
fn keys_hold_interpolate_and_round_ties_to_even_on_both_slopes() {
    let spec = Layout {
        at: 0,
        table: 110,
        length: 110,
        records: 11,
        phase: 0,
        stride: 1,
        within: 1,
        width: 1,
    };
    let keys = vec![
        Key { item: 1, value: 7 },
        Key { item: 5, value: 9 },
        Key { item: 9, value: 7 },
    ];
    let words: Vec<u8> = (0..=255).collect();
    let field = Column::new(spec, words.clone(), keys.clone()).unwrap();
    let expected = [7, 7, 8, 8, 8, 9, 8, 8, 8, 7, 7];
    for (i, v) in expected.iter().enumerate() {
        assert_eq!(field.value(i as u32).unwrap(), &[*v])
    }
    assert!(field.value(11).is_none());
    let op =
        Recipe::Assembly(Assembly::column(Hash::ZERO, "v".into(), 154, field.clone()).unwrap());
    assert_eq!(Recipe::decode(&op.encode().unwrap()).unwrap(), op);
    let index = field.index(&table(&[10; 11])).unwrap();
    let mut buf = [0; 110];
    index.apply(0, &mut buf);
    for i in 0..11 {
        assert_eq!(buf[i * 10 + 1], expected[i])
    }
    for bad in [
        vec![keys[0]],
        vec![keys[1], keys[0]],
        vec![keys[0], keys[0]],
        vec![keys[0], keys[2]],
        vec![keys[1], Key { item: 11, value: 8 }],
    ] {
        assert!(Column::new(spec, words.clone(), bad).is_err())
    }
}

#[test]
fn malformed_columns_are_rejected_before_or_during_indexing() {
    let l = layout();
    for spec in [
        Layout { records: 0, ..l },
        Layout {
            records: 1 << 21,
            ..l
        },
        Layout { table: 1, ..l },
        Layout {
            table: u64::MAX,
            ..l
        },
        Layout { stride: 5, ..l },
        Layout { phase: 2, ..l },
        Layout {
            within: u32::MAX,
            ..l
        },
        Layout { length: 11, ..l },
        Layout { width: 257, ..l },
        Layout {
            at: MAX_LOGICAL - 39,
            ..l
        },
        Layout {
            length: u64::MAX,
            ..l
        },
    ] {
        assert!(spec.validate(MAX_LOGICAL).is_err(), "{spec:?}")
    }
    assert!(Column::new(l, vec![1, 2], vec![]).is_err());
    let op = Column::new(l, vec![1, 2, 3], vec![]).unwrap();
    for bad in [
        vec![1, 2, 3],
        vec![0, 10, 20, 10],
        vec![10, 11, 10, 10],
        vec![20, 4, 6, 10],
        vec![10, 10, 10, 10, 10],
    ] {
        assert!(op.clone().index(&table(&bad)).is_err())
    }
}

#[test]
fn all_offsets_match_the_independently_enumerated_hevc_headers() {
    let words = palette();
    assert_eq!(control(0), IDENTITY);
    assert_eq!(words[145], [0x11, 0xa0, 0x88]);
    assert_eq!(words[0], [0xe8, 0x04, 0x04]);
    assert_eq!(words[255], [0x5a, 0x03, 0xf8]);
    assert_eq!(
        Hasher::hash(words.as_flattened()).to_hex(),
        "bb4107465731e9a461a4c843181b45e2fdc9a563d043a8af7e95db0236715f40"
    );
    let mut hist = [0; 4];
    for w in words {
        assert_eq!(w[2] & 3, 0);
        hist[w.iter().zip(IDENTITY).filter(|(a, b)| **a != *b).count()] += 1;
    }
    assert_eq!(hist, [1, 2, 54, 199])
}
