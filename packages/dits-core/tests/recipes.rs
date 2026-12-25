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
