use dits_core::{anchors::Anchors, recipe::MAX_LOGICAL};

#[test]
fn locations_above_32_bits_survive_unaligned_target_starts_and_repeated_hints() {
    let mut index = Anchors::new(1_000_000_000_000).unwrap();
    let stride = index.stride() as u64;
    let page: Vec<u8> = (0..256).map(|x| (x * 121 + 53) as u8).collect();
    for n in [8192, 100001, 262147] {
        index.sample(n * stride, &page).unwrap();
    }
    for shift in [1, 17, 137, 1023] {
        let mut target = vec![0; shift];
        target.extend(&page);
        assert_eq!(
            index.candidates(&target).collect::<Vec<_>>(),
            vec![(shift, 8192 * stride), (shift, 262147 * stride)]
        );
    }
    assert!(index.sample(3, &page).is_err());
    assert!(index.sample(MAX_LOGICAL, &page).is_err());
    assert!(Anchors::new(16).is_err());
    assert!(Anchors::new(MAX_LOGICAL + 1).is_err());
}
