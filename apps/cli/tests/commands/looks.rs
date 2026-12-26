use std::{fs, process::Command};

use dits::core::Hasher;
use dits_core::look::Look;

use super::support::Project;

#[test]
fn record_compose_and_render_without_materializing_the_branch() {
    let p = Project::new();
    let mut source = Vec::new();
    for _ in 0..1025 {
        source.extend((0u8..=255).flat_map(|x| [x, x, 255 - x, 101]));
    }
    p.write("shot.rgba", &source);
    p.ok(&["add", "shot.rgba"]);
    p.ok(&["commit", "-m", "master"]);
    let hash = Hasher::hash(&source);
    let index = fs::read(p.path(".dits/index")).unwrap();
    let head = p.head();
    let msg = p.ok(&["look", "shot.rgba", "-b", "light", "--brightness", "23"]);
    assert!(msg.contains(&hash.to_string()));
    assert!(!p.exists("shot.rgba.dits.cube"));
    p.ok(&[
        "look",
        "shot.rgba",
        "--from",
        "light",
        "-b",
        "adjusted",
        "--compose",
        "--brightness",
        "-7",
    ]);
    p.ok(&["cat", "shot.rgba.dits.cube", "-s", "adjusted", "-o", "grade.cube"]);
    let table =
        Look::parse(&fs::read(p.path("grade.cube")).unwrap(), hash, source.len() as u64).unwrap();
    let expected: Vec<u8> = source
        .iter()
        .enumerate()
        .map(|(i, &x)| {
            if i % 4 == 3 {
                x
            } else {
                x.saturating_add(23).saturating_sub(7)
            }
        })
        .collect();
    assert_eq!(
        table,
        Look::adjust(23, 1000)
            .unwrap()
            .then(&Look::adjust(-7, 1000).unwrap())
    );
    p.ok(&["render", "shot.rgba", "-s", "adjusted", "--input", "rgba", "-o", "rendered"]);
    assert!(fs::read(p.path("rendered")).unwrap() == expected);
    p.ok(&[
        "render",
        "shot.rgba",
        "-s",
        "adjusted",
        "--input",
        "rgba",
        "--offset",
        "8",
        "--length",
        "36",
        "-o",
        "pixels",
    ]);
    assert_eq!(fs::read(p.path("pixels")).unwrap(), expected[8..44]);
    p.fails(&[
        "render",
        "shot.rgba",
        "-s",
        "adjusted",
        "--input",
        "rgba",
        "--offset",
        "2",
        "-o",
        "bad",
    ]);
    p.fails(&["render", "shot.rgba", "-s", "adjusted", "--input", "rgba", "-o", "shot.rgba"]);
    p.fails(&["render", "shot.rgba", "-s", "adjusted", "--input", "rgba", "-o", ".dits/private"]);
    p.fails(&["render", "shot.rgba", "-s", "adjusted", "--input", "decode", "-o", "bad"]);
    assert!(!p.exists("bad") && !p.exists(".dits/private"));
    assert!(fs::read(p.path("shot.rgba")).unwrap() == source);
    assert_eq!(fs::read(p.path(".dits/index")).unwrap(), index);
    assert_eq!(p.head(), head);
}

#[test]
fn no_sidecar_overwrites_and_no_unbound_grades() {
    let p = Project::new();
    p.commit_file("a.rgb", "abcdefghijKL", "one");
    p.fails(&["look", "a.rgb", "-b", "bad", "--compose", "--brightness", "4"]);
    p.fails(&["look", "a.rgb", "-b", "bad", "--brightness", "256"]);
    p.fails(&["look", "a.rgb", "-b", "bad", "--contrast", "8001"]);
    p.fails(&["look", "a.rgb", "-b", "bad", "--curves", "a.rgb"]);
    p.fails(&["look", "a.rgb", "-b", "bad"]);
    p.ok(&["look", "a.rgb", "-b", "cooler", "--brightness", "-7"]);
    p.ok(&["checkout", "cooler"]);
    p.commit_file("a.rgb", "changed bytes!!", "changed");
    p.fails(&["render", "a.rgb", "--input", "rgb24", "-o", "wrong"]);
    p.fails(&["look", "a.rgb", "--brightness", "2", "-b", "new"]);
    p.commit_file("a.rgb.dits.cube", "custom file", "unrelated");
    p.fails(&["look", "a.rgb", "--brightness", "3", "-b", "new"]);
    assert!(!p.exists("wrong"));
    assert!(!p.exists(".dits/refs/heads/new"));
    assert_eq!(p.read("a.rgb.dits.cube"), "custom file");
}

