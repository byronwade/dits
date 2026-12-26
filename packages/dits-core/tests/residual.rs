use dits_core::{
    recipe::{Edit, Recipe, MAX_BLOCK_SIZE},
    residual::{block_width, decode, encode, Part, Residual},
    Hash,
};

#[test]
fn golden_entropy_singleton_binary_and_literal() {
    let values =
        hex::decode("b364285caa19597d28a466a05e378f96360b718c311bea366ed4ff96878f3057").unwrap();
    let mut binary = Vec::new();
    for byte in values {
        for bit in (0..8).rev() {
            binary.push(16 + 2 * ((byte >> bit) & 1));
        }
    }
    let examples=[
        (vec![201;64],"4449545345525201014000000000c9ffff00008000"),
        (vec![17,32,0],"44495453455252010003000000112000"),
        (binary,"444954534552520101000100000110ff7f12ff7f09b38000854e952626afc50959811efb7c1a1b34638c2376159b5dcaffda783c033a8000")
    ];
    for (data, wire) in examples {
        let bytes = hex::decode(wire).unwrap();
        assert_eq!(decode(&bytes, data.len()).unwrap(), data);
        assert_eq!(encode(&data).unwrap().unwrap(), bytes);
        for i in 0..bytes.len() {
            assert!(decode(&bytes[..i], data.len()).is_err());
        }
        for i in [0, 7, 8, 9, 11, 12] {
            let mut changed = bytes.clone();
            changed[i] = 255;
            assert!(decode(&changed, data.len()).is_err());
        }
        assert!(decode(&bytes, data.len() + 1).is_err());
        let mut changed = bytes.clone();
        changed.push(0);
        assert!(decode(&changed, data.len()).is_err());
    }
}

#[test]
fn bounded_blocks_entropy_errors_and_random_alphabets() {
    assert!(encode(&[]).is_err());
    assert_eq!(encode(&[0; 64]).unwrap(), None);
    assert!(decode(&[], MAX_BLOCK_SIZE as usize + 1).is_err());
    let mut malformed = encode(&[201; 64]).unwrap().unwrap();
    for index in [13, 15, 16, 17, 18, 20] {
        malformed[index] ^= 1;
        assert!(decode(&malformed, 64).is_err());
        malformed[index] ^= 1;
    }
    let mut state = 0x1097_1ee3u32;
    for i in 0..384 {
        let n = 1 + (i * 257) % 7001;
        let alphabet = 1 + (i * 11) % 256;
        let mut data = Vec::with_capacity(n);
        for j in 0..n {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let value = ((state >> 11) % alphabet as u32) as u8;
            data.push(match i % 4 {
                0 => value,
                1 => {
                    if state % 100 < 91 {
                        17
                    } else {
                        value
                    }
                }
                2 => j as u8,
                _ => (j % 7) as u8,
            });
        }
        data[0] = 17;
        let wire = encode(&data).unwrap().unwrap();
        assert!(wire.len() <= data.len() + 13);
        assert_eq!(decode(&wire, n).unwrap(), data);
        assert_eq!(encode(&data).unwrap().unwrap(), wire);
    }
}

#[test]
fn structure_and_one_bit_per_sample_are_nearly_free_of_overhead() {
    let mut state = 0x3912_9031u32;
    let data = (0..1 << 20)
        .map(|_| {
            state = state.wrapping_mul(22695477).wrapping_add(1);
            16 + 2 * (state >> 31) as u8
        })
        .collect::<Vec<_>>();
    let encoded = encode(&data).unwrap().unwrap();
    assert!(encoded.len() <= data.len() / 8 + 32);
    assert_eq!(decode(&encoded, data.len()).unwrap(), data);
    for stride in [1, 2, 3, 4, 6, 8, 12, 16, 24, 32] {
        let data = (0..1 << 16)
            .map(|n| if n % stride == 0 { 15 } else { 16 })
            .collect::<Vec<_>>();
        let encoded = encode(&data).unwrap().unwrap();
        assert!(encoded.len() < 150);
        assert_eq!(decode(&encoded, data.len()).unwrap(), data);
    }
}

#[test]
fn directory_golden_and_malformed_predictors() {
    let predictor = Edit::source(Hash::ZERO, "x".into(), 512);
    let part = Part {
        index: 0,
        bytes: 32,
        hash: Hash::from_bytes([0xa4; 32]),
    };
    let value = Recipe::Residual(Residual {
        predictor,
        parts: vec![part],
    });
    let expected=hex::decode(format!("44495453524350010549000000444954535243500102{}0100780000000000000000000200000000000001000000000000000000000000010000000000000020000000{}","00".repeat(32),"a4".repeat(32))).unwrap();
    assert_eq!(value.encode().unwrap(), expected);
    assert_eq!(Recipe::decode(&expected).unwrap(), value);
    assert_eq!(block_width(4 << 40), 4 << 20);
    assert_eq!(block_width((4 << 40) + 1), 16 << 20);
    for i in 0..expected.len() {
        assert!(Recipe::decode(&expected[..i]).is_err());
    }
    let n = expected.len();
    for (index, byte) in [
        (7, 2),
        (8, 99),
        (9, 255),
        (21, 5),
        (n - 44, 0),
        (n - 40, 1),
        (n - 36, 13),
        (n - 33, 1),
    ] {
        let mut damaged = expected.clone();
        damaged[index] = byte;
        assert!(Recipe::decode(&damaged).is_err());
    }
    let Recipe::Residual(mut m) = value else {
        unreachable!()
    };
    m.parts.push(part);
    assert!(m.output_size().is_err());
    m.parts.pop();
    m.predictor.start = 1;
    assert!(m.output_size().is_err());
}
