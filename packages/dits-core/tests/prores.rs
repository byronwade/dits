use dits_core::{
    assemble::{Assembly, Piece},
    prores::{adjust, Policy, Run},
    recipe::{Recipe, MAX_LOGICAL},
    Hash,
};

fn plane(value: i32, blocks: u32) -> Vec<u8> {
    let zig = if value >= 0 {
        value * 2
    } else {
        -2 * value - 1
    };
    let mut bits = format!("{:b}", zig + 32);
    bits = "0".repeat(bits.len() - 6) + &bits;
    // Second DC has an order-3 Rice code. The remaining zeros need one bit each.
    bits += "1000";
    bits += &"1".repeat(blocks as usize - 2);
    while !bits.len().is_multiple_of(8) {
        bits.push('0')
    }
    bits.as_bytes()
        .as_chunks::<8>()
        .0
        .iter()
        .map(|x| u8::from_str_radix(std::str::from_utf8(x).unwrap(), 2).unwrap())
        .collect()
}

fn sample(values: &[i32], scale: u8) -> Vec<u8> {
    let mut out = vec![0u8; 156 + 8 + values.len() * 2];
    out[4..8].copy_from_slice(b"icpf");
    out[9] = 148;
    out[16..18].copy_from_slice(&(values.len() as u16 * 16).to_be_bytes());
    out[19] = 16;
    out[20] = 128;
    out[27] = 3;
    out[28..156].fill(4);
    out[156] = 64;
    out[161..163].copy_from_slice(&(values.len() as u16).to_be_bytes());
    for (i, &x) in values.iter().enumerate() {
        let y = plane(x, 4);
        let n = 10 + y.len();
        out[164 + i * 2..166 + i * 2].copy_from_slice(&(n as u16).to_be_bytes());
        out.extend([48, scale, 0, y.len() as u8, 0, 2]);
        out.extend(y);
        out.extend(plane(0, 2));
        out.extend(plane(0, 2));
    }
    let n = out.len() as u32;
    out[..4].copy_from_slice(&n.to_be_bytes());
    out[157..161].copy_from_slice(&(n - 156).to_be_bytes());
    out
}

#[test]
fn prefix_plane_and_frame_constraints_have_different_optima() {
    let base = sample(&[0], 1);
    assert_eq!(&base[172..174], &[0x82, 0x30]);
    for (mode, dc) in [
        (Policy::Prefix, 15),
        (Policy::Plane, 111),
        (Policy::Frame, 111),
        (Policy::Nearest, 136),
    ] {
        let image = adjust(&base, 17, mode).unwrap();
        assert_eq!(image.data, sample(&[dc], 1));
        assert_eq!(image.stats.max_error, (544 - 4 * dc) as u32);
    }
    let input = sample(&[0, 136], 1);
    let expected = sample(&[-136, 0], 1);
    let fit = adjust(&input, -17, Policy::Frame).unwrap();
    assert_eq!(fit.data, expected);
    assert_eq!(fit.data.len(), input.len());
    assert_eq!(fit.stats.loss, 0);
    assert_eq!(fit.stats.resized, 2);
    assert!(adjust(&input, -17, Policy::Plane).unwrap().stats.loss > 0);
    assert_eq!(adjust(&fit.data, 17, Policy::Frame).unwrap().data, input);
}

#[test]
fn frame_optimizer_matches_exhaustive_signed_search_for_two_slice_frames() {
    // Every admissible DC lies between -192 and +192 at scale 128.
    // Enumerate all pairs, independently of how the solver groups codes.
    let options = (-192..=192)
        .map(|x| (x, plane(x, 4).len()))
        .collect::<Vec<_>>();
    for (a, b) in [
        (-126, 5),
        (-86, 47),
        (0, 120),
        (16, -16),
        (65, 45),
        (8, -74),
    ] {
        let file = sample(&[a, b], 32);
        let budget = plane(a, 4).len() + plane(b, 4).len();
        for d in [-225, -65, -2, 26, 68, 127, 224] {
            let cost =
                |x: i32, old: i32| 4 * ((x - old) * 128 - 32 * d).unsigned_abs().pow(2) as u64;
            let mut best = u64::MAX;
            for &(x, m) in &options {
                for &(y, n) in &options {
                    if m + n == budget {
                        best = best.min(cost(x, a) + cost(y, b));
                    }
                }
            }
            let frame = adjust(&file, d as i16, Policy::Frame).unwrap();
            assert_eq!(frame.data.len(), file.len());
            assert_eq!(frame.stats.loss, best);
        }
    }
}

#[test]
fn malformed_samples_are_bounded_and_never_interpreted_as_successful_truncations() {
    let input = sample(&[-8, 13, 50], 1);
    for i in 0..input.len() {
        assert!(adjust(&input[..i], 1, Policy::Frame).is_err());
    }
    for (at, v) in [
        (0, 255),
        (4, 0),
        (9, 126),
        (20, 0),
        (25, 1),
        (29, 0),
        (156, 0),
        (159, 255),
        (162, 5),
        (163, 1),
        (165, 0),
        (170, 63),
        (171, 0),
        (172, 255),
        (174, 255),
        (176, 0),
    ] {
        let mut invalid = input.clone();
        invalid[at] = v;
        assert!(adjust(&invalid, 17, Policy::Plane).is_err(), "at {at}");
    }
    for delta in [i16::MIN, -256, 0, 256, i16::MAX] {
        assert!(adjust(&input, delta, Policy::Frame).is_err());
    }
    // Prefixes and padding may change interpretation. No unchecked
    // offsets, oversized shifts or index arithmetic should panic.
    for i in 0..input.len() {
        for bit in 0..8 {
            let mut damaged = input.clone();
            damaged[i] ^= 1 << bit;
            if let Ok(output) = adjust(&damaged, -40, Policy::Frame) {
                assert_eq!(output.data.len(), input.len());
            }
        }
    }
}

