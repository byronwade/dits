use dits_core::{
    lighting::{Frame, Key, Lighting, LAYOUTS},
    pixels::Container,
    predict::TableCompletion,
    recipe::{Edit, Recipe, Transform, MAX_LOGICAL},
    strided::Strided,
    Hash,
};

fn constant(frame: u64, value: i32) -> Key {
    Key {
        frame,
        corners: [value; 4],
    }
}

#[test]
fn wire_is_unambiguous_and_bounds_apply_before_reading_any_source() {
    let frame = Frame::new("gray8", 2, 2).unwrap();
    let light = Lighting::new(
        frame,
        [0, 0, 2, 2],
        vec![Key {
            frame: 1,
            corners: [-2, -1, 0, 1],
        }],
    )
    .unwrap();
    let mut edit = Edit::source(Hash::ZERO, "x".into(), 512);
    edit.transform = Transform::Strided(Strided::new(light.clone(), 5, 3, 9).unwrap());
    let recipe = Recipe::Edit(edit.clone());
    let bytes=hex::decode(format!("444954535243500102{}0100780000000000000000000200000000000001000000000000000905000000000000000300000009000000000000000002000000020000000000000000000000020000000200000001000100000000000000feffffffffffffff000000000100000000000000","00".repeat(32))).unwrap();
    assert_eq!(recipe.encode().unwrap(), bytes);
    assert_eq!(Recipe::decode(&bytes).unwrap(), recipe);
    for i in 0..bytes.len() {
        assert!(Recipe::decode(&bytes[..i]).is_err());
    }
    for (at, value) in [(7, 2), (68, 10), (77, 1), (81, 4), (88, 255), (89, 18)] {
        let mut bad = bytes.clone();
        bad[at] = value;
        assert!(
            Recipe::decode(&bad).is_err(),
            "accepted invalid byte at {at}"
        );
    }
    edit.length = 18;
    assert!(edit.output_size().is_err());
    edit.length = 19;
    assert_eq!(edit.output_size().unwrap(), 19);
    for (start, row, stride) in [
        (u64::MAX, 2, 4),
        (0, 2, u64::MAX),
        (0, 0, 4),
        (0, 2, 3),
        (0, 3, 0),
        (MAX_LOGICAL - 8, 3, 5),
    ] {
        assert!(Strided::new(light.clone(), start, row, stride).is_err());
    }
}

#[test]
fn strided_lighting_survives_split_words_padding_alpha_and_odd_frame_parity() {
    for name in LAYOUTS {
        let frame = Frame::new(name, 5, 3).unwrap();
        let line = frame.row_bytes() as usize;
        let keys = vec![
            Key {
                frame: 1,
                corners: [-4, 5, 17, 12],
            },
            constant(3, -11),
        ];
        let light = Lighting::new(frame, [1, 0, 3, 3], keys).unwrap();
        let mut packed = vec![0; 4 * frame.bytes() as usize];
        for (i, b) in packed.iter_mut().enumerate() {
            *b = if frame.bits() > 8 && i % 2 == 1 {
                1
            } else {
                (i * 13 + 31) as u8
            };
        }
        for pad in [0, 1, 8] {
            let first = 5;
            let row = line + pad;
            let stride = 3 * row + 7;
            let map = Strided::new(light.clone(), first as u64, row as u32, stride as u64).unwrap();
            let decorate = |pixels: &[u8]| {
                let mut out = vec![0x55; first + 4 * stride + 3];
                for t in 0..4 {
                    for y in 0..3 {
                        let dest = first + t * stride + y * row;
                        let source = t * frame.bytes() as usize + y * line;
                        out[dest..dest + line].copy_from_slice(&pixels[source..source + line]);
                    }
                }
                out
            };
            let original = decorate(&packed);
            let mut graded = packed.clone();
            light.apply(0, &mut graded).unwrap();
            let expected = decorate(&graded);
            let mut whole = original.clone();
            map.apply(0, &mut whole).unwrap();
            assert_eq!(whole, expected, "{name}");
            for pos in 0..whole.len() {
                for len in [0, 1, 7, 23] {
                    let stop = (pos + len).min(whole.len());
                    let (a, b) = map.cover(pos as u64, stop as u64).unwrap();
                    let mut window = original[a as usize..b as usize].to_vec();
                    map.apply(a, &mut window).unwrap();
                    assert_eq!(
                        &window[pos - a as usize..stop - a as usize],
                        &expected[pos..stop],
                        "{name}, {pos}..{stop}"
                    );
                }
            }
        }
    }
}

