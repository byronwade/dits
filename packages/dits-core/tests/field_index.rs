use dits_core::{
    column::{Column, Key, Layout},
    field_index::{Builder, Index, Plan, CHUNK, MAX_RETAINED},
    recipe::MAX_LOGICAL,
    Hasher,
};

fn bytes(n: usize) -> Vec<u8> {
    (0..n)
        .map(|i| (i.wrapping_mul(73) ^ (i >> 11)) as u8)
        .collect()
}

fn build(plan: Plan, input: &[u8], step: usize) -> Index {
    let mut h = Builder::new(plan).unwrap();
    for b in input.chunks(step) {
        h.extend(b).unwrap();
    }
    h.finish().unwrap()
}

#[test]
fn every_selection_on_small_trees_and_irregular_final_chunks() {
    for n in 2..=9usize {
        for trim in [0, 1, 511, 1023] {
            let input = bytes(n * 1024 - trim);
            let id = Hasher::hash(&input);
            for mask in 1..1 << n {
                let mut plan = Plan::new(input.len() as u64).unwrap();
                for i in 0..n {
                    if mask & (1 << i) != 0 {
                        plan.include(i as u64 * CHUNK, 1).unwrap();
                    }
                }
                let cache = build(plan, &input, 307);
                let checked = cache.authenticate(id).unwrap();
                for i in 0..n {
                    let mut read = [0u8; 1024];
                    let got = checked.read_at(i as u64 * CHUNK, &mut read);
                    if mask & (1 << i) == 0 {
                        assert!(got.is_err());
                    } else {
                        let len = got.unwrap();
                        assert_eq!(read[..len], input[i * 1024..i * 1024 + len]);
                    }
                }
                assert_eq!(checked.read_at(input.len() as u64, &mut [0]), Ok(0));
            }
        }
    }
}

#[test]
fn corrupted_siblings_cached_media_malformed_shapes_and_incomplete_streams() {
    let mut plan = Plan::new(20481).unwrap();
    plan.include(2047, 2).unwrap();
    plan.include(2048, 511).unwrap();
    plan.include(18004, 17).unwrap();
    assert_eq!(plan.retained(), 3072);
    assert!(plan.include(13, 7).is_err());
    assert!(plan.include(20481, 1).is_err());
    let input = bytes(plan.size() as usize);
    let id = Hasher::hash(&input);
    let original = build(plan.clone(), &input, 1);
    let (data, siblings) = original.parts();
    let check = |d: Vec<u8>, s: Vec<[u8; 32]>| {
        Index::from_parts(plan.clone(), d, s)
            .and_then(|c| c.authenticate(id))
            .is_ok()
    };
    assert!(check(data.to_vec(), siblings.to_vec()));
    for i in 0..siblings.len() {
        let mut bad = siblings.to_vec();
        bad[i][19] ^= 1;
        assert!(!check(data.to_vec(), bad));
    }
    let mut damaged = data.to_vec();
    damaged[1500] ^= 1;
    assert!(!check(damaged, siblings.to_vec()));
    assert!(!check(data[1..].to_vec(), siblings.to_vec()));
    assert!(!check(data.to_vec(), siblings[1..].to_vec()));
    let mut extra = siblings.to_vec();
    extra.push([0; 32]);
    assert!(!check(data.to_vec(), extra));
    let mut incomplete = Builder::new(plan).unwrap();
    assert!(incomplete.extend(&[&input[..], b"x"].concat()).is_err());
    incomplete.extend(&input[..19000]).unwrap();
    assert!(incomplete.finish().is_err());
    assert!(Plan::new(1024).is_err());
    assert!(Plan::new(MAX_LOGICAL + 1).is_err());
    assert!(Plan::new(MAX_LOGICAL)
        .unwrap()
        .include(0, MAX_RETAINED as u64 + 1)
        .is_err());
}

#[test]
fn scattered_variable_records_match_flat_hash_through_many_replacements() {
    let sizes = [
        8192u32,
        2047,
        32768,
        9999,
        16000,
        65535,
        3 * 1024 + 1,
        4 * 1024,
    ];
    let data_len = sizes.iter().sum::<u32>() as u64;
    for width in [1, 3, 16, 256] {
        for front in [true, false] {
            let at = if front { 4095 } else { 1023 };
            let table = if front { 0 } else { at + data_len };
            let layout = Layout {
                at,
                length: data_len,
                table,
                records: sizes.len() as u32,
                stride: 1,
                phase: 0,
                within: 0,
                width,
            };
            let size = at + data_len + 45;
            let mut source = bytes(size as usize);
            let table_bytes = sizes
                .iter()
                .flat_map(|s| s.to_be_bytes())
                .collect::<Vec<_>>();
            let t = table as usize;
            source[t..t + table_bytes.len()].copy_from_slice(&table_bytes);
            let mut spans = vec![(table, table_bytes.len() as u64)];
            let mut pos = at;
            for &n in &sizes {
                spans.push((pos, u64::from(width)));
                pos += u64::from(n);
            }
            spans.sort();
            let mut plan = Plan::new(size).unwrap();
            for &(start, len) in &spans {
                plan.include(start, len).unwrap();
            }
            let cache = build(plan, &source, 5893);
            let mut checked = cache.authenticate(Hasher::hash(&source)).unwrap();
            for step in 0..32u8 {
                let col = Column::new(
                    layout,
                    bytes(256 * width as usize),
                    vec![
                        Key {
                            item: 0,
                            value: step,
                        },
                        Key {
                            item: 7,
                            value: 255 - step,
                        },
                    ],
                )
                .unwrap();
                let mut pos = at as usize;
                for (i, n) in sizes.iter().enumerate() {
                    source[pos..pos + width as usize].copy_from_slice(col.value(i as u32).unwrap());
                    pos += *n as usize;
                }
                let expected = Hasher::hash(&source);
                assert_eq!(checked.assign(col).unwrap(), expected);
            }
            let missing = Column::new(
                Layout {
                    within: 1500,
                    ..layout
                },
                bytes(width as usize),
                vec![],
            )
            .unwrap();
            let original = checked.index().hash().unwrap();
            assert!(checked.assign(missing).is_err());
            assert_eq!(checked.index().hash().unwrap(), original);
        }
    }
}

#[test]
fn sparse_shapes_at_large_offsets_and_unsigned_overflow_are_bounded() {
    let mut p = Plan::new(1_000_000_000_000).unwrap();
    p.include(0, 1).unwrap();
    p.include(999_999_999_990, 10).unwrap();
    assert_eq!(p.retained(), 2048);
    assert!(p.include(999_999_999_990, u64::MAX).is_err());
    assert!(p.include(u64::MAX, 9).is_err());
    assert!(p.include(1, 0).is_err());
}
