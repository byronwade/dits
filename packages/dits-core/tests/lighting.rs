use dits_core::{
    lighting::{Frame, Key, Lighting, LAYOUTS},
    range_index::Plan,
    recipe::{Edit, Recipe, Transform, MAX_LOGICAL},
    Hash,
};

fn key(frame: u64, corners: [i32; 4]) -> Key {
    Key { frame, corners }
}

// Deliberately evaluate eight interpolation weights directly for every
// pixel. This reference never uses the implementation's run boundaries,
// constant-window tests or offset-to-pixel conversion.
fn sample(keys: &[Key], t: u64, x: u32, y: u32, w: u32, h: u32) -> i32 {
    let left = keys.iter().rev().find(|k| k.frame <= t).unwrap();
    let right = keys.iter().find(|k| k.frame >= t).unwrap();
    let d = (right.frame - left.frame).max(1);
    let tx = t - left.frame;
    let mut total = 0i128;
    let mut divisor = 0i128;
    let dx = (w - 1).max(1);
    let dy = (h - 1).max(1);
    for (k, weight) in [(left, d - tx), (right, tx)] {
        for (i, a) in [dx - x, x].into_iter().enumerate() {
            for (j, b) in [dy - y, y].into_iter().enumerate() {
                let u = i128::from(weight) * i128::from(a) * i128::from(b);
                divisor += u;
                total += i128::from(k.corners[i + 2 * j]) * u;
            }
        }
    }
    (2 * total + divisor).div_euclid(2 * divisor) as i32
}

#[test]
fn every_layout_full_and_cropped_spatial_temporal_gradients_match_eight_weights() {
    for name in LAYOUTS {
        let frame = Frame::new(name, 7, 5).unwrap();
        let channels = if name.starts_with("rgba") {
            4
        } else if name.starts_with("rgb") {
            3
        } else {
            1
        };
        let word = if name.ends_with("le") { 2 } else { 1 };
        let planes = if name.starts_with("yuv420") {
            24
        } else if name.starts_with("yuv422") {
            40
        } else if name.starts_with("yuv444") {
            70
        } else {
            0
        };
        let step = (7 * 5 * channels + planes) * word;
        assert_eq!(frame.bytes(), step as u64);
        let mask = (1i32 << frame.bits()) - 1;
        for [x0, y0, w, h] in [[0, 0, 7, 5], [1, 1, 5, 3], [2, 2, 2, 2]] {
            for corners in [[-235, 220, 18, -5], [11, -40, 254, 220], [13; 4]] {
                let keys = vec![
                    key(1, corners),
                    key(5, [3, -13, -7, 65]),
                    key(9, [-27; 4]),
                    key(11, [-27; 4]),
                ];
                let light = Lighting::new(frame, [x0, y0, w, h], keys.clone()).unwrap();
                let source = (0..step * 13 / word)
                    .flat_map(|i| {
                        let v = ((i * 971) as i32 & mask) as u16;
                        v.to_le_bytes().into_iter().take(word)
                    })
                    .collect::<Vec<_>>();
                let mut expected = source.clone();
                for t in 1..=11 {
                    for y in 0..h {
                        for x in 0..w {
                            let q = sample(&keys, t, x, y, w, h);
                            for c in 0..channels.min(3) {
                                let at = t as usize * step
                                    + word * ((((y + y0) * 7 + x + x0) as usize) * channels + c);
                                let prior = if word == 1 {
                                    u16::from(source[at])
                                } else {
                                    u16::from_le_bytes([source[at], source[at + 1]])
                                };
                                let next = (i32::from(prior) + q).clamp(0, mask) as u16;
                                expected[at..at + word]
                                    .copy_from_slice(&next.to_le_bytes()[..word]);
                            }
                        }
                    }
                }
                let mut all = source.clone();
                light.apply(0, &mut all).unwrap();
                assert!(all == expected, "{name}, {corners:?}");
                for pos in (0..all.len()).step_by(word) {
                    let n = word * ((pos * 11) % 19 + 1);
                    let end = all.len().min(pos + n);
                    let mut bytes = source[pos..end].to_vec();
                    light.apply(pos as u64, &mut bytes).unwrap();
                    assert_eq!(&bytes, &expected[pos..end], "{name}, {pos}");
                }
            }
        }
    }
}

