use std::fs;

use dits::store::Repository;

use super::support::Project;

#[test]
fn payload_counts_include_input_dependencies_and_text_once_across_files() {
    let mut p = Project::new();
    let text = "this is a note\n";
    let data = vec![29; 100000];
    p.write("camera/file.raw", &data);
    p.write("backup.raw", &data);
    p.write("notes.txt", text);
    p.write("notes2.txt", text);
    p.ok(&["add", "."]);
    p.ok(&["commit", "-m", "before"]);
    p.ok(&["edit", "camera/file.raw", "--brightness", "1", "--layout", "gray8", "-b", "light"]);
    p.ok(&[
        "edit",
        "camera/file.raw",
        "--from",
        "light",
        "--brightness",
        "2",
        "--layout",
        "gray8",
        "-b",
        "verylight",
    ]);
    let repo = Repository::open_read_only(&p.path(".")).unwrap();
    let main = repo.find_revision("main").unwrap();
    let light = repo.find_revision("light").unwrap();
    let changed = repo.find_revision("verylight").unwrap();
    let n = repo
        .manifest_of(&light)
        .unwrap()
        .get("camera/file.raw")
        .unwrap()
        .chunks[0]
        .size;
    let full = repo.compute_repo_dedup_stats(&changed).unwrap();
    assert_eq!(full.logical_size, 200000 + 2 * text.len() as u64);
    assert_eq!(full.physical_size, 100000 + 2 * n + text.len() as u64);
    assert_eq!(full.payload_objects, 4);
    let file = repo
        .compute_file_dedup_stats(&changed, "camera/file.raw")
        .unwrap();
    assert_eq!(file.payload_bytes, 100000 + 2 * n);
    assert_eq!(file.estimated_unique_bytes, 2 * n);
    assert_eq!(file.shared_chunk_count, 1);
    assert_eq!(repo.payload_difference(&main, &changed, None).unwrap(), 2 * n);
    assert_eq!(repo.payload_difference(&changed, &main, None).unwrap(), 0);
    p.enter("camera");
    let output = p.ok(&["inspect-file", "file.raw", "-s", "verylight", "--compare", "light"]);
    assert!(output.contains(&format!("{n} bytes")), "{output}");
    let output = p.ok(&["repo-stats", "-s", "verylight", "--compare", "main", "-v"]);
    assert!(output.contains(&format!("{} bytes", 2 * n)), "{output}");
    let hash = repo
        .manifest_of(&main)
        .unwrap()
        .get("backup.raw")
        .unwrap()
        .chunks[0]
        .hash
        .to_hex();
    fs::remove_file(p.path(&format!(".dits/objects/chunks/{}/{}", &hash[..2], &hash[2..])))
        .unwrap();
    p.fails(&["repo-stats", "-s", "verylight"]);
}

#[test]
fn mp4_tracks_separate_blob_sizes_and_large_unicode_paths_are_printable() {
    fn atom(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
        [((body.len() + 8) as u32).to_be_bytes().as_slice(), tag, body].concat()
    }
    let p = Project::new();
    let name = format!("{}.mp4", "🚲".repeat(44));
    let file = [
        atom(b"ftyp", b"isom\0\0\0\0isom"),
        atom(b"moov", b""),
        atom(b"free", &[88; 92]),
        atom(b"mdat", &[7; 50000]),
    ]
    .concat();
    p.write(&name, &file);
    p.ok(&["add", &name]);
    p.ok(&["commit", "-m", "clip"]);
    let output = p.ok(&["repo-stats", "-v"]);
    assert!(output.contains("🚲"));
    let repo = Repository::open_read_only(&p.path(".")).unwrap();
    let stats = repo
        .compute_file_dedup_stats(&repo.head().unwrap().unwrap(), &name)
        .unwrap();
    assert!(stats.is_mp4);
    assert_eq!(stats.payload_objects, 4);
    // The mdat header is reconstructed from the length and atom order.
    assert_eq!(stats.payload_bytes, file.len() as u64 - 8);
}
