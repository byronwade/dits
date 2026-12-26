use dits_core::{
    assemble::Piece,
    jpeg::{shift, Change},
    recipe::Recipe,
    Hash, Hasher,
};

fn segment(out: &mut Vec<u8>, id: u8, contents: &[u8]) {
    out.extend([255, id]);
    out.extend(((contents.len() + 2) as u16).to_be_bytes());
    out.extend(contents);
}

// Two luma blocks in a grayscale image. Small canonical codes permit
// checking the entire file and all pad bits by hand.
fn image(extended: bool, restart: bool, bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![255, 216];
    let mut q = [8; 65];
    q[0] = 0;
    segment(&mut out, 219, &q);
    segment(&mut out, 192, &[8, 0, 8, 0, 16, 1, 1, 17, 0]);
    let mut dht = vec![0; 18];
    dht[1] = 1; // DC0 = 0
    if extended {
        dht[2] = 1;
        dht.push(1); // DC1 = 10
    }
    dht.extend([16, 1]); // AC EOB = 0
    dht.extend([0; 16]);
    segment(&mut out, 196, &dht);
    if restart {
        segment(&mut out, 221, &[0, 1]);
    }
    segment(&mut out, 218, &[1, 1, 0, 0, 63, 0]);
    out.extend(bytes);
    out.extend([255, 217]);
    out
}

fn check(data: &[u8], delta: i16, expected: &[u8], fixed: bool, intervals: usize) {
    let plan = shift(data, delta, true, fixed).unwrap();
    assert_eq!(plan.intervals, intervals);
    assert_eq!(plan.y_blocks, 2);
    assert_eq!(plan.expected, Hasher::hash(expected));
    let program = plan.recipe(Hash::ZERO, "a.jpg".to_string());
    assert_eq!(program.output_size().unwrap(), expected.len() as u64);
    let encoded = program.encode().unwrap();
    let mut result = Vec::<u8>::new();
    match Recipe::decode(&encoded).unwrap() {
        Recipe::Edit(e) => {
            assert!(fixed);
            result.extend_from_slice(data);
            for patch in e.patches {
                let at = patch.at as usize;
                result[at..at + patch.data.len()].copy_from_slice(&patch.data);
            }
        }
        Recipe::Assembly(a) => {
            assert!(!fixed);
            for piece in a.pieces {
                match piece {
                    Piece::Copy { at, length } => {
                        result.extend_from_slice(&data[at as usize..][..length as usize])
                    }
                    Piece::Literal(v) => result.extend(v),
                    Piece::Prefix(p) => result.extend(
                        p.replay(&data[p.at as usize..][..p.input as usize])
                            .unwrap(),
                    ),
                    _ => panic!("unexpected JPEG instruction"),
                }
            }
        }
        _ => panic!("unexpected JPEG program"),
    }
    assert_eq!(result, expected);
}

#[test]
fn one_byte_changes_both_blocks_and_a_restart_requires_two() {
    check(
        &image(true, false, &[0xa3]),
        -2,
        &image(true, false, &[0x83]),
        true,
        1,
    );
    let before = image(true, true, &[0xaf, 0xff, 0xd0, 0xaf]);
    let after = image(true, true, &[0x8f, 0xff, 0xd0, 0x8f]);
    check(&before, -2, &after, true, 2);
    let trial = shift(&before, -2, true, true).unwrap();
    assert!(matches!(trial.change, Change::Fixed(_)));
    assert_eq!(trial.positions, Some(2));
    check(&after, 2, &before, true, 2);
}

#[test]
fn changing_a_code_width_and_extending_a_table_preserve_the_suffix_bits() {
    let before = image(false, false, &[15]);
    let after = image(true, false, &[0xa3]);
    assert!(shift(&before, 1, true, true).is_err());
    let stats = shift(&before, 1, true, false).unwrap();
    assert_eq!(stats.codes_added, 1);
    assert_eq!(stats.repacked, 1);
    assert_eq!(stats.positions, None);
    check(&before, 1, &after, false, 1);
    check(&after, -1, &image(true, false, &[15]), false, 1);
    check(
        &image(false, true, &[0x3f, 255, 208, 0x3f]),
        1,
        &image(true, true, &[0xaf, 255, 208, 0xaf]),
        false,
        2,
    );
}