#[test]
fn sample_index_reuses_existing_stsz_checks_frame_sizes_and_bounds_each_seek() {
    let src = sample(&[0], 1);
    let n = src.len() as u32;
    assert_eq!(n, 178);
    let run = Run::new(16, 2 * n as u64, 8, 2, 17, Policy::Nearest, vec![1, 1]).unwrap();
    assert_eq!(run.output_len(), 358);
    let index = run.index(&n.to_be_bytes().repeat(2)).unwrap();
    assert!(run.index(&n.to_be_bytes()).is_err());
    assert!(run.index(&(n + 1).to_be_bytes().repeat(2)).is_err());
    for offset in 0..358 {
        let frame = index.sample(offset).unwrap();
        let i = offset / 179;
        assert_eq!(frame.input_at, 16 + i * 178);
        assert_eq!(frame.output_at, i * 179);
        assert_eq!(index.render(frame, &src).unwrap(), sample(&[136], 1));
    }
    assert!(index.sample(358).is_none());
    let wrong = Run::new(16, 178, 0, 1, 17, Policy::Nearest, vec![0])
        .unwrap()
        .index(&[])
        .unwrap();
    assert!(wrong.render(wrong.sample(0).unwrap(), &src).is_err());
    assert!(Run::new(MAX_LOGICAL, 178, 0, 1, 17, Policy::Plane, vec![]).is_err());
    assert!(Run::new(0, 178, 0, 1, 17, Policy::Plane, vec![1]).is_err());
    assert!(Run::new(0, 178, 0, 0, 17, Policy::Nearest, vec![]).is_err());
    assert!(Run::new(0, 178, 0, 1, 17, Policy::Nearest, vec![i32::MIN]).is_err());
}

#[test]
fn canonical_piece_three_vector_rejects_malformed_tags_lengths_and_duplicate_stages() {
    let run = Run::new(16, 356, 8, 2, 17, Policy::Nearest, vec![1, -1]).unwrap();
    let mut assembly = Assembly {
        manifest: Hash::ZERO,
        path: "v".into(),
        source_size: 372,
        pieces: vec![
            Piece::Copy { at: 0, length: 16 },
            Piece::ProRes(run.clone()),
        ],
    };
    let recipe = Recipe::Assembly(assembly.clone());
    let wire = hex::decode(format!(
        "444954535243500103{}0100767401000000000000020000000000100303110010e40208020201",
        "00".repeat(32)
    ))
    .unwrap();
    assert_eq!(recipe.encode().unwrap(), wire);
    assert_eq!(Recipe::decode(&wire).unwrap(), recipe);
    for i in 0..wire.len() {
        assert!(Recipe::decode(&wire[..i]).is_err())
    }
    for (at, value) in [(7, 2), (59, 4), (60, 4), (61, 0), (63, 17), (67, 3)] {
        let mut bad = wire.clone();
        bad[at] = value;
        assert!(Recipe::decode(&bad).is_err(), "accepted {at}");
    }
    let mut nonminimal = wire.clone();
    nonminimal.splice(63..64, [144, 0]);
    assert!(Recipe::decode(&nonminimal).is_err());
    assembly.pieces.push(Piece::ProRes(run));
    assert!(assembly.output_size().is_err());
}

#[test]
fn warm_parser_checks_every_nonprefix_bit_and_rejects_width_or_range_changes() {
    use dits_core::prores::Processor;
    let template = sample(&[-384, -405, -393], 4);
    let mut state = Processor::default();
    for i in 0..21 {
        let input = sample(&[-384 - i, -405 + i, -393 - i], 4);
        let actual = state.apply(&input, 68, Policy::Prefix).unwrap();
        let cold = adjust(&input, 68, Policy::Prefix).unwrap();
        assert_eq!(actual.data, cold.data);
        assert_eq!(actual.stats, cold.stats);
        if i > 0 {
            assert_eq!(
                actual.known_differences,
                Some(input.iter().zip(&cold.data).filter(|(a, b)| a != b).count() as u64)
            );
        }
    }
    assert_eq!(state.hits(), 20);
    for i in 0..template.len() {
        for bit in 0..8 {
            let mut cache = Processor::default();
            cache.apply(&template, 68, Policy::Prefix).unwrap();
            let mut input = template.clone();
            input[i] ^= 1 << bit;
            let actual = cache.apply(&input, 68, Policy::Prefix);
            let expected = adjust(&input, 68, Policy::Prefix);
            assert_eq!(actual.is_ok(), expected.is_ok());
            if let Ok(output) = actual {
                let cold = expected.unwrap();
                assert_eq!(output.data, cold.data);
                assert_eq!(output.stats, cold.stats);
            }
        }
    }
    for (v, q, p) in [
        (-300, 68, Policy::Prefix),
        (-412, 68, Policy::Frame),
        (-404, 68, Policy::Nearest),
        (-241, 17, Policy::Prefix),
        (-303, -77, Policy::Prefix),
    ] {
        let data = sample(&[v, -395, -422], 4);
        let cached = state.apply(&data, q, p).unwrap();
        let cold = adjust(&data, q, p).unwrap();
        assert_eq!(cached.data, cold.data);
        assert_eq!(cached.stats, cold.stats);
    }
}
