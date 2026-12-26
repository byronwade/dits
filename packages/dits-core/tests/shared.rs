//! The 1-frame template is just a moov payload, no footage. Generated
//! with prepare-hevc on FFmpeg testsrc2 at 128×96 24 fps, FFmpeg 9.
use dits_core::quantize::{shared, VideoTrack};

fn template() -> Vec<u8> {
    hex::decode(
        include_str!("shared-template.hex")
            .lines()
            .collect::<String>(),
    )
    .unwrap()
}

#[test]
fn distinct_sources_use_the_same_bank_past_four_gib() {
    for count in [1, 2, 11, 12, 13, 24, 101, 8001] {
        for intra in [true, false] {
            let src: Vec<_> = (0..count).map(|i| 1_900_000 + i * 303).collect();
            let len: u64 = src.iter().map(|&x| u64::from(x)).sum();
            let display = 353;
            let at = 44;
            let n = if intra { 1 } else { count.min(12) };
            let movie = shared::movie(&template(), at, &src, display, intra, 1).unwrap();
            let payload = len + u64::from(n * display);
            let result = VideoTrack::prepared_hevc(&movie[8..], at, payload).unwrap();
            assert!(VideoTrack::parse(&movie[8..], at, payload).is_err());
            let bank = result.shared.unwrap();
            assert_eq!(
                (bank.count(), bank.at, bank.frames, bank.width),
                (n, at + len, count, display)
            );
            assert_eq!(bank.uses(n), 0);
            assert_eq!((0..n).map(|i| bank.uses(i)).sum::<u32>(), count);
            assert_eq!(result.sizes.len(), 2 * src.len());
            assert_eq!(result.chunks, 2 * src.len());
            assert!(result.resize(64, false, &result.sizes).is_err());
            for (i, pair) in result.sizes.chunks_exact(2).enumerate() {
                assert_eq!(pair, [src[i], display]);
            }
            assert!(VideoTrack::prepared_hevc(&movie[8..], at, payload + 1).is_err());
            assert!(VideoTrack::prepared_hevc(&movie[8..], at + 1, payload).is_err());
        }
    }
}

#[test]
fn validate_every_pointer_length_and_sync_entry() {
    let src = vec![1_295_013; 36];
    for intra in [false, true] {
        let movie = shared::movie(&template(), 44, &src, 33, intra, 1).unwrap();
        let data = &movie[8..];
        let payload = 36 * 1_295_013 + 33 * if intra { 1 } else { 12 };
        for tag in [b"co64", b"stss", b"stsz", b"stsc"] {
            let pos = data.windows(4).position(|w| w == tag).unwrap();
            let size = u32::from_be_bytes(data[pos - 4..pos].try_into().unwrap()) as usize;
            for i in pos + 4..pos + size - 4 {
                let mut bad = data.to_vec();
                bad[i] ^= 1;
                assert!(
                    VideoTrack::prepared_hevc(&bad, 44, payload).is_err(),
                    "accepted {tag:?} byte {i}"
                );
            }
        }
    }
}

#[test]
fn reject_truncated_templates_and_bad_ranges() {
    let data = template();
    for i in 0..data.len() {
        if shared::movie(&data[..i], 44, &[120], 33, false, 1).is_ok() {
            // Optional trailing udta can be omitted exactly at its boundary.
            assert_eq!(data.get(i + 4..i + 8), Some(b"udta".as_slice()));
        }
    }
    for tick in [0, 2, 1002, u32::MAX] {
        assert!(shared::movie(&data, 44, &[120], 33, true, tick).is_err())
    }
    assert!(shared::movie(&data, u64::MAX - 1, &[120], 33, true, 1).is_err());
    assert!(shared::movie(&data, 44, &[], 33, true, 1).is_err());
    assert!(shared::movie(&data, 44, &[13], 33, true, 1).is_err());
}
