use std::fs;

use super::support::Project;

#[test]
fn grep_includes_staged_additions_scopes_paths_and_skips_raw_and_overlong_lines() {
    let mut p = Project::new();
    p.commit_file("out.txt", "needle\n", "outside folder");
    p.commit_file("notes/old.txt", "no\n", "tracked");
    p.write("notes/old.txt", b"nEedle\r\nneedle\n");
    p.write("notes/new.txt", b"found a needle\n");
    p.write("notes/unstaged.txt", b"needle\n");
    p.write("notes/camera.raw", b"needle\n\0");
    p.write("notes/huge.txt", b"tiny");
    p.ok(&["add", "notes/new.txt", "notes/camera.raw", "notes/huge.txt"]);
    p.write("notes/huge.txt", [b"needle\n".as_slice(), &vec![b'A'; (8 << 20) + 1]].concat());
    fs::OpenOptions::new()
        .write(true)
        .open(p.path("notes/camera.raw"))
        .unwrap()
        .set_len(1_000_000_000_000)
        .unwrap();
    p.enter("notes");
    let found = p.ok(&["grep", "-i", "-n", "needle"]);
    assert_eq!(found, "new.txt:1:found a needle\nold.txt:1:nEedle\nold.txt:2:needle\n");
    assert_eq!(p.ok(&["grep", "-c", "-i", "needle", "old.txt"]), "old.txt:2\n");
    assert_eq!(p.ok(&["grep", "-l", "needle", "../out.txt"]), "../out.txt\n");
    p.fails(&["grep", "needle", "../../"]);
}

#[cfg(unix)]
#[test]
fn grep_does_not_read_linked_masters_or_cross_a_linked_parent() {
    use std::os::unix::fs::symlink;
    let p = Project::new();
    p.commit_file("local.txt", "base", "one");
    p.commit_file("sub/inside.txt", "base", "two");
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("inside.txt"), b"hidden needle").unwrap();
    fs::remove_file(p.path("local.txt")).unwrap();
    fs::rename(p.path("sub"), p.path("moved")).unwrap();
    symlink(tmp.path().join("inside.txt"), p.path("local.txt")).unwrap();
    symlink(tmp.path(), p.path("sub")).unwrap();
    assert!(!p.ok(&["grep", "needle"]).contains("hidden needle"));
}

#[test]
fn text_blame_tracks_equal_lines_across_insertions_and_unrelated_commits() {
    let mut p = Project::new();
    p.commit_file("story/sub.txt", "opening\nline two\ncredits\n", "first");
    let first = p.hash("HEAD");
    p.commit_file("story/sub.txt", "title\nopening\nadjusted\ncredits\n", "second");
    let second = p.hash("HEAD");
    p.commit_file("film.txt", "unrelated", "last");
    p.enter("story");
    let text = p.ok(&["blame", "sub.txt"]);
    for (i, id) in [&second, &first, &second, &first].iter().enumerate() {
        assert!(text.lines().nth(i).unwrap().contains(&id[..8]), "{text}");
    }
    assert_eq!(p.ok(&["blame", "sub.txt", "-L", "2,3"]).lines().count(), 2);
    for range in ["0", "4,2", "5,", ",", "one", "999999999"] {
        p.fails(&["blame", "sub.txt", "-L", range]);
    }
}

#[test]
fn blame_samples_logical_positions_across_edited_revisions() {
    let mut p = Project::new();
    p.write("assets/camera.raw", vec![24; 1_000_000]);
    p.ok(&["add", "assets/camera.raw"]);
    p.ok(&["commit", "-m", "first"]);
    let first = p.hash("HEAD");
    p.ok(&[
        "edit",
        "assets/camera.raw",
        "-b",
        "grade",
        "--brightness",
        "8",
        "--layout",
        "gray8",
        "--within",
        "7777:23",
    ]);
    let second = p.hash("grade");
    p.write("new", b"\x07\x05");
    p.ok(&[
        "edit",
        "assets/camera.raw",
        "--from",
        "grade",
        "-b",
        "finish",
        "--at",
        "7798",
        "--remove",
        "2",
        "--insert",
        "new",
    ]);
    let third = p.hash("finish");
    p.enter("assets");
    let text = p.ok(&["blame", "camera.raw", "-s", "finish", "--bytes", "7770:32"]);
    for (i, (start, n, hash)) in
        [(7770, 7, &first), (7777, 21, &second), (7798, 2, &third), (7800, 2, &first)]
            .iter()
            .enumerate()
    {
        let row = text
            .lines()
            .nth(i + 1)
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>();
        assert_eq!(&row[..3], &[&start.to_string(), &n.to_string(), &hash[..8]], "{text}");
    }
    for invalid in ["0:0", "0:1000001", "1000000:1", "1,2", "18446744073709551615:2"] {
        p.fails(&["blame", "camera.raw", "--bytes", invalid]);
    }
}
