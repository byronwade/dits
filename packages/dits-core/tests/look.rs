use dits_core::{look::Look, Hash, Hasher};

#[test]
fn export_is_canonical_and_bound_to_the_source() {
    let hash = Hasher::hash(b"master");
    let id = Look::adjust(0, 1000).unwrap();
    let cube = id.cube(hash, 6);
    assert_eq!(Look::parse(&cube, hash, 6).unwrap(), id);
    let body = std::str::from_utf8(&cube).unwrap();
    assert!(body.starts_with(&format!("# Dits look 1 BLAKE3 {hash} 6\nTITLE \"Dits RGB\"\nLUT_1D_SIZE 256\nDOMAIN_MIN 0 0 0\nDOMAIN_MAX 1 1 1\n0.000000 0.000000 0.000000\n0.003922 0.003922 0.003922\n")));
    assert!(body.ends_with("1.000000 1.000000 1.000000\n"));
    assert_eq!(body.lines().count(), 261);
    for invalid in [
        body.replacen("look 1", "look 2", 1),
        body.replace("0.003922", "0.003921"),
        body.replace("1.000000", "nan"),
        format!("{body}extra"),
        body.replace('\n', "\r\n"),
    ] {
        assert!(Look::parse(invalid.as_bytes(), hash, 6).is_err());
    }
    for i in [0, 100, 512, 2048, cube.len() - 1] {
        assert!(Look::parse(&cube[..i], hash, 6).is_err());
    }
    assert!(Look::parse(&cube, hash, 7).is_err());
    assert!(Look::parse(&cube, Hash::ZERO, 6).is_err());
    assert!(Look::parse(&[0; 8193], hash, 6).is_err());
    assert!(Look::adjust(256, 1000).is_err());
    assert!(Look::adjust(0, 8001).is_err());
    for n in [0, 255, 257, 512, 769, 1024] {
        assert!(Look::curves(&vec![0; n]).is_err());
    }
}

#[test]
fn offset_clipping_contrast_lane_order_and_composition() {
    let mut rgb = Vec::new();
    rgb.extend(0u8..=255);
    rgb.extend((0u8..=255).rev());
    rgb.extend((0u8..=255).map(|x| x.saturating_sub(13)));
    let prior = Look::curves(&rgb).unwrap();
    let id = Hasher::hash(&rgb);
    for brightness in [-255, -57, -1, 0, 13, 255] {
        for contrast in [0, 500, 999, 1000, 1201, 8000] {
            let table = Look::adjust(brightness, contrast).unwrap();
            let composed = prior.then(&table);
            let cube = composed.cube(id, 768);
            let decoded = Look::parse(&cube, id, 768).unwrap();
            let mut pixels: Vec<u8> = (0u8..=255).flat_map(|v| [v; 4]).collect();
            for (i, buf) in pixels.chunks_mut(13).enumerate() {
                decoded.apply((i * 13) as u64, buf, 4).unwrap();
            }
            for (x, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
                for lane in 0..3 {
                    let original = f64::from(rgb[256 * lane + x]);
                    let predicted = (original - 127.5) * f64::from(contrast) / 1000.0
                        + 127.5
                        + f64::from(brightness);
                    assert_eq!(
                        pixel[lane],
                        (predicted + 0.5).floor().clamp(0.0, 255.0) as u8
                    );
                }
                assert_eq!(pixel[3], x as u8);
            }
        }
    }
    assert!(prior.apply(0, &mut [1, 2, 3], 1).is_err());
    assert!(prior.apply(0, &mut [1, 2, 3], 2).is_err());
}
