use dits_core::y4m::Y4m;

#[test]
fn every_subrange_agrees_with_a_real_header_and_concatenated_frames() {
    for (name, tag, frame) in [
        ("gray8", "mono", 9),
        ("yuv420p", "420jpeg", 17),
        ("yuv422p", "422", 21),
        ("yuv444p10le", "444p10", 54),
        ("gray16le", "mono16", 18),
    ] {
        let bytes: Vec<u8> = (0..3 * frame).map(|i| i as u8).collect();
        let map = Y4m::new(name, 3, 3, (24000, 1001), bytes.len() as u64).unwrap();
        let mut expected = format!("YUV4MPEG2 W3 H3 F24000:1001 Ip A1:1 C{tag}\n").into_bytes();
        for frame in bytes.chunks_exact(frame) {
            expected.extend_from_slice(b"FRAME\n");
            expected.extend_from_slice(frame);
        }
        assert_eq!(map.size(), expected.len() as u64);
        for start in 0..=expected.len() {
            for end in start..=expected.len() {
                let r = map.input(start as u64, end - start).unwrap();
                let mut got = vec![0; end - start];
                map.fill(
                    start as u64,
                    &bytes[r.start as usize..r.end as usize],
                    &mut got,
                )
                .unwrap();
                assert_eq!(got, expected[start..end]);
            }
        }
        assert!(map.input(map.size(), 1).is_err());
        assert!(map.input(u64::MAX, 3).is_err());
        assert!(map.fill(0, &[0], &mut [0; 3]).is_err());
    }
}

#[test]
fn terabyte_positions_preserve_final_sample_and_reject_incomplete_frames() {
    let n = 1_000_000_000_000;
    let map = Y4m::new("yuv422p", 1000, 1000, (25, 1), n).unwrap();
    assert_eq!(map.input(map.size() - 1, 1).unwrap(), n - 1..n);
    assert_eq!(map.size(), n + 6 * 500000 + map.header().len() as u64);
    for (format, w, h, fps, size) in [
        ("gray8", 0, 1, (1, 1), 1),
        ("gray8", 1, 1, (0, 1), 1),
        ("gray8", 1, 1, (1, 0), 1),
        ("gray8", 1, 1, (1, 1), u64::MAX),
        ("rgb24", 1, 1, (1, 1), 3),
        ("yuv420p", 2, 2, (25, 1), 5),
        ("yuv444p", 65535, 65535, (30, 1), 0),
    ] {
        assert!(Y4m::new(format, w, h, fps, size).is_err());
    }
}
