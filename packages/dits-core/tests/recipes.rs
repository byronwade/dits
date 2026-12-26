//! Portable wire and arithmetic checks. Expected bytes are assembled without
//! calling the production encoder. These are required in both feature builds.
use dits_core::{
    predict::{choose, Corrections, OffsetFit},
    recipe::{Block, Edit, Patch, Recipe, Transform, MAX_BLOCK_SIZE, MAX_LOGICAL},
    Hash,
};

fn sample() -> Edit {
    Edit::source(Hash::ZERO, "x".to_owned(), 512)
}

#[test]
fn golden_v1_blocks_and_edit() {
    let block = Block {
        hash: Hash::from_bytes([0xab; 32]),
        size: 4,
        count: 7,
    };
    let mut simple = sample();
    simple.patches.push(Patch {
        at: 128,
        remove: 2,
        data: vec![0x42, 0x40],
    });
    let pairs=[
        (Recipe::Blocks(vec![block]),format!("44495453524350010101000000{}0400000007000000","ab".repeat(32))),
        (Recipe::Edit(simple),format!("444954535243500102{}0100780000000000000000000200000000000001000000000000000001000000800102024240","00".repeat(32)))
    ];
    for (value, vector) in pairs {
        let bytes = hex::decode(vector).unwrap();
        assert_eq!(value.encode().unwrap(), bytes);
        assert_eq!(Recipe::decode(&bytes).unwrap(), value);
        for end in 0..bytes.len() {
            assert!(Recipe::decode(&bytes[..end]).is_err());
        }
        for i in [0usize, 7, 8] {
            let mut changed = bytes.clone();
            changed[i] = 99;
            assert!(Recipe::decode(&changed).is_err());
        }
        let mut extra = bytes;
        extra.push(0);
        assert!(Recipe::decode(&extra).is_err());
    }
}

#[test]
fn malformed_and_noncanonical_programs_are_rejected() {
    let mut bytes = Recipe::Edit(sample()).encode().unwrap();
    let count = bytes.len() - 4;
    bytes[count] = 1;
    for patch in [
        &[128, 0, 1, 1, 42][..], // redundant LEB128
        &[1, 128, 0, 1, 42],
        &[1, 1, 129, 0, 42],
        &[255, 255, 255, 255, 255, 255, 255, 127, 1, 1, 42],
        &[0, 0, 0],
        &[255, 3, 2, 1, 0],
        &[1, 1, 128, 128, 128, 4],
    ] {
        assert!(Recipe::decode(&[&bytes[..], patch].concat()).is_err());
    }
    bytes[count..].fill(255);
    assert!(Recipe::decode(&bytes).is_err());
    let mut bad = sample();
    bad.start = u64::MAX;
    assert!(bad.output_size().is_err());
    bad = sample();
    bad.repeat = MAX_LOGICAL / 512 + 1;
    assert!(bad.output_size().is_err());
    bad.repeat -= 1;
    assert_eq!(bad.output_size(), Ok(MAX_LOGICAL));
    bad.patches = vec![Patch {
        at: 0,
        remove: 0,
        data: vec![1],
    }];
    assert!(bad.output_size().is_err());
    for offset in [0, 1, 2, 3] {
        bad = sample();
        bad.patches = vec![
            Patch {
                at: 1,
                remove: 2,
                data: vec![1, 2],
            },
            Patch {
                at: offset,
                remove: 1,
                data: vec![4],
            },
        ];
        assert!(bad.output_size().is_err());
    }
    let b = Block {
        hash: Hash::ZERO,
        size: MAX_BLOCK_SIZE,
        count: 1,
    };
    assert!(Recipe::Blocks(vec![b.clone(), b.clone()]).encode().is_err());
    assert!(Recipe::Blocks(vec![Block {
        count: u32::MAX,
        ..b
    }])
    .encode()
    .is_err());
    assert!(Recipe::Blocks(vec![]).encode().is_err());
    for invalid in [
        Transform::Add {
            delta: -256,
            period: 1,
            active: 1,
        },
        Transform::Add {
            delta: 0,
            period: 1,
            active: 1,
        },
        Transform::Add {
            delta: 8,
            period: 2,
            active: 2,
        },
        Transform::Add {
            delta: 8,
            period: 1,
            active: 0,
        },
        Transform::Tables(vec![]),
        Transform::Tables(vec![[42; 256]; 5]),
        Transform::Gain(16 * 65536 + 1),
    ] {
        assert!(invalid.validate().is_err());
    }
}

