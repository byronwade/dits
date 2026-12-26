use dits_core::{
    compose::compose,
    range_index::Plan,
    recipe::{Edit, Recipe, Transform, MAX_BLOCKS, MAX_LOGICAL},
    sites::{Sites, MAX_PATTERN},
    Hash,
};

fn source(t: Sites, size: u64) -> Edit {
    let mut e = Edit::source(Hash::ZERO, "x".to_owned(), size);
    e.transform = Transform::Sites(t);
    e
}

#[test]
fn golden_repeated_site_wire_vectors_and_unsupported_versions() {
    let offsets = vec![1, 131, 510];
    let lookup = std::array::from_fn(|i| 255 - i as u8);
    for (mode, sites) in [
        (
            0,
            Sites::replace(offsets.clone(), vec![0xcd, 0xab]).unwrap(),
        ),
        (1, Sites::map(2, offsets.clone(), lookup).unwrap()),
    ] {
        let recipe = Recipe::Edit(source(sites, 512));
        let mut bytes = b"DITSRCP\x01\x02".to_vec();
        bytes.extend([0; 32]);
        bytes.extend(b"\x01\0x");
        for n in [0, 512, 1u64] {
            bytes.extend(n.to_le_bytes());
        }
        let tag = bytes.len();
        bytes.extend([6, mode, 2, 0, 0, 0, 3, 0, 0, 0]);
        if mode == 0 {
            bytes.extend([0xcd, 0xab]);
        } else {
            bytes.extend(lookup);
        }
        let gaps = bytes.len();
        bytes.extend([1, 128, 1, 249, 2, 0, 0, 0, 0]);
        assert_eq!(recipe.encode().unwrap(), bytes);
        assert_eq!(Recipe::decode(&bytes).unwrap(), recipe);
        for n in 0..bytes.len() {
            assert!(Recipe::decode(&bytes[..n]).is_err());
        }
        for (field, value) in [
            (7, 2),
            (tag, 255),
            (tag + 1, 2),
            (tag + 2, 0),
            (tag + 6, 0),
            (tag + 9, 1),
            (gaps + 2, 0),
            (gaps + 3, 250),
        ] {
            let mut malformed = bytes.clone();
            malformed[field] = value;
            assert!(
                Recipe::decode(&malformed).is_err(),
                "accepted modified field {field}"
            );
        }
        bytes.push(0);
        assert!(Recipe::decode(&bytes).is_err());
    }
}

#[test]
fn local_reads_and_composition_do_not_bleed_out_of_a_site() {
    let lookup = std::array::from_fn(|i| (i as u8).wrapping_mul(13));
    let ops = [
        Sites::replace(vec![0, 7, 11, 60], vec![14, 21, 28, 35]).unwrap(),
        Sites::map(4, vec![0, 7, 11, 60], lookup).unwrap(),
    ];
    let before: Vec<u8> = (0..64).collect();
    for a in &ops {
        let mut expected = before.clone();
        for (i, b) in expected.iter_mut().enumerate() {
            if let Some(&at) = a
                .offsets()
                .iter()
                .find(|&&at| (at..at + 4).contains(&(i as u64)))
            {
                *b = if a.is_lookup() {
                    lookup[*b as usize]
                } else {
                    a.pattern()[i - at as usize]
                };
            }
        }
        let first = source(a.clone(), 64);
        for start in 0..=64 {
            for stop in start..=64 {
                let mut cut = before[start..stop].to_vec();
                first.transform.apply(start as u64, &mut cut).unwrap();
                assert_eq!(cut, expected[start..stop]);
            }
        }
        for b in &ops {
            let second = source(b.clone(), 64);
            let merged = compose(&first, &second).unwrap();
            let mut all = before.clone();
            merged.transform.apply(0, &mut all).unwrap();
            let mut wanted = expected.clone();
            second.transform.apply(0, &mut wanted).unwrap();
            assert_eq!(all, wanted);
        }
    }
}

#[test]
fn sites_enforce_bounds_and_mark_every_affected_leaf() {
    assert!(Sites::replace(vec![0], vec![]).is_err());
    assert!(Sites::replace(vec![0], vec![0; MAX_PATTERN + 1]).is_err());
    assert!(Sites::map(4, vec![2, 5], [0; 256]).is_err());
    assert!(Sites::map(4, vec![], [0; 256]).is_err());
    assert!(Sites::map(4, vec![MAX_LOGICAL - 3], [0; 256]).is_err());
    assert!(Sites::map(4, vec![u64::MAX], [0; 256]).is_err());
    assert!(Sites::map(1, vec![0; MAX_BLOCKS + 1], [0; 256]).is_err());
    let size = 21 << 20;
    let e = source(
        Sites::map(4, vec![(4 << 20) - 1, 18 << 20], [0; 256]).unwrap(),
        size,
    );
    assert_eq!(Plan::new(size, &e).unwrap().touched(), 3);
}
