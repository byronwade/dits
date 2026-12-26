use dits_core::{
    compose::compose,
    recipe::{Edit, Patch, Recipe, Transform},
    Hash,
};

fn apply(plan: &Edit, source: &[u8]) -> Vec<u8> {
    let mut dest = source[plan.start as usize..(plan.start + plan.length) as usize]
        .repeat(plan.repeat as usize);
    plan.transform.apply(0, &mut dest).unwrap();
    for patch in &plan.patches {
        dest[patch.at as usize..(patch.at + patch.remove) as usize].copy_from_slice(&patch.data);
    }
    dest
}

#[test]
fn compose_clipped_curves_and_overlapping_patches_including_channel_phase() {
    let mut seed = 0x12345abc_u32;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    let source: Vec<u8> = (0..514).map(|_| next() as u8).collect();
    let mut checked = 0;
    for i in 0..3000 {
        let mut a = Edit::source(Hash::ZERO, "source".into(), 512);
        a.start = 2;
        a.repeat = 2;
        let mut b = Edit::source(Hash::ZERO, "source".into(), 1024);
        for edit in [&mut a, &mut b] {
            edit.transform = match next() % 6 {
                0 => Transform::Identity,
                1 => Transform::Add {
                    delta: -47,
                    period: 4,
                    active: 3,
                },
                2 => Transform::Add {
                    delta: 213,
                    period: 1,
                    active: 1,
                },
                3 => Transform::Add {
                    delta: -217,
                    period: 1,
                    active: 1,
                },
                4 => Transform::Tables(vec![[17; 256], std::array::from_fn(|x| 255 - x as u8)]),
                _ => Transform::Tables(vec![std::array::from_fn(|_| next() as u8); 4]),
            };
            for block in 0..16 {
                let at = block * 64 + u64::from(next() % 24);
                let n = 1 + u64::from(next() % 40);
                edit.patches.push(Patch {
                    at,
                    remove: n,
                    data: (0..n).map(|_| next() as u8).collect(),
                });
            }
        }
        let composed = compose(&a, &b).unwrap();
        let target = apply(&b, &apply(&a, &source));
        let serial = Recipe::Edit(composed.clone()).encode().unwrap();
        assert_eq!(
            Recipe::decode(&serial).unwrap(),
            Recipe::Edit(composed.clone())
        );
        assert!(
            apply(&composed, &source) == target,
            "different sequence at {i}"
        );
        checked += 1;
    }
    assert_eq!(checked, 3000);
}

#[test]
fn no_approximate_fusion_of_trims_gain_rounding_or_unaligned_samples() {
    let mut a = Edit::source(Hash::ZERO, "a".into(), 512);
    let mut b = a.clone();
    b.repeat = 2;
    assert!(compose(&a, &b).is_none());
    b.repeat = 1;
    b.transform = Transform::Gain(50316);
    a.transform = b.transform.clone();
    assert!(compose(&a, &b).is_none());
    a.transform = Transform::Identity;
    a.patches.push(Patch {
        at: 3,
        remove: 1,
        data: vec![21],
    });
    assert!(compose(&a, &b).is_none());
    a.patches.clear();
    for delta in [-66, 55] {
        for bits in [10, 16] {
            a.transform = Transform::Words {
                bits,
                delta,
                begin: 0,
                length: 512,
                period: 4,
                active: 2,
            };
            b.transform = a.transform.clone();
            let result = compose(&a, &b);
            assert_eq!(result.is_some(), bits == 16 || delta > 0);
            if let Some(plan) = result {
                let mut input = [255; 512];
                input[..8].copy_from_slice(&[0, 0, 1, 2, 3, 5, 8, 13]);
                assert_eq!(apply(&plan, &input), apply(&b, &apply(&a, &input)));
            }
        }
    }
}