#[test]
fn decode_a_recorded_ppm_over_loopback_and_keep_the_original() {
    if !Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|r| r.status.success())
    {
        eprintln!("skipping local FFmpeg integration, decoder unavailable");
        return;
    }
    let p = Project::new();
    let mut raw = b"P6\n16 16\n255\n".to_vec();
    let pixels: Vec<u8> = (0u8..=255).flat_map(|x| [x, 255 - x, x]).collect();
    raw.extend(&pixels);
    p.write("test.ppm", &raw);
    p.ok(&["add", "test.ppm"]);
    p.ok(&["commit", "-m", "photo"]);
    p.ok(&["look", "test.ppm", "--brightness", "5", "-b", "warm"]);
    p.write("test.ppm", b"unsaved work");
    p.ok(&["render", "test.ppm", "--input", "decode", "-s", "warm", "-o", "out.rgb"]);
    assert_eq!(p.read("test.ppm"), "unsaved work");
    let expected: Vec<u8> = pixels.into_iter().map(|x| x.saturating_add(5)).collect();
    assert_eq!(fs::read(p.path("out.rgb")).unwrap(), expected);
}

#[test]
fn receipts_publish_only_complete_matching_exports_and_detect_changes() {
    if !Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|r| r.status.success())
    {
        eprintln!("skipping local FFmpeg integration, encoder unavailable");
        return;
    }
    let p = Project::new();
    let mut ppm = b"P6\n64 64\n255\n".to_vec();
    ppm.extend((0..64 * 64 * 3).map(|i| ((i * 119 + i / 3) % 256) as u8));
    p.write("media.ppm", &ppm);
    p.ok(&["add", "media.ppm"]);
    p.ok(&["commit", "-m", "master"]);
    p.ok(&["look", "media.ppm", "--brightness", "9", "-b", "light"]);
    p.fails(&["derive", "media.ppm", "--preset", "png", "-b", "bad"]);
    p.ok(&["derive", "media.ppm", "--from", "light", "--preset", "png", "-b", "export"]);
    p.ok(&["cat", "media.ppm.dits.export", "-s", "export", "-o", "receipt"]);
    let body = fs::read(p.path("receipt")).unwrap();
    assert_eq!(body.len(), 157);
    p.ok(&["reproduce", "media.ppm", "-s", "export", "-o", "picture.png"]);
    let mut picture = fs::read(p.path("picture.png")).unwrap();
    assert!(picture.starts_with(b"\x89PNG"));
    let generated = dits_core::delivery::Receipt::decode(&body).unwrap();
    assert_eq!(generated.target, Hasher::hash(&picture));
    assert_eq!(generated.predicted, generated.target);
    p.fails(&["reproduce", "media.ppm", "-s", "export", "-o", "media.ppm"]);
    p.fails(&["reproduce", "media.ppm", "-s", "export", "-o", ".dits/picture"]);
    p.ok(&["look", "media.ppm", "--from", "export", "-b", "stale", "--brightness", "10"]);
    p.fails(&["reproduce", "media.ppm", "-s", "stale", "-o", "wrong.png"]);
    assert!(!p.exists("wrong.png"));
    p.write("bad.bin", vec![12; picture.len()]);
    p.fails(&[
        "derive",
        "media.ppm",
        "--from",
        "light",
        "--preset",
        "png",
        "-b",
        "bad",
        "--match",
        "bad.bin",
    ]);
    p.fails(&[
        "derive",
        "media.ppm",
        "--from",
        "light",
        "--preset",
        "png",
        "-b",
        "bad",
        "--match",
        "receipt",
    ]);
    assert!(!p.exists(".dits/refs/heads/bad"));
    // An opaque one-byte exception. The match contract is byte identity,
    // not validation of the external file as a PNG.
    picture[12] ^= 1;
    p.write("compare.bin", &picture);
    p.ok(&[
        "derive",
        "media.ppm",
        "--from",
        "light",
        "--preset",
        "png",
        "-b",
        "exact",
        "--match",
        "compare.bin",
    ]);
    p.ok(&["reproduce", "media.ppm", "-s", "exact", "-o", "copy.bin"]);
    assert_eq!(fs::read(p.path("copy.bin")).unwrap(), picture);
    assert_eq!(fs::read(p.path("media.ppm")).unwrap(), ppm);
    assert!(!p.exists("media.ppm.dits.export"));
    p.ok(&["checkout", "export"]);
    let mut invalid = body.clone();
    // A syntactically valid receipt with incorrect, identical target and
    // predictor IDs.
    invalid[89] ^= 1;
    invalid[121] ^= 1;
    p.write("media.ppm.dits.export", invalid);
    p.ok(&["add", "media.ppm.dits.export"]);
    p.ok(&["commit", "-m", "mismatch"]);
    p.fails(&["reproduce", "media.ppm", "-o", "rejected.png"]);
    assert!(!p.exists("rejected.png"));
}
