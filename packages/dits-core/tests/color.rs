//! These vectors come from a separate signed Exp-Golomb implementation
//! and real decoded clips, not the Rust author.
use dits_core::weighted::color::Channels;

fn roundtrip(c: Channels) {
    let word = c.encode();
    assert_eq!(Channels::decode(word), Ok(c));
    assert!(word.windows(3).all(|p| p[..2] != [0, 0] || p[2] > 3));
    // A 0x5e precedes the table and 0x80 follows it.
    assert_eq!(word[0], 0x84);
    assert_eq!(word[15] & 7, 4);
}

#[test]
fn exact_color_vectors_reject_inconsistent_padding() {
    let cases = [
        ([128; 3], [0; 3], "843dc020201010080801004020200804"),
        ([128; 3], [17, 0, 0], "843d8221201010080801004020200804"),
        (
            [144, 96, 160],
            [17, 32, -32],
            "847c10022020c0811224a00804a00804",
        ),
        ([0; 3], [-128; 3], "847c02020101008080201008080201fc"),
        ([255; 3], [127; 3], "847c07f00fe01fc01fc01fc01fc6db6c"),
        (
            [255, 0, 128],
            [-128, 127, -128],
            "847c07f004040202e01017804040202c",
        ),
        (
            [127, 1, 200],
            [0, -128, 73],
            "847dc07f807fc0480048804080405b6c",
        ),
    ];
    for (gain, offset, vector) in cases {
        let c = Channels { gain, offset };
        roundtrip(c);
        let word = c.encode();
        assert_eq!(hex::encode(word), vector);
        for bit in [0usize, 1, 2, 5, 7, 8, 125, 126, 127] {
            let mut bad = word;
            bad[bit / 8] ^= 1 << (7 - bit % 8);
            assert!(Channels::decode(bad).is_err());
        }
    }
    for byte in u8::MIN..=u8::MAX {
        let word = [byte; 16];
        assert!(Channels::decode(word).is_err());
    }
}

#[test]
fn every_gain_offset_pair_per_channel_and_all_brightness_weights() {
    let mut counts = [0usize; 4];
    let neutral = Channels::default().encode();
    for value in i8::MIN..=i8::MAX {
        let c = Channels::lift(value);
        roundtrip(c);
        let word = c.encode();
        assert_eq!(word[..2], neutral[..2]);
        assert_eq!(word[5..], neutral[5..]);
        let changed = word.iter().zip(neutral).filter(|(a, b)| **a != *b).count();
        counts[changed] += 1;
        for multiplier in u8::MIN..=u8::MAX {
            for i in 0..3 {
                let mut test = Channels::default();
                test.gain[i] = multiplier;
                test.offset[i] = value;
                roundtrip(test);
            }
        }
    }
    assert_eq!(counts, [1, 0, 63, 192]);
}

// The syntax proof covers all tuples. Also sample simultaneous changes
// across all channels with a fixed, reproducible integer sequence.
#[test]
fn mixed_parameter_roundtrips_and_noncanonical_words() {
    let mut x = 3705u64;
    let mut next = || {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (x >> 48) as u8
    };
    for _ in 0..32768 {
        let gain = std::array::from_fn(|_| next());
        let offset = std::array::from_fn(|_| next() as i8);
        roundtrip(Channels { gain, offset });
        let mut raw = std::array::from_fn(|_| next());
        raw[0] = 0x84;
        raw[1] = (raw[1] & 3) | 0x7c;
        if let Ok(c) = Channels::decode(raw) {
            assert_eq!(c.encode(), raw);
        }
    }
}
