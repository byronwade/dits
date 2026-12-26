use dits_core::{
    assemble::{infer, Assembly, Piece, MAX_PIECES},
    recipe::{Recipe, MAX_LITERAL, MAX_LOGICAL},
    Hash,
};

fn plan(pieces: Vec<Piece>) -> Assembly {
    Assembly {
        manifest: Hash::ZERO,
        path: "m".into(),
        source_size: 8000,
        pieces,
    }
}

#[test]
fn known_wire_including_reordered_copies_fill_and_literal() {
    let value = Recipe::Assembly(plan(vec![
        Piece::Copy {
            at: 200,
            length: 600,
        },
        Piece::Literal(vec![17, 18]),
        Piece::Fill {
            value: 221,
            length: 640,
        },
        Piece::Copy { at: 7, length: 6 },
    ]));
    let bytes = hex::decode(format!(
        "444954535243500103{}01006d401f0000000000000400000000c801d8040102111202dd8005000706",
        "00".repeat(32)
    ))
    .unwrap();
    assert_eq!(value.output_size(), Ok(1248));
    assert_eq!(value.encode().unwrap(), bytes);
    assert_eq!(Recipe::decode(&bytes).unwrap(), value);
    for i in 0..bytes.len() {
        assert!(Recipe::decode(&bytes[..i]).is_err());
    }
    for (position, byte) in [(7, 3), (8, 5), (52, 0), (56, 8), (57, 0x00), (58, 0)] {
        let mut invalid = bytes.clone();
        invalid[position] = byte;
        assert!(Recipe::decode(&invalid).is_err(), "{position}");
    }
}

#[test]
fn rejects_bad_bounds_counts_and_unmerged_instructions() {
    let copy = |at, length| Piece::Copy { at, length };
    let fill = |value, length| Piece::Fill { value, length };
    for pieces in [
        vec![],
        vec![copy(8000, 1)],
        vec![copy(0, 0)],
        vec![copy(u64::MAX, 3)],
        vec![copy(0, 1), copy(1, 2)],
        vec![copy(1, 2), fill(2, 5), fill(2, 1)],
        vec![copy(1, 2), Piece::Literal(vec![0; MAX_LITERAL + 1])],
        vec![copy(1, 2), Piece::Literal(vec![]), fill(2, 3)],
        vec![copy(0, 8), fill(42, MAX_LOGICAL)],
        vec![copy(0, 1); MAX_PIECES + 1],
        vec![Piece::Literal(vec![1]), fill(3, 9)],
    ] {
        assert!(Recipe::Assembly(plan(pieces)).encode().is_err());
    }
}

#[test]
fn two_thousand_seeded_cuts_reuse_source_ranges_exactly() {
    let mut rng = 231u32;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        rng as usize
    };
    let data = (0..8000).map(|_| next() as u8).collect::<Vec<_>>();
    for i in 0..2000 {
        let mut target = Vec::new();
        for _ in 0..2 + next() % 10 {
            let start = next() % 6900;
            target.extend_from_slice(&data[start..start + 256 + next() % 840]);
            if next() % 3 == 0 {
                target.extend(std::iter::repeat_n((i % 241) as u8, next() % 211));
            }
            if next() % 3 == 0 {
                target.extend((0..next() % 18).map(|_| next() as u8));
            }
        }
        let found = infer(&data, &target).expect("must find reusable segments");
        let recipe = Recipe::Assembly(plan(found));
        let bytes = recipe.encode().unwrap();
        assert!(bytes.len() < target.len() / 2);
        let Recipe::Assembly(decoded) = Recipe::decode(&bytes).unwrap() else {
            panic!("expected assembly")
        };
        let mut replay = Vec::new();
        for piece in decoded.pieces {
            match piece {
                Piece::Copy { at, length } => {
                    replay.extend_from_slice(&data[at as usize..][..length as usize])
                }
                Piece::Literal(literal) => replay.extend(literal),
                Piece::ProRes(_) | Piece::Column(_) | Piece::Prefix(_) | Piece::Reverse(_) => {
                    panic!("ordinary copy search inferred a table")
                }
                Piece::Fill { value, length } => {
                    replay.resize(replay.len() + length as usize, value)
                }
            }
        }
        assert!(replay == target, "iteration {i}");
    }
}