#[test]
fn constant_y4m_luma_uses_the_smaller_field_and_keeps_markers_and_chroma() {
    let mut original = b"YUV4MPEG2 W3 H3 C420jpeg Ip F25:1\n".to_vec();
    let mut target = original.clone();
    for _ in 0..5 {
        for (bytes, luma) in [(&mut original, 32), (&mut target, 51)] {
            bytes.extend(b"FRAME\n");
            bytes.extend([luma; 9]);
            bytes.extend([110; 8]);
        }
    }
    let layout = Container::Y4m
        .parse(&original, original.len() as u64)
        .unwrap();
    assert_eq!(layout.count(), 5);
    let effect = layout
        .grade([0, 0, 3, 3], vec![constant(0, 19), constant(4, 19)])
        .unwrap();
    assert!(matches!(effect, Transform::Samples(_)));
    effect.apply(0, &mut original).unwrap();
    assert_eq!(original, target);
    assert!(layout.grade([0, 0, 3, 3], vec![constant(5, 1)]).is_err());
    assert!(Container::Y4m
        .parse(&original, original.len() as u64 + 1)
        .is_err());
    for head in [
        "YUV4MPEG2 W2 W2 H1 Cmono",
        "YUV4MPEG2 W2 H1 It Cmono",
        "YUV4MPEG2 W2 H1 C420p11",
        "YUV4MPEG2 W99999999 H1 Cmono",
    ] {
        let data = format!("{head}\nFRAME\n12");
        assert!(Container::Y4m
            .parse(data.as_bytes(), data.len() as u64)
            .is_err());
    }
}

#[test]
fn bitmap_inverts_coordinates_and_corners_without_touching_padding() {
    for signed_h in [-2i32, 2] {
        let mut data = vec![0; 70];
        data[..2].copy_from_slice(b"BM");
        for (i, v) in [
            (2, 70),
            (10, 54),
            (14, 40),
            (18, 2),
            (22, signed_h),
            (26, 1 + 24 * 65536),
        ] {
            data[i..i + 4].copy_from_slice(&v.to_le_bytes());
        }
        let info = Container::Bmp.parse(&data, 70).unwrap();
        let op = info
            .grade(
                [0, 0, 2, 2],
                vec![Key {
                    frame: 0,
                    corners: [3, 7, 13, 17],
                }],
            )
            .unwrap();
        let mut got = data.clone();
        op.apply(0, &mut got).unwrap();
        let top = [3, 3, 3, 7, 7, 7, 0, 0];
        let bottom = [13, 13, 13, 17, 17, 17, 0, 0];
        assert_eq!(&got[..54], &data[..54]);
        assert_eq!(
            &got[54..],
            if signed_h < 0 {
                [top, bottom]
            } else {
                [bottom, top]
            }
            .concat()
        );
        let mut bad = data.clone();
        bad[30] = 1;
        assert!(Container::Bmp.parse(&bad, 70).is_err());
        data[10] = 50;
        assert!(Container::Bmp.parse(&data, 70).is_err());
    }
}

#[test]
fn binary_pnm_does_not_confuse_the_first_sample_with_a_separator_or_comment() {
    for (kind, head, pixels) in [
        (
            Container::Ppm,
            b"P6\n# 8-bit\n2 1\n255\n".as_slice(),
            b"#  \n\t\r".as_slice(),
        ),
        (
            Container::Pgm,
            b"P5\n2\t1\n255 ".as_slice(),
            b"\n#".as_slice(),
        ),
    ] {
        let mut file = [head, pixels].concat();
        let layout = kind.parse(&file, file.len() as u64).unwrap();
        let op = layout.grade([0, 0, 2, 1], vec![constant(0, 3)]).unwrap();
        op.apply(0, &mut file).unwrap();
        assert_eq!(&file[..head.len()], head);
        assert_eq!(
            &file[head.len()..],
            pixels.iter().map(|v| v + 3).collect::<Vec<_>>()
        );
        assert!(kind.parse(&file, file.len() as u64 + 1).is_err());
    }
    for data in ["P5#", "P5 1 1 65535 x", "P5 1 1 -1\nx", "P5\n1 1 #"] {
        assert!(Container::Pgm
            .parse(data.as_bytes(), data.len() as u64)
            .is_err());
    }
}

#[test]
fn learns_missing_input_values_once_per_lane_without_revising_prior_predictions() {
    let mut tables = Transform::Tables(vec![[10; 256], [20; 256], [30; 256]]);
    let mut learn = TableCompletion::new(&tables, &[4, 5, 6]).unwrap();
    learn.observe(&mut tables, 0, &[4, 4, 4, 5], &[11, 40, 42, 51]);
    learn.observe(&mut tables, 4, &[4, 4, 5, 6, 6], &[41, 48, 59, 62, 80]);
    let mut pixels = [4, 4, 4, 5, 4, 4, 5, 6, 6];
    tables.apply(0, &mut pixels).unwrap();
    assert_eq!(pixels, [10, 40, 42, 51, 40, 42, 51, 62, 30]);
}
