//! Exercise the optional encoder end to end. Decoder-free format
//! conformance vectors also run on machines with no media tools.
use std::{fs, path::Path, process::Command as Process};

use assert_cmd::Command;
use dits::store::Repository;
use serde_json::Value;

fn prepare(root: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("dits")
        .unwrap()
        .current_dir(root)
        .arg("prepare-hevc")
        .args(args)
        .assert()
}

#[test]
fn never_clobber_a_file_or_create_inside_repository_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    Repository::init(root).unwrap();
    fs::write(root.join("master.mp4"), b"original").unwrap();
    fs::write(root.join("other.mp4"), b"another original").unwrap();
    for path in ["master.mp4", "other.mp4", ".dits/bad.mp4", "other.wav"] {
        prepare(root, &["master.mp4", "-o", path]).failure();
    }
    assert_eq!(fs::read(root.join("master.mp4")).unwrap(), b"original");
    assert_eq!(fs::read(root.join("other.mp4")).unwrap(), b"another original");
    assert!(!root.join(".dits/bad.mp4").exists());
    assert!(!root.join("other.wav").exists());
}

fn has_encoder() -> bool {
    Process::new("ffprobe")
        .arg("-version")
        .output()
        .is_ok_and(|s| s.status.success())
        && Process::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .output()
            .is_ok_and(|s| {
                s.status.success() && String::from_utf8_lossy(&s.stdout).contains("libx265")
            })
}

fn decode(root: &Path, name: &str) -> Vec<u8> {
    let result = Process::new("ffmpeg")
        .current_dir(root)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-threads",
            "1",
            "-i",
            name,
            "-fps_mode",
            "passthrough",
            "-threads",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    result.stdout
}

#[test]
fn exact_source_and_saturated_display_after_two_gops() {
    if !has_encoder() {
        eprintln!("optional test requires ffprobe and FFmpeg with libx265");
        return;
    }
    for depth in [8, 10] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let repo = Repository::init(root).unwrap();
        let chroma = if depth == 8 { "420jpeg" } else { "420p10" };
        let mut input = format!("YUV4MPEG2 W160 H96 F30000:1001 Ip A1:1 C{chroma}\n").into_bytes();
        let mut flat = Vec::new();
        let mut shifted = Vec::new();
        let mut colored = Vec::new();
        let max = (1u16 << depth) - 1;
        for frame in 0..25 {
            input.extend(b"FRAME\n");
            let start = flat.len();
            for i in 0..160 * 96 * 3 / 2 {
                let value = (i * 29 + (i / 160) * 101 + frame * 23) as u16 & max;
                let expected = if i < 160 * 96 {
                    value.saturating_sub(13 << (depth - 8))
                } else {
                    value
                };
                let (gain, pivot) = if i < 160 * 96 {
                    (160_i32, -32)
                } else {
                    (96, 32)
                };
                let color = (((i32::from(value) * gain + 64) / 128) + (pivot << (depth - 8)))
                    .clamp(0, i32::from(max)) as u16;
                if depth == 8 {
                    colored.push(color as u8);
                    flat.push(value as u8);
                    shifted.push(expected as u8);
                } else {
                    flat.extend(value.to_le_bytes());
                    shifted.extend(expected.to_le_bytes());
                    colored.extend(color.to_le_bytes());
                }
            }
            input.extend_from_slice(&flat[start..]);
        }
        fs::write(root.join("plain.y4m"), &input).unwrap();
        let response = prepare(root, &["plain.y4m", "--output", "cut.mp4", "--json"]).success();
        let report: Value = serde_json::from_slice(&response.get_output().stdout).unwrap();
        assert_eq!(report["frames"], 25);
        assert_eq!(report["plan"]["depth"], depth);
        assert_eq!(report["plan"]["fps_num"], 30000);
        assert_eq!(report["plan"]["fps_den"], 1001);
        assert_eq!(report["plan"]["omitted_streams"], 0);
        assert_eq!(fs::read(root.join("plain.y4m")).unwrap(), input);
        assert_eq!(decode(root, "cut.mp4").as_slice(), flat.as_slice());
        repo.add("cut.mp4").unwrap();
        repo.commit("initial").unwrap();
        let response = Command::cargo_bin("dits")
            .unwrap()
            .current_dir(root)
            .args(["relight", "cut.mp4", "-b", "dark", "--offset", "-13", "--json"])
            .assert()
            .success();
        let report: Value = serde_json::from_slice(&response.get_output().stdout).unwrap();
        assert_eq!(report["transquant_bypass"], true);
        assert_eq!(report["changed_positions"], 50);
        let entry = repo
            .manifest_of(&repo.find_revision("dark").unwrap())
            .unwrap()
            .remove("cut.mp4")
            .unwrap();
        let movie = repo.reconstruct_entry_bytes(&entry).unwrap();
        let original = fs::read(root.join("cut.mp4")).unwrap();
        assert_eq!(movie.len(), original.len());
        assert_eq!(movie.iter().zip(original).filter(|&(a, b)| *a != b).count(), 50);
        fs::write(root.join("display.mp4"), movie).unwrap();
        let actual = decode(root, "display.mp4");
        assert_eq!(actual.len(), shifted.len());
        assert_eq!(actual.iter().zip(shifted).position(|(a, b)| *a != b), None);
        let options = ["--contrast", "1.25", "--saturation", "3/4"];
        let run = |name: &str| {
            Command::cargo_bin("dits")
                .unwrap()
                .current_dir(root)
                .args(["relight", name, "-b", "grade", "--json"])
                .args(options)
                .assert()
        };
        run("cut.mp4").failure();
        prepare(root, &["plain.y4m", "--output", "color.mp4", "--color", "--json"]).success();
        assert_eq!(decode(root, "color.mp4").as_slice(), flat.as_slice());
        repo.add("color.mp4").unwrap();
        repo.commit("color").unwrap();
        let response = run("color.mp4").success();
        let data: Value = serde_json::from_slice(&response.get_output().stdout).unwrap();
        assert_eq!(data["color"], true);
        assert_eq!(data["gains_128"], serde_json::json!([160, 96, 96]));
        assert_eq!(data["offsets_8"], serde_json::json!([-32, 32, 32]));
        let entry = repo
            .manifest_of(&repo.find_revision("grade").unwrap())
            .unwrap()
            .remove("color.mp4")
            .unwrap();
        fs::write(root.join("display.mp4"), repo.reconstruct_entry_bytes(&entry).unwrap()).unwrap();
        let actual = decode(root, "display.mp4");
        assert_eq!(actual.len(), colored.len());
        assert_eq!(actual.iter().zip(colored).position(|(a, b)| *a != b), None);
    }
}