fn noise(n: usize) -> Vec<u8> {
    let mut x = 0xb1ba_98a3u32;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

#[test]
fn cropped_windows_match_independent_saturated_arithmetic() {
    let source = noise(10_040);
    for (period, active) in [(1, 1), (4, 3), (257, 61), (1000, 500), (9999, 3901)] {
        for delta in [-255, -120, -17, -1, 1, 31, 200, 255] {
            let transform = Transform::Add {
                delta,
                period,
                active,
            };
            let mut edited = source.clone();
            for (i, data) in edited.chunks_mut(37).enumerate() {
                transform.apply(37 * i as u64, data).unwrap();
            }
            for (i, b) in edited.iter().enumerate() {
                let d = if i as u64 % period < active { delta } else { 0 };
                assert_eq!(*b, (i16::from(source[i]) + d).clamp(0, 255) as u8);
            }
        }
    }
    let gain = Transform::Gain(32768);
    let mut values = [-32768i16, -3, -2, -1, 0, 1, 2, 3, 32767]
        .into_iter()
        .flat_map(i16::to_le_bytes)
        .collect::<Vec<_>>();
    gain.apply(0, &mut values).unwrap();
    assert_eq!(
        values,
        [-16384i16, -1, -1, 0, 0, 1, 1, 2, 16384]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect::<Vec<_>>()
    );
    assert!(gain.apply(1, &mut values).is_err());
    assert!(gain.apply(0, &mut values[1..]).is_err());
}

#[test]
fn detectors_can_explain_brightness_rgb_curves_and_audio_without_residuals() {
    let source = noise(48 * 1024);
    let transforms = [
        Transform::Add {
            delta: -32,
            period: 1,
            active: 1,
        },
        Transform::Add {
            delta: 7,
            period: 4,
            active: 3,
        },
        Transform::Tables(vec![
            std::array::from_fn(|i| (i * i / 255) as u8),
            std::array::from_fn(|i| (255 - i) as u8),
            std::array::from_fn(|i| (i ^ 63) as u8),
        ]),
        Transform::Gain(81920),
        Transform::Gain(-32768),
    ];
    for transform in transforms {
        let mut dest = source.clone();
        transform.apply(0, &mut dest).unwrap();
        let model = choose(&source, &dest, source.len() as u64).unwrap();
        let mut trial = source.clone();
        model.apply(0, &mut trial).unwrap();
        assert!(trial == dest, "{transform:?} was not recovered");
    }
    let mut unrelated = source.clone();
    unrelated.reverse();
    assert!(choose(&source, &unrelated, source.len() as u64).is_none());
}

#[test]
fn independent_replay_of_streamed_sparse_runs() {
    let source = noise(10003);
    let mut dest = source.clone();
    for i in (0..dest.len()).step_by(17) {
        let n = (i + 5).min(dest.len());
        dest[i..n].fill(31);
    }
    for width in [1, 2, 3, 17, 18, 255, 4096, 1 << 20] {
        let mut runs = Corrections::default();
        for (old, new) in source.chunks(width).zip(dest.chunks(width)) {
            assert!(runs.extend(old, new, 1 << 20));
        }
        let mut edit = Edit::source(Hash::ZERO, "x".into(), source.len() as u64);
        edit.patches = runs.finish();
        let recipe = Recipe::Edit(edit);
        let Recipe::Edit(parsed) = Recipe::decode(&recipe.encode().unwrap()).unwrap() else {
            panic!()
        };
        let mut actual = source.clone();
        for p in parsed.patches {
            actual[p.at as usize..(p.at + p.remove) as usize].copy_from_slice(&p.data);
        }
        assert!(actual == dest);
    }
    assert!(!Corrections::default().extend(&source, &dest, 32));
}

#[test]
fn region_is_a_bounded_transform_with_absolute_seeks() {
    let mut edit = sample();
    edit.transform = Transform::Region {
        delta: -13,
        begin: 12,
        length: 480,
        period: 6,
        active: 4,
    };
    let encoded = Recipe::Edit(edit.clone()).encode().unwrap();
    let wire=hex::decode(format!("444954535243500102{}01007800000000000000000002000000000000010000000000000004f3ff0c00000000000000e0010000000000000600000000000000040000000000000000000000","00".repeat(32))).unwrap();
    assert_eq!(encoded, wire);
    assert_eq!(Recipe::decode(&wire).unwrap(), Recipe::Edit(edit.clone()));
    for i in 0..512 {
        let mut buf = vec![25; 71];
        edit.transform.apply(i, &mut buf).unwrap();
        for (offset, &x) in (i..).zip(&buf) {
            assert_eq!(
                x,
                if (12..492).contains(&offset) && (offset - 12) % 6 < 4 {
                    12
                } else {
                    25
                }
            );
        }
    }
    for (begin, length, period) in [
        (0, 0, 1),
        (0, 512, 1),
        (1, 512, 1),
        (0, 101, 4),
        (u64::MAX, 1, 1),
        (0, 256, 0),
    ] {
        edit.transform = Transform::Region {
            delta: 1,
            begin,
            length,
            period,
            active: 1,
        };
        assert!(edit.output_size().is_err());
    }
}

#[test]
fn streaming_offset_inference_covers_clipping_boundaries_and_planar_layouts() {
    for (p, a) in [(12, 8), (8, 4), (12, 4), (4, 3), (1, 1)] {
        for delta in [-92i16, 19, 244] {
            let mut base = vec![0; 2304];
            for (i, x) in base.iter_mut().enumerate() {
                *x = (i * 97 % 256) as u8;
            }
            base[0] = 123;
            let (begin, end) = if p == 1 { (125, 2030) } else { (0, base.len()) };
            let mut target = base.clone();
            for i in begin..end {
                if i % p < a {
                    target[i] = (i16::from(base[i]) + delta).clamp(0, 255) as u8;
                }
            }
            assert!(OffsetFit::plausible(&base, &target));
            for n in [1, 3, 7, 64, 2304] {
                let mut fit = OffsetFit::new(base.len() as u64);
                for (old, new) in base.chunks(n).zip(target.chunks(n)) {
                    assert!(fit.extend(old, new), "{p},{a},{delta},{n}");
                }
                let mut output = base.clone();
                fit.finish().unwrap().apply(0, &mut output).unwrap();
                assert!(output == target);
            }
        }
    }
    assert!(!OffsetFit::plausible(&[1, 2], &[3, 1]));
    let mut fit = OffsetFit::new(8);
    assert!(fit.extend(&[3, 3, 4, 3], &[3, 4, 4, 3]));
    assert!(!fit.extend(&[3, 3, 4, 3], &[3, 4, 4, 3]));
    assert!(OffsetFit::new(5).finish().is_none());
}

#[test]
fn word_offsets_have_canonical_bytes_and_reject_invalid_layouts() {
    let mut edit = sample();
    edit.transform = Transform::Words {
        bits: 10,
        delta: -64,
        begin: 12,
        length: 480,
        period: 12,
        active: 8,
    };
    let expected = hex::decode(format!(
        "444954535243500102{}010078000000000000000000020000000000000100000000000000050ac0ffffff0c00000000000000e0010000000000000c00000000000000080000000000000000000000",
        "00".repeat(32))).unwrap();
    let encoded = Recipe::Edit(edit.clone()).encode().unwrap();
    assert_eq!(expected, encoded);
    assert_eq!(
        Recipe::decode(&expected).unwrap(),
        Recipe::Edit(edit.clone())
    );
    for i in 0..encoded.len() {
        assert!(Recipe::decode(&encoded[..i]).is_err());
    }
    for (i, x) in [
        (7, 2),
        (68, 77),
        (69, 0),
        (69, 8),
        (69, 17),
        (74, 1),
        (82, 1),
        (90, 0),
        (98, 15),
    ] {
        let mut wrong = encoded.clone();
        wrong[i] = x;
        assert!(
            Recipe::decode(&wrong).is_err(),
            "unexpectedly accepted change to byte {i}"
        );
    }
    for (bits, delta, begin, length, period, active) in [
        (8, 2, 0, 512, 2, 2),
        (17, 2, 0, 512, 2, 2),
        (10, 0, 0, 512, 2, 2),
        (10, -1024, 0, 512, 2, 2),
        (16, 65536, 0, 512, 2, 2),
        (16, 3, 1, 480, 4, 2),
        (10, -11, 34, 480, 4, 2),
        (12, 8, 0, 480, 16, 7),
        (12, 8, 0, 480, 16, 16),
        (12, 8, 0, 480, 16, 0),
        (12, 8, 0, 480, 16, 18),
        (12, 8, 0, 480, 0, 0),
    ] {
        edit.transform = Transform::Words {
            bits,
            delta,
            begin,
            length,
            period,
            active,
        };
        assert!(edit.output_size().is_err(), "{:?}", edit.transform);
    }
}

#[test]
fn native_word_inference_and_clipping_are_exact_across_sample_depths() {
    for bits in 9..=16 {
        let peak = (1_i32 << bits) - 1;
        for delta in [-255, 43] {
            for (period, active) in [(90, 60), (64, 32), (96, 32), (8, 6), (2, 2)] {
                let old: Vec<u8> = (0..period * 300)
                    .map(|i| ((i * 6271 + 260) & peak) as u16)
                    .flat_map(u16::to_le_bytes)
                    .collect();
                let new: Vec<u8> = old
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .enumerate()
                    .map(|(i, pair)| {
                        let value = i32::from(u16::from_le_bytes(*pair));
                        let y = if (2 * i as i32) % period < active {
                            (value + delta).clamp(0, peak)
                        } else {
                            value
                        };
                        y as u16
                    })
                    .flat_map(u16::to_le_bytes)
                    .collect();
                let mut fit = OffsetFit::words(&old, &new, old.len() as u64).unwrap();
                for (x, y) in old.chunks(268).zip(new.chunks(268)) {
                    assert!(fit.extend(x, y), "failed for {bits} bits, period {period}");
                }
                let model = fit.finish().unwrap();
                let mut actual = old.clone();
                for (i, x) in actual.chunks_mut(94).enumerate() {
                    model.apply(i as u64 * 94, x).unwrap();
                }
                assert!(new == actual, "wrong output for {model:?}");
                assert!(model.apply(1, &mut [0; 2]).is_err());
            }
        }
    }
}

#[test]
fn pcm_header_does_not_bias_gain_estimates() {
    for q in [32768, 88474, -65536] {
        let mut source = b"RIFF\x40\xca\x08\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x02\x00\x80\xbb\x00\x00\x00\xee\x02\x00\x04\x00\x10\x00data\x20\xca\x08\x00".to_vec();
        source.extend((0..48_000).map(|i| ((7919 * i + 3) % 255) as u8));
        let mut target = source.clone();
        Transform::Gain(q).apply(0, &mut target[44..]).unwrap();
        assert_eq!(choose(&source, &target, 576044), Some(Transform::Gain(q)));
    }
}

#[test]
fn infer_clipped_planes_inside_a_shot_even_with_identical_samples() {
    // The sampled start, middle and trailer are identical. More than 64
    // clipped samples conceal the beginning of each adjusted plane.
    for (period, active) in [
        (1536, 1024),
        (2048, 1024),
        (3072, 1024),
        (1536, 1152),
        (1743, 1099),
        (4001, 3200),
    ] {
        for bits in [8, 10, 12, 16] {
            let peak = (1_i32 << bits) - 1;
            for delta in [-71, 109] {
                let mut original = Vec::new();
                let mut target = Vec::new();
                for i in 0..period * 17 {
                    let frame = i / period;
                    let phase = i % period;
                    let selected = (2..6).contains(&frame) && phase < active;
                    let x = if selected && (phase < 90 + frame * 5 || phase + 73 >= active) {
                        if delta > 0 {
                            peak
                        } else {
                            0
                        }
                    } else {
                        (i * 83 + 31) & peak
                    };
                    let y = if selected {
                        (x + delta).clamp(0, peak)
                    } else {
                        x
                    };
                    if bits == 8 {
                        original.push(x as u8);
                        target.push(y as u8);
                    } else {
                        original.extend_from_slice(&(x as u16).to_le_bytes());
                        target.extend_from_slice(&(y as u16).to_le_bytes());
                    }
                }
                for chunk in [48, 2048, 5398, original.len()] {
                    let size = original.len() as u64;
                    let mut fit = if bits == 8 {
                        OffsetFit::new(size)
                    } else {
                        OffsetFit::words(&original[..4096], &target[..4096], size).unwrap()
                    };
                    for (left, right) in original.chunks(chunk).zip(target.chunks(chunk)) {
                        assert!(
                            fit.extend(left, right),
                            "{period}, {bits}, {delta}, {chunk}"
                        );
                    }
                    let transform = fit.finish().unwrap();
                    assert!(matches!(
                        transform,
                        Transform::Region { .. } | Transform::Words { .. }
                    ));
                    let mut output = original.clone();
                    transform.apply(0, &mut output).unwrap();
                    assert!(output == target, "{transform:?}");
                }
            }
        }
    }
}

#[test]
fn any_accepted_small_offset_fit_is_exact_across_arbitrary_stops() {
    // Independently assign every site to changed, inactive or invisibly
    // clipped. Include multiple separated shots and internal ambiguous runs.
    for code in 0..3usize.pow(9) {
        let mut digits = code;
        let mut before = [5u8; 9];
        let mut after = before;
        for (a, b) in before.iter_mut().zip(&mut after) {
            match digits % 3 {
                1 => *b = 9,
                2 => {
                    *a = 255;
                    *b = 255;
                }
                _ => {}
            }
            digits /= 3;
        }
        for width in [1, 4, 9] {
            let mut fit = OffsetFit::new(9);
            if before
                .chunks(width)
                .zip(after.chunks(width))
                .all(|(a, b)| fit.extend(a, b))
            {
                if let Some(model) = fit.finish() {
                    let mut trial = before;
                    model.apply(0, &mut trial).unwrap();
                    assert_eq!(trial, after, "{before:?} {model:?}");
                }
            }
        }
    }
}

#[test]
fn retain_isolated_retouches_even_outside_all_sampled_windows() {
    for wide in [false, true] {
        let width = if wide { 2 } else { 1 };
        let mut base = vec![25u8; 1_000_000 * width];
        if wide {
            for pair in base.chunks_mut(2) {
                pair[1] = 200;
            }
        }
        let mut target = base.clone();
        for frame in 30..60 {
            for i in 0..7200 {
                target[(frame * 10000 + i) * width] += 11;
            }
        }
        target[327034 * width] += 17;
        target[327035 * width] += 17;
        let last = target.len() - 1;
        target[last] ^= 1;
        let create = || {
            let mut fit = OffsetFit::with_repairs(
                &base[last + 1 - 4096..],
                &target[last + 1 - 4096..],
                base.len() as u64,
                wide,
            )
            .unwrap();
            for (a, b) in base.chunks(9816).zip(target.chunks(9816)) {
                assert!(fit.extend(a, b));
            }
            fit
        };
        assert!(
            create().finish().is_none(),
            "a caller must take the corrections too"
        );
        let (model, repairs) = create().finish_edit().unwrap();
        assert_eq!(repairs.len(), 2);
        assert_eq!(repairs[0].remove, 2 * width as u64);
        let mut result = base;
        model.apply(0, &mut result).unwrap();
        for patch in repairs {
            let at = patch.at as usize;
            result[at..at + patch.data.len()].copy_from_slice(&patch.data);
        }
        assert!(result == target);
    }
}
