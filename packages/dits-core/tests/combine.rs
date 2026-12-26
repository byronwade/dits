use dits_core::{
    combine::{Aligned, Comparison, Reapply, Window},
    recipe::{Edit, Patch, Recipe, Transform},
    Hash, Hasher,
};

fn direct() -> Edit {
    let mut edit = Edit::source(Hash::from_bytes([1; 32]), "a".into(), 8);
    edit.patches.push(Patch {
        at: 2,
        remove: 3,
        data: vec![0xa3, 0xa4, 0xa5],
    });
    edit
}

#[test]
fn referenced_program_has_a_canonical_fixed_overhead_and_no_nested_lookups() {
    let program = Recipe::Edit(direct()).encode().unwrap();
    let reference = Reapply {
        manifest: Hash::from_bytes([2; 32]),
        path: "a".into(),
        size: 8,
        operation: Hasher::hash(&program),
        encoded_size: program.len() as u32,
    };
    let bytes = Recipe::Reapply(reference.clone()).encode().unwrap();
    let expected = format!(
        "444954535243500104{}0100610800000000000000{}{}",
        "02".repeat(32),
        reference.operation.to_hex(),
        hex::encode(reference.encoded_size.to_le_bytes())
    );
    assert_eq!(hex::encode(&bytes), expected);
    assert_eq!(
        Recipe::decode(&bytes),
        Ok(Recipe::Reapply(reference.clone()))
    );
    for n in 0..bytes.len() {
        assert!(Recipe::decode(&bytes[..n]).is_err());
    }
    for (pos, change) in [(7, 0), (7, 2), (8, 255), (41, 0), (43, 255), (44, 0)] {
        let mut bad = bytes.clone();
        bad[pos] = change;
        assert!(Recipe::decode(&bad).is_err());
    }
    assert!(reference.bind(&bytes).is_err());
    let nested = Reapply {
        operation: Hasher::hash(&bytes),
        encoded_size: bytes.len() as u32,
        ..reference.clone()
    };
    assert!(nested.bind(&bytes).is_err());
    let mut edit = direct();
    edit.manifest = reference.manifest;
    assert_eq!(reference.bind(&program), Ok(edit.clone()));
    let mut out = [0; 4];
    Aligned::new(&edit, 8).unwrap().apply(3, &mut out).unwrap();
    assert_eq!(out, [0xa4, 0xa5, 0, 0]);
    edit.patches[0].remove = 2;
    assert!(Aligned::new(&edit, 8).is_err());
}

#[test]
fn order_agreement_is_distinct_from_a_conflict_free_three_way_result() {
    let mut result = Comparison::default();
    let data = Window {
        base: &[10, 20, 30, 40],
        left: &[11, 19, 30, 41],
        right: &[10, 21, 31, 42],
        left_then_right: &[11, 20, 31, 42],
        right_then_left: &[11, 20, 31, 41],
    };
    result.observe(100, 1, data).unwrap();
    assert_eq!(
        result,
        Comparison {
            examined_bytes: 4,
            left_units: 3,
            right_units: 3,
            shared_units: 2,
            order_conflicts: 1,
            three_way_conflicts: 2,
            first_order_conflict: Some(103),
            first_three_way_conflict: Some(101)
        }
    );
    for width in [0, 1, 2, 3, 4, 8, 16, 32] {
        let mut result = Comparison::default();
        let data = Window {
            base: &[0, 0],
            left: &[1, 0],
            right: &[0, 1],
            left_then_right: &[1, 1],
            right_then_left: &[1, 1],
        };
        assert_eq!(
            result.observe(0, width, data).is_ok(),
            matches!(width, 1 | 2)
        );
        assert_eq!(result.three_way_conflicts, u64::from(width == 2));
    }
}

#[test]
fn clipping_exactly_characterizes_when_opposite_exposures_fail_to_commute() {
    for a in [1, 3, 16, 18, 100, 127, 254, 255] {
        for b in 1..=255 {
            let offset = |delta| Transform::Add {
                delta,
                period: 1,
                active: 1,
            };
            let mut ab = std::array::from_fn::<_, 256, _>(|i| i as u8);
            let mut ba = ab;
            offset(a).apply(0, &mut ab).unwrap();
            offset(-b).apply(0, &mut ab).unwrap();
            offset(-b).apply(0, &mut ba).unwrap();
            offset(a).apply(0, &mut ba).unwrap();
            for (x, (ab, ba)) in ab.into_iter().zip(ba).enumerate() {
                assert_eq!(ab == ba, (b..=255 - a).contains(&(x as i16)));
            }
        }
    }
}
