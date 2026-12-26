use dits_core::{
    delivery::{budget, Preset, Receipt, MAX_RECEIPT},
    recipe::Patch,
    Hash,
};

fn h(v: u8) -> Hash {
    Hash::from_bytes([v; 32])
}

#[test]
fn exact_binary_receipts_are_canonical_and_never_contain_options() {
    for (i, preset) in [
        Preset::H264Mp4,
        Preset::ProresMov,
        Preset::Vp9Webm,
        Preset::Ffv1Mkv,
        Preset::Png,
        Preset::Jpeg,
    ]
    .into_iter()
    .enumerate()
    {
        let mut bytes = b"DITSOUT\x01".to_vec();
        bytes.push(1 + i as u8);
        bytes.extend(1000000000000u64.to_le_bytes());
        bytes.extend(1759u64.to_le_bytes());
        for v in [1, 2, 3, 3] {
            bytes.extend([v; 32]);
        }
        bytes.extend([0; 4]);
        assert_eq!(bytes.len(), 157);
        let receipt = Receipt::new(
            preset,
            (h(1), 1_000_000_000_000),
            h(2),
            1759,
            h(3),
            h(3),
            vec![],
        )
        .unwrap();
        assert_eq!(Receipt::decode(&bytes).unwrap(), receipt);
        assert_eq!(receipt.encode().unwrap(), bytes);
        for n in 0..bytes.len() {
            assert!(Receipt::decode(&bytes[..n]).is_err());
        }
        for (at, v) in [
            (0, 0),
            (7, 2),
            (8, 0),
            (8, 7),
            (121, 9),
            (153, 1),
            (156, 255),
        ] {
            let mut invalid = bytes.clone();
            invalid[at] = v;
            assert!(Receipt::decode(&invalid).is_err());
        }
        bytes.push(9);
        assert!(Receipt::decode(&bytes).is_err());
    }
    assert!(Receipt::decode(&vec![0; MAX_RECEIPT + 1]).is_err());
}

#[test]
fn partial_corrections_and_length_guards() {
    let patch = |at, n| Patch {
        at,
        remove: n,
        data: vec![92; n as usize],
    };
    let plan = |patches| Receipt::new(Preset::Png, (h(1), 77), h(2), 512, h(3), h(4), patches);
    let r = plan(vec![patch(0, 5), patch(510, 2)]).unwrap();
    let mut bytes = b"DITSOUT\x01\x05".to_vec();
    bytes.extend(77u64.to_le_bytes());
    bytes.extend(512u64.to_le_bytes());
    for v in 1..=4 {
        bytes.extend([v; 32]);
    }
    bytes.extend(2u32.to_le_bytes());
    bytes.extend(0u64.to_le_bytes());
    bytes.extend(5u32.to_le_bytes());
    bytes.extend([92; 5]);
    bytes.extend(510u64.to_le_bytes());
    bytes.extend(2u32.to_le_bytes());
    bytes.extend([92; 2]);
    assert_eq!(r.encode().unwrap(), bytes);
    assert_eq!(Receipt::decode(&bytes).unwrap(), r);
    for n in 0..bytes.len() {
        assert!(Receipt::decode(&bytes[..n]).is_err());
    }
    for v in [
        vec![],
        vec![patch(1, 53)],
        vec![patch(1, 0)],
        vec![patch(2, 5), patch(7, 1)],
        vec![patch(8, 5), patch(9, 2)],
        vec![patch(511, 2)],
        vec![patch(u64::MAX, 2)],
    ] {
        assert!(plan(v).is_err());
    }
    let mut data = vec![0; 512];
    for (i, buf) in data.chunks_mut(3).enumerate() {
        r.apply((3 * i) as u64, buf).unwrap();
    }
    assert_eq!(&data[..5], &[92; 5]);
    assert_eq!(&data[5..510], &[0; 505]);
    assert_eq!(&data[510..], &[92; 2]);
    assert!(r.apply(512, &mut [0]).is_err());
    assert_eq!(
        (
            budget(0),
            budget(2),
            budget(92),
            budget(8000),
            budget(u64::MAX)
        ),
        (0, 1, 64, 80, 1 << 20)
    );
}
