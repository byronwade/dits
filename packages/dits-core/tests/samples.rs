use dits_core::{
    recipe::{Edit, Recipe, Transform, MAX_LOGICAL},
    sample_layout::Container,
    samples::{infer, Field, Format, Samples},
    Hash,
};

#[test]
fn wire_is_fixed_and_truncated_or_unsupported_fields_fail() {
    let field = Field {
        format: Format::S24Be,
        start: 3,
        count: 6,
        stride: 9,
        active: 6,
    };
    let mut edit = Edit::source(Hash::ZERO, "x".into(), 512);
    edit.transform = Transform::Samples(Samples {
        field,
        amount: -65536,
    });
    let value = Recipe::Edit(edit);
    let wire=hex::decode(format!(
        "444954535243500102{}01007800000000000000000002000000000000010000000000000007040000ffff03000000000000000600000000000000090000000600000000000000","00".repeat(32)
    )).unwrap();
    assert_eq!(value.encode().unwrap(), wire);
    assert_eq!(Recipe::decode(&wire).unwrap(), value);
    for i in 0..wire.len() {
        assert!(Recipe::decode(&wire[..i]).is_err());
    }
    // Tag, format, high gain bits, count, stride, fractional width and overrun.
    let at = wire.len() - 34;
    for (n, b) in [
        (0, 99),
        (1, 9),
        (5, 0x13),
        (14, 0),
        (22, 0),
        (26, 5),
        (26, 12),
        (13, 1),
        (21, 255),
    ] {
        let mut v = wire.clone();
        v[at + n] = b;
        assert!(Recipe::decode(&v).is_err(), "{n}");
    }
    for f in [
        Field {
            start: u64::MAX,
            ..field
        },
        Field {
            count: u64::MAX,
            ..field
        },
        Field { active: 0, ..field },
        Field { stride: 0, ..field },
    ] {
        assert!(f.end().is_err());
    }
    assert!(field.cover(2, 1).is_err());
    assert!(field.cover(MAX_LOGICAL, MAX_LOGICAL + 1).is_err());
    assert!(Field::packed(Format::S24Le, 0, 4).is_err());
}

#[test]
fn binary32_integer_replay_including_subnormals_ties_carry_and_signed_zero() {
    let mut state = 0x4911_fcb7_u32;
    let mut bits = vec![
        0, 1, 2, 3, 5, 0x7fffff, 0x800000, 0x800001, 0x3f800000, 0x3fffffff, 0x7f7fffff,
        0x7f800000, 0xff800000, 0x7f800001, 0xffeaeaea, 0x80000000, 0x80000003,
    ];
    for _ in 0..25000 {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        bits.push(state);
    }
    for amount in [
        -16_000_000,
        -1_025_000,
        -500_000,
        -1,
        0,
        1,
        500_000,
        999_999,
        1_000_001,
        1_025_000,
        1_500_000,
        16_000_000,
    ] {
        for fmt in [Format::F32Le, Format::F32Be] {
            let encode = |n: &u32| {
                if fmt == Format::F32Le {
                    n.to_le_bytes()
                } else {
                    n.to_be_bytes()
                }
            };
            let mut bytes = bits.iter().flat_map(encode).collect::<Vec<_>>();
            let field = Field::packed(fmt, 0, bytes.len() as u64).unwrap();
            Samples { field, amount }.apply(0, &mut bytes).unwrap();
            for (raw, word) in bits.iter().zip(bytes.as_chunks::<4>().0.iter()) {
                let n = f32::from_bits(*raw);
                let reference = if n.is_finite() {
                    // Integer product has <=48 significant bits. The
                    // 1,000,000 denominator separates non-ties comfortably
                    // beyond the double precision rounding interval.
                    ((f64::from(n) * f64::from(amount) / 1_000_000.) as f32).to_bits()
                } else {
                    *raw
                };
                assert_eq!(*word, encode(&reference), "{raw:#x} {amount}");
            }
        }
    }
}

