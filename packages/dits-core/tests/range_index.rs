//! Compare cache construction, affected-subtree updates and ordinary streaming
//! BLAKE3 over irregularly shaped trees, independent of the CLI and filesystem.
use dits_core::{
    range_index::{hash_leaf, leaf_count, Builder, Need, Plan, WIDTH},
    recipe::{Edit, Patch, Transform, MAX_LOGICAL},
    Hash, Hasher,
};

#[test]
fn full_and_replaced_subtrees_equal_the_standard_file_hash() {
    let mut input = vec![0u8; WIDTH as usize * 10 + 23];
    for (i, byte) in input.iter_mut().enumerate() {
        *byte = (i.wrapping_mul(73) ^ (i >> 12) ^ (i >> 24)) as u8;
    }
    for size in [
        WIDTH + 1,
        WIDTH * 2,
        WIDTH * 2 + 11,
        WIDTH * 4 - 1,
        WIDTH * 5,
        WIDTH * 6 + 13,
        WIDTH * 8,
        WIDTH * 10 + 23,
    ] {
        let original = &input[..size as usize];
        let mut builder = Builder::new(size).unwrap();
        for chunk in original.chunks(345_679) {
            builder.extend(chunk).unwrap();
        }
        let index = builder.finish().unwrap();
        assert_eq!(index.hash, Hasher::hash(original));
        let n = leaf_count(size).unwrap();
        assert_eq!(index.values.len(), (2 * n - 2) as usize);
        for edits in [
            vec![0],
            vec![WIDTH - 1, WIDTH],
            vec![size - 1],
            vec![671, size - 15],
            vec![size / 2],
        ] {
            let mut data = original.to_vec();
            let mut edit = Edit::source(Hash::ZERO, "m.raw".into(), size);
            for i in edits {
                data[i as usize] ^= 0xa2;
                if let Some(p) = edit.patches.last_mut() {
                    if p.at + p.remove == i {
                        p.remove += 1;
                        p.data.push(data[i as usize]);
                        continue;
                    }
                }
                edit.patches.push(Patch {
                    at: i,
                    remove: 1,
                    data: vec![data[i as usize]],
                });
            }
            let plan = Plan::new(size, &edit).unwrap();
            let calc = |source: &[u8], siblings: &[[u8; 32]]| {
                plan.evaluate(|need| match need {
                    Need::Sibling(slot) => Ok(siblings[slot as usize - 1]),
                    Need::Bytes { offset, length } => {
                        hash_leaf(size, offset, &source[offset as usize..][..length])
                    }
                })
                .unwrap()
            };
            let old = calc(original, &index.values);
            assert_eq!(old.hash, index.hash);
            let new = calc(&data, &index.values);
            assert_eq!(new.hash, Hasher::hash(&data));
            assert!(new.replacements.windows(2).all(|w| w[0].0 < w[1].0));
            let mut overlay = index.values.clone();
            for (slot, value) in new.replacements {
                overlay[slot as usize - 1] = value;
            }
            let mut rebuilt = Builder::new(size).unwrap();
            rebuilt.extend(&data).unwrap();
            assert!(overlay == rebuilt.finish().unwrap().values);
        }
    }
}

#[test]
fn ranges_and_tree_shape_are_checked_before_hashing() {
    for invalid in [0, 42, WIDTH, MAX_LOGICAL + 1, u64::MAX] {
        assert!(Builder::new(invalid).is_err());
    }
    let size = 3 * WIDTH + 7;
    let mut builder = Builder::new(size).unwrap();
    builder.extend(&[42]).unwrap();
    assert!(builder.finish().is_err());
    assert!(Builder::new(WIDTH + 1)
        .unwrap()
        .extend(&vec![0; WIDTH as usize + 2])
        .is_err());
    assert!(hash_leaf(size, 1, &[0]).is_err());
    assert!(hash_leaf(size, 3 * WIDTH, &[0; 8]).is_err());
    assert!(hash_leaf(size, 4 * WIDTH, &[]).is_err());
    let mut edit = Edit::source(Hash::ZERO, "m.raw".into(), size);
    assert!(Plan::new(size, &edit).is_err());
    edit.transform = Transform::Gain(1234);
    assert!(Plan::new(size, &edit).is_err());
    edit.transform = Transform::Region {
        delta: 3,
        begin: WIDTH - 1,
        length: 12,
        period: 3,
        active: 2,
    };
    assert_eq!(Plan::new(size, &edit).unwrap().touched(), 2);
    edit.patches.push(Patch {
        at: 0,
        remove: 0,
        data: vec![0; 4],
    });
    assert!(Plan::new(size, &edit).is_err());
    edit.patches.clear();
    edit.repeat = 2;
    assert!(Plan::new(size, &edit).is_err());
    edit.repeat = 1;
    edit.length = MAX_LOGICAL;
    edit.transform = Transform::Region {
        delta: 1,
        begin: 0,
        length: MAX_LOGICAL - 1,
        period: 1,
        active: 1,
    };
    assert!(Plan::new(MAX_LOGICAL, &edit).is_err());
}
