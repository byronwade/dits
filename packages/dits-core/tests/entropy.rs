use dits_core::{
    assemble::{Assembly, Piece},
    entropy::{Prefix, MAX_BUFFER},
    recipe::Recipe,
    Hash,
};

// A deliberately slow independent representation, with one bool per bit.
fn stuffed(mut bits: Vec<bool>) -> Vec<u8> {
    bits.resize(bits.len().next_multiple_of(8), true);
    let mut data = Vec::new();
    for group in bits.as_chunks::<8>().0 {
        let byte = group.iter().fold(0u8, |s, &v| (s << 1) | u8::from(v));
        data.push(byte);
        if byte == 255 {
            data.push(0);
        }
    }
    data
}

#[test]
fn all_prefix_widths_alignments_and_escape_boundaries() {
    for i in 1..=32u8 {
        for j in 1..=32u8 {
            for pad in 0..8u8 {
                let source: Vec<_> = (0..(72 - pad))
                    .map(|k| !(12..53).contains(&k) || (k ^ i ^ j) % 3 != 0)
                    .collect();
                let mut value = 0xacff_7ffb_u32 >> (32 - j);
                if i.is_multiple_of(7) {
                    value = u32::MAX >> (32 - j);
                }
                let input = stuffed(source.clone());
                let target = stuffed(
                    (0..j)
                        .rev()
                        .map(|bit| (value >> bit) & 1 == 1)
                        .chain(source[usize::from(i)..].iter().copied())
                        .collect(),
                );
                let (code, bytes) = Prefix::plan(0, &input, i, pad, j, value).unwrap();
                assert_eq!(bytes, target);
                assert_eq!(code.replay(&input).unwrap(), target);
                assert_eq!(code.output as usize, target.len());
            }
        }
    }
}

fn recipe(p: Prefix) -> Recipe {
    Recipe::Assembly(Assembly {
        manifest: Hash::ZERO,
        path: "m".into(),
        source_size: 16,
        pieces: vec![Piece::Copy { at: 0, length: 1 }, Piece::Prefix(p)],
    })
}

#[test]
fn prefix_vector_and_older_copy_encoding() {
    let (p, bytes) = Prefix::plan(1, &[0x7f, 0xfb], 2, 1, 3, 7).unwrap();
    assert_eq!(bytes, [0xff, 0, 0xfd]);
    let r = recipe(p);
    let wire = hex::decode(format!(
        "444954535243500103{}01006d1000000000000000020000000000010501020302010307",
        "00".repeat(32)
    ))
    .unwrap();
    assert_eq!(r.encode().unwrap(), wire);
    assert_eq!(Recipe::decode(&wire).unwrap(), r);
    for cut in 0..wire.len() {
        assert!(Recipe::decode(&wire[..cut]).is_err());
    }
    let mut old = wire[..wire.len() - 8].to_vec();
    old[52] = 1;
    assert_eq!(Recipe::decode(&old).unwrap().encode().unwrap(), old);
    for (from_end, new) in [
        (1, 8),
        (2, 33),
        (3, 8),
        (4, 0),
        (5, 0),
        (6, 0),
        (7, 16),
        (8, 251),
    ] {
        let mut broken = wire.clone();
        broken[wire.len() - from_end] = new;
        assert!(Recipe::decode(&broken).is_err(), "{from_end}");
    }
    let mut overlong = wire[..wire.len() - 1].to_vec();
    overlong.extend([0x87, 0]);
    assert!(Recipe::decode(&overlong).is_err());
}

#[test]
fn malformed_escapes_padding_and_expansion_budgets() {
    for bad in [&[0xff][..], &[0xff, 1], &[0xff, 0xd0], &[0x80]] {
        assert!(Prefix::plan(1, bad, 1, 1, 2, 1).is_err());
    }
    assert!(Prefix::plan(0, &[0xff, 0], 9, 0, 2, 2).is_err());
    let (mut spec, _) = Prefix::plan(0, &[0], 1, 0, 1, 1).unwrap();
    spec.output += 1;
    assert!(spec.replay(&[0]).is_err());
    assert!(spec.replay(&[]).is_err());
    spec.at = u64::MAX;
    assert!(spec.validate(u64::MAX).is_err());
    spec.at = 0;
    spec.output = MAX_BUFFER + 1;
    assert!(recipe(spec.clone()).encode().is_err());
    spec.output = 1;
    spec.input = MAX_BUFFER;
    let a = Recipe::Assembly(Assembly {
        manifest: Hash::ZERO,
        path: "m".into(),
        source_size: u64::from(MAX_BUFFER),
        pieces: vec![
            Piece::Copy { at: 0, length: 1 },
            Piece::Prefix(spec.clone()),
            Piece::Prefix(spec),
        ],
    });
    assert!(a.encode().is_err());
}