#[test]
fn pcm_endian_rounding_clipping_and_odd_strides() {
    for (fmt, big) in [
        (Format::S16Le, false),
        (Format::S16Be, true),
        (Format::S24Le, false),
        (Format::S24Be, true),
        (Format::S32Le, false),
        (Format::S32Be, true),
    ] {
        let width = fmt.width() as usize;
        let half = 1_i64 << (width * 8 - 1);
        let numbers = [
            -half,
            -half + 1,
            -51,
            -5,
            -3,
            -1,
            0,
            1,
            3,
            5,
            51,
            half - 2,
            half - 1,
        ];
        let field = Field {
            format: fmt,
            start: 1,
            count: numbers.len() as u64,
            stride: width as u32 + 1,
            active: width as u32,
        };
        let construct = |q: i64| {
            let mut result = vec![127];
            for n in numbers {
                let v = ((n * q + 32768).div_euclid(65536)).clamp(-half, half - 1);
                if big {
                    result.extend(&v.to_be_bytes()[8 - width..]);
                } else {
                    result.extend(&v.to_le_bytes()[..width]);
                }
                result.push(17);
            }
            result
        };
        let source = construct(65536);
        for amount in [-131072, -32768, 0, 32768, 131072] {
            let mut all = source.clone();
            let s = Samples { field, amount };
            s.apply(0, &mut all).unwrap();
            assert_eq!(all, construct(amount.into()));
            for a in 0..all.len() {
                for b in a + 1..=all.len() {
                    let (lo, hi) = field.cover(a as u64, b as u64).unwrap();
                    let (lo, hi) = (lo as usize, hi as usize);
                    assert!(a - lo < width && hi - b < width);
                    let mut part = source[lo..hi].to_vec();
                    s.apply(lo as u64, &mut part).unwrap();
                    assert_eq!(part, all[lo..hi]);
                }
            }
        }
    }
}

#[test]
fn infer_tolerates_header_noise_clips_and_outliers() {
    for (format, amount) in [
        (Format::F32Be, 1_025_000),
        (Format::F32Le, -500_000),
        (Format::S16Be, 88901),
        (Format::S24Le, 37119),
        (Format::S32Le, -190000),
        (Format::Byte, 17),
    ] {
        let w = format.width();
        let f = Field {
            format,
            start: 89,
            count: 1500,
            stride: 3 * w + 1,
            active: 3 * w,
        };
        let old = (0..f.end().unwrap())
            .map(|n| (n * 53 + n * n * 397 + 11) as u8)
            .collect::<Vec<_>>();
        let mut new = old.clone();
        let s = Samples { field: f, amount };
        s.apply(0, &mut new).unwrap();
        new[..11].fill(42);
        for i in (100..new.len()).step_by(771) {
            new[i] ^= 1;
        }
        assert_eq!(infer(f, &old, &new).unwrap().0, s);
        assert!(infer(f, &old, &old).is_none());
        assert!(infer(f, &old, &[]).is_none());
    }
}

#[test]
fn conservative_binary_mesh_parsers() {
    let header=b"ply\r\nformat binary_big_endian 1.0\r\ncomment test\r\nelement vertex 9\r\nproperty float x\r\nproperty float y\r\nproperty float z\r\nproperty uchar red\r\nproperty char green\r\nelement face 1\r\nproperty list uchar int vertex_indices\r\nend_header\r\n";
    let start = header.len() as u64;
    let layout = Container::Ply.layout(header, start + 9 * 14).unwrap();
    assert_eq!(
        layout.primary,
        Field {
            format: Format::F32Be,
            start,
            count: 9,
            stride: 14,
            active: 12
        }
    );
    assert_eq!(
        layout.red.unwrap(),
        Field {
            format: Format::Byte,
            start: start + 12,
            count: 9,
            stride: 14,
            active: 1
        }
    );
    assert!(Container::Ply.layout(header, start + 9 * 14 - 1).is_err());
    for i in 0..header.len() {
        assert!(Container::Ply.layout(&header[..i], start + 9 * 14).is_err());
    }
    let mut stl = [0; 84];
    stl[80] = 2;
    let field = Container::Stl.layout(&stl, 184).unwrap().primary;
    assert_eq!(
        field,
        Field {
            format: Format::F32Le,
            start: 96,
            count: 2,
            stride: 50,
            active: 36
        }
    );
    assert_eq!(Container::guess(&stl, 184), Some(Container::Stl));
    assert!(Container::Stl.layout(&stl, 185).is_err());
    assert!(Container::Stl.layout(&stl[..82], 184).is_err());
}

#[test]
fn sound_layout_rejects_compressed_truncated_and_ambiguous_data() {
    // Stereo signed 24-bit, 48 kHz, 2 frames.
    let wav = hex::decode(
        "524946463000000057415645666d7420100000000100020080bb00000065040006001800646174610c000000",
    )
    .unwrap();
    let aiff=hex::decode("464f524d0000003a41494646434f4d4d000000120002000000020018400ebb8000000000000053534e44000000140000000000000000").unwrap();
    for (container, fmt, header) in [
        (Container::Wave, Format::S24Le, wav),
        (Container::Aiff, Format::S24Be, aiff),
    ] {
        let start = header.len() as u64;
        let size = start + 12;
        assert_eq!(Container::guess(&header, size), Some(container));
        assert_eq!(
            container.layout(&header, size).unwrap().primary,
            Field::packed(fmt, start, 12).unwrap()
        );
        assert!(container.layout(&header, size + 1).is_err());
        for i in 0..header.len() {
            assert!(container.layout(&header[..i], size).is_err());
        }
        let mut malformed = header.clone();
        malformed[if container == Container::Wave { 20 } else { 11 }] = 7;
        assert!(container.layout(&malformed, size).is_err());
    }
}