#[test]
fn quantization_restart_and_header_checks() {
    let mut file = image(true, true, &[0xaf, 255, 208, 0xaf]);
    file[7] = 6;
    assert!(shift(&file, -2, true, false).is_err());
    assert_eq!(shift(&file, -2, false, false).unwrap().dc, -3);
    file[7] = 16;
    assert_eq!(shift(&file, 1, false, false).unwrap().dc, 1);
    assert_eq!(shift(&file, -1, false, false).unwrap().dc, -1);
    assert!(shift(&file, 0, false, false).is_err());
    assert!(shift(&file, 256, false, false).is_err());
    assert!(shift(&file, i16::MIN, false, false).is_err());
    file[7] = 17;
    assert!(shift(&file, 1, false, false).is_err());
    file[7] = 8;
    for cut in 0..file.len() {
        assert!(shift(&file[..cut], -2, false, false).is_err());
    }
    let mut invalid = file.clone();
    invalid.push(0);
    assert!(shift(&invalid, -2, false, false).is_err());
    for (i, bad) in [
        (7, 0),
        (72, 194),
        (89, 2),
        (file.len() - 4, 209),
        (file.len() - 3, 0xae),
    ] {
        let mut test = file.clone();
        test[i] = bad;
        assert!(shift(&test, -2, false, false).is_err(), "position {i}");
    }
    for index in 0..file.len() {
        for byte in [0, 1, 2, 3, 16, 255, 254, 0x88, 0xcc] {
            let mut mutant = file.clone();
            mutant[index] = byte;
            let _ = shift(&mutant, -2, false, false);
        }
    }
}

#[test]
fn prepare_preserves_dc_removes_resets_and_bounds_every_shift() {
    for data in [
        image(false, false, &[15]),
        image(true, false, &[0xa3]),
        image(true, true, &[0xaf, 255, 208, 0x8f]),
    ] {
        let prep = dits_core::jpeg::prepare(&data).unwrap();
        assert_eq!(
            prep.restarts_removed,
            usize::from(data.windows(2).any(|w| w == [255, 208]))
        );
        assert_eq!(prep.y_blocks, 2);
        assert!(!prep.swapped_ac);
        assert_eq!(
            dits_core::jpeg::prepare(&prep.bytes).unwrap().bytes,
            prep.bytes
        );
        for delta in -255..=255 {
            if delta == 0 {
                continue;
            }
            let plan = shift(&prep.bytes, delta, true, true).unwrap();
            assert!(matches!(plan.positions, Some(1 | 2)));
            assert_eq!(plan.output, prep.bytes.len());
            assert_eq!(plan.intervals, 1);
            let Change::Fixed(p) = plan.change else {
                panic!("unexpected re-pack")
            };
            assert_eq!(p.len(), 1);
            assert!(p[0].at as usize >= prep.control_at);
            assert!(p[0].at as usize + p[0].data.len() <= prep.control_at + 2);
            let mut shifted = prep.bytes.clone();
            let at = p[0].at as usize;
            shifted[at..at + p[0].data.len()].copy_from_slice(&p[0].data);
            let reverse = shift(&shifted, -delta, true, true).unwrap();
            assert_eq!(reverse.expected, Hasher::hash(&prep.bytes));
        }
    }
}

#[test]
fn first_ac_in_the_all_ones_subtree_is_remapped_without_changing_tokens() {
    let mut data = image(false, false, &[15]);
    let dht = data.windows(2).position(|w| w == [255, 196]).unwrap();
    data[dht + 3] += 3;
    let start = dht + 4 + 18;
    data[start + 1..start + 5].copy_from_slice(&[1, 1, 1, 1]);
    data.splice(start + 17..start + 17, [1, 2, 3]);
    let j = data.len() - 3;
    // Two DC0 codes of one bit, each followed by EOB at 1110.
    data.splice(j..j + 1, [0b0111_0011, 0b1011_1111]);
    let prep = dits_core::jpeg::prepare(&data).unwrap();
    assert!(prep.swapped_ac);
    assert_eq!(prep.y_blocks, 2);
    for delta in [-255, -128, -1, 1, 127, 255] {
        let plan = shift(&prep.bytes, delta, true, true).unwrap();
        assert!(matches!(plan.positions, Some(1 | 2)));
    }
}