#[test]
fn shared_display_has_constant_edit_size_and_refuses_keyframes() {
    if !has_encoder() {
        eprintln!("optional test requires ffprobe and FFmpeg with libx265");
        return;
    }
    for (depth, frames, intra, color) in [
        (8, 1, false, false),
        (8, 31, false, false),
        (8, 101, true, false),
        (10, 25, true, false),
        (10, 25, true, true),
        (8, 26, false, true),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let repo = Repository::init(root).unwrap();
        let fmt = if depth == 8 { "420jpeg" } else { "420p10" };
        let mut source = format!("YUV4MPEG2 W160 H96 F30000:1001 Ip A1:1 C{fmt}\n").into_bytes();
        let max = (1u32 << depth) - 1;
        let mut raw = Vec::new();
        let mut shifted = Vec::new();
        for frame in 0..frames {
            source.extend(b"FRAME\n");
            let start = raw.len();
            for i in 0..160 * 96 * 3 / 2 {
                let n = (i * 11 + i / 59 + frame * 31) & max;
                let y = if i >= 160 * 96 {
                    n
                } else {
                    (n + (17 << (depth - 8))).min(max)
                };
                if depth == 8 {
                    raw.push(n as u8);
                    shifted.push(y as u8);
                } else {
                    raw.extend((n as u16).to_le_bytes());
                    shifted.extend((y as u16).to_le_bytes());
                }
            }
            source.extend(&raw[start..]);
        }
        fs::write(root.join("plain.y4m"), &source).unwrap();
        let mut args = vec!["plain.y4m", "--shared", "-o", "cut.mp4", "--json"];
        if intra {
            args.push("--intra");
        }
        if color {
            args.push("--color");
        }
        let response = prepare(root, &args).success();
        let report: Value = serde_json::from_slice(&response.get_output().stdout).unwrap();
        assert_eq!(report["plan"]["intra"], intra);
        assert_eq!(report["frames"], frames);
        assert_eq!(report["plan"]["shared"], true);
        assert!(decode(root, "cut.mp4") == raw);
        let original = fs::read(root.join("cut.mp4")).unwrap();
        repo.add("cut.mp4").unwrap();
        repo.commit("source").unwrap();
        let run = |args: &[&str]| {
            Command::cargo_bin("dits")
                .unwrap()
                .current_dir(root)
                .args(["relight", "cut.mp4", "--json"])
                .args(args)
                .assert()
        };
        run(&["--key", "0:17", "--key", "1:0", "-b", "bad"]).failure();
        assert!(repo.find_revision("bad").is_err());
        run(&["--build-index"]).success();
        let result = run(&["--offset", "17", "--indexed", "-b", "rise"]).success();
        let report: Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
        let slots = if intra { 1 } else { frames.min(12) };
        assert_eq!(report["changed_frames"], frames);
        assert_eq!(report["shared_slots"], slots);
        if !color {
            assert_eq!(report["changed_positions"], slots * 3);
        }
        let entry = repo
            .manifest_of(&repo.find_revision("rise").unwrap())
            .unwrap()
            .remove("cut.mp4")
            .unwrap();
        let output = repo.reconstruct_entry_bytes(&entry).unwrap();
        assert_eq!(output.len(), original.len());
        assert_eq!(
            report["changed_positions"],
            original.iter().zip(&output).filter(|(a, b)| a != b).count()
        );
        fs::write(root.join("up.mp4"), &output).unwrap();
        assert!(decode(root, "up.mp4") == shifted);
        run(&["--from", "rise", "--offset", "0", "-b", "neutral"]).success();
        let back = repo
            .manifest_of(&repo.find_revision("neutral").unwrap())
            .unwrap()
            .remove("cut.mp4")
            .unwrap();
        assert!(repo.reconstruct_entry_bytes(&back).unwrap() == original);
        assert!(fs::read(root.join("cut.mp4")).unwrap() == original);
        assert!(fs::read(root.join("plain.y4m")).unwrap() == source);
    }
}
