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
            for (i, pair) in result.sizes.as_chunks::<2>().0.iter().enumerate() {
                assert_eq!(*pair, [src[i], display]);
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

#[test]
fn sequential_projection_reads_each_source_byte_once_even_at_packet_boundaries() {
    use dits_core::quantize::playback::Playback;
    let source: Vec<_> = (0..37).map(|i| 14 + (i * 27) % 113).collect();
    let data: Vec<_> = source
        .iter()
        .enumerate()
        .flat_map(|(i, &n)| vec![i as u8; n as usize])
        .collect();
    for intra in [true, false] {
        let width = 51usize;
        let slots = if intra { 1 } else { 12 };
        let display: Vec<u8> = (0..slots * width).map(|i| (i * 53) as u8).collect();
        let at = 10_000_000_000u64;
        let length = (data.len() + display.len()) as u64;
        let moov = shared::movie(&template(), at, &source, width as u32, intra, 1).unwrap();
        let play = Playback::new(&moov[8..], at, length, &display).unwrap();
        assert!(Playback::new(&moov[8..], at, length, &display[1..]).is_err());
        let mut expected = Vec::new();
        for (i, &n) in source.iter().enumerate() {
            expected.extend(vec![i as u8; n as usize]);
            let phase = i % slots;
            expected.extend(&display[phase * width..(phase + 1) * width]);
        }
        let mut complete = vec![0; play.size() as usize];
        play.fill(0, &data, &mut complete).unwrap();
        let start = complete.len() - expected.len();
        assert_eq!(&complete[start..], expected);
        assert_eq!(&complete[4..8], b"ftyp");
        assert_eq!(&complete[32..36], b"moov");
        assert_eq!(&complete[start - 12..start - 8], b"mdat");
        assert_eq!(
            u64::from_be_bytes(complete[start - 8..start].try_into().unwrap()),
            expected.len() as u64 + 16
        );
        let track = VideoTrack::prepared_hevc(
            &complete[36..start - 16],
            start as u64,
            expected.len() as u64,
        )
        .unwrap();
        assert!(track.shared.is_none());
        assert_eq!(track.sizes.len(), 2 * source.len());
        for step in [1, 2, 7, 33, 51, 100, 270, 1024, 16000] {
            let mut offset = 0;
            let mut cursor = at;
            for window in complete.chunks(step) {
                let span = play.input(offset, window.len()).unwrap();
                assert_eq!(cursor, span.start);
                let bytes = &data[(span.start - at) as usize..(span.end - at) as usize];
                let mut out = vec![0; window.len()];
                play.fill(offset, bytes, &mut out).unwrap();
                assert_eq!(window, out);
                offset += window.len() as u64;
                cursor = span.end;
            }
            assert_eq!(cursor, at + data.len() as u64);
            assert_eq!(offset, play.size());
        }
        assert!(play.input(u64::MAX, 2).is_err());
        assert!(play.input(play.size(), 1).is_err());
        assert!(play.fill(0, &data, &mut [0]).is_err());
        play.fill(play.size(), &[], &mut []).unwrap();
    }
}