#[test]
fn plateau_certificate_is_sound_even_at_key_boundaries_and_half_steps() {
    let frame = Frame::new("gray8", 4, 3).unwrap();
    let keys = vec![
        key(2, [-3; 4]),
        key(46, [1; 4]),
        key(90, [1, 3, 1, 3]),
        key(99, [1, 3, 1, 3]),
        key(111, [-5; 4]),
    ];
    let light = Lighting::new(frame, [0, 0, 4, 3], keys.clone()).unwrap();
    let mut stable = 0;
    for first in 0..117 {
        for end in first + 1..=118 {
            if let Some(signature) = light.constant(first * 12, end * 12) {
                stable += 1;
                for t in first..end {
                    for y in 0..3 {
                        for x in 0..4 {
                            let exp = if (2..=111).contains(&t) {
                                sample(&keys, t, x, y, 4, 3)
                            } else {
                                0
                            };
                            assert_eq!(exp, sample(&[key(0, signature)], 0, x, y, 4, 3));
                        }
                    }
                }
            }
        }
    }
    assert!(stable > 100);
    let gray = Frame::new("gray8", 1, 1).unwrap();
    let light = Lighting::new(gray, [0, 0, 1, 1], vec![key(0, [-1; 4]), key(4, [1; 4])]).unwrap();
    let mut bytes = [99; 5];
    light.apply(0, &mut bytes).unwrap();
    assert_eq!(bytes, [98, 99, 99, 100, 100]);
}

#[test]
fn sparse_window_in_a_terabyte_and_odd_sample_clipping() {
    let size = 1_000_000_000_000;
    let frame = Frame::new("yuv422p", 1000, 1000).unwrap();
    let light = Lighting::new(frame, [750, 900, 250, 100], vec![key(499999, [7; 4])]).unwrap();
    let mut edit = Edit::source(Hash::ZERO, "loop.yuv".into(), size);
    edit.transform = Transform::Lighting(light);
    let mut data = vec![250; 1_000_258];
    edit.transform
        .apply(size - data.len() as u64, &mut data)
        .unwrap();
    assert!(
        data[..8].iter().all(|&x| x == 250)
            && data[8..258].iter().all(|&x| x == 255)
            && data[258..].iter().all(|&x| x == 250)
    );
    assert!(Plan::new(size, &edit).unwrap().touched() <= 2);
    let gray = Frame::new("gray16le", 1, 1).unwrap();
    let extreme = Lighting::new(
        gray,
        [0, 0, 1, 1],
        vec![key(0, [-65535; 4]), key(MAX_LOGICAL / 2 - 1, [65535; 4])],
    )
    .unwrap();
    assert!(extreme.apply(1, &mut [0; 2]).is_err());
    let mut sample = [0; 2];
    extreme.apply(MAX_LOGICAL - 2, &mut sample).unwrap();
    assert_eq!(sample, [255, 255]);
}

#[test]
fn lighting_wire_rejects_bad_extents_unknown_layouts_and_unsorted_keys() {
    let frame = Frame::new("gray8", 2, 2).unwrap();
    let grade = Lighting::new(frame, [0, 0, 2, 2], vec![key(1, [-2, -1, 0, 1])]).unwrap();
    let mut edit = Edit::source(Hash::ZERO, "x".into(), 512);
    edit.transform = Transform::Lighting(grade);
    let value = Recipe::Edit(edit.clone());
    let wire=hex::decode(format!("444954535243500102{}010078000000000000000000020000000000000100000000000000080002000000020000000000000000000000020000000200000001000100000000000000feffffffffffffff000000000100000000000000","00".repeat(32))).unwrap();
    assert_eq!(value.encode().unwrap(), wire);
    assert_eq!(Recipe::decode(&wire).unwrap(), value);
    for i in 0..wire.len() {
        assert!(Recipe::decode(&wire[..i]).is_err());
    }
    for (at, v) in [
        (69, 18),
        (70, 0),
        (78, 2),
        (86, 3),
        (94, 0),
        (96, 255),
        (107, 128),
    ] {
        let mut bytes = wire.clone();
        bytes[at] = v;
        assert!(Recipe::decode(&bytes).is_err(), "{at}");
    }
    edit.length = 4;
    assert!(edit.output_size().is_err());
    edit.length = 9;
    assert!(edit.output_size().is_err());
    for sequence in [
        vec![],
        vec![key(0, [0; 4])],
        vec![key(0, [256; 4])],
        vec![key(1, [1; 4]); 2],
        vec![key(3, [1; 4]), key(1, [-1; 4])],
        vec![key(u64::MAX, [1; 4])],
    ] {
        assert!(Lighting::new(frame, [0, 0, 2, 2], sequence).is_err());
    }
    assert!(Lighting::new(frame, [0, 0, 1, 1], vec![key(0, [1, 2, 3, 4])]).is_err());
    assert!(Frame::new("unsupported", 1, 1).is_err());
}
