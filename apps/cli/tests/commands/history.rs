//! `log`, `show`, `diff`, and `reflog`.

use std::{
    io::{BufRead, BufReader},
    process::{Command, Stdio},
};

use crate::support::Project;

#[test]
fn log_follows_both_sides_of_a_merge() {
    let project = Project::new();
    project.commit_file("a.txt", "a\n", "base");
    project.ok(&["switch", "-c", "side"]);
    project.commit_file("b.txt", "b\n", "on side");
    project.ok(&["switch", "main"]);
    project.commit_file("c.txt", "c\n", "on main");
    project.ok(&["merge", "side"]);
    project.ok(&["tag", "v1", "HEAD^2"]);

    let log = project.ok(&["log", "--oneline", "--graph"]);
    for message in ["base", "on side", "on main", "Merge branch 'side'"] {
        assert_eq!(log.matches(message).count(), 1, "{log}");
    }
    assert!(log.contains("|\\") && log.contains("|/"), "{log}");
    assert!(log.contains("HEAD -> main") && log.contains("tag: v1"), "{log}");

    let log = project.ok(&["log", "--oneline", "v1"]);
    assert!(log.contains("on side") && !log.contains("on main"), "{log}");
    let log = project.ok(&["log", "--oneline", "--", "c.txt"]);
    assert!(log.contains("on main") && !log.contains("base"), "{log}");
    assert!(!log.contains("on side"), "{log}");
}

#[test]
fn log_can_start_from_all_branches() {
    let project = Project::new();
    project.commit_file("a.txt", "a\n", "base");
    project.ok(&["switch", "-c", "side"]);
    project.commit_file("b.txt", "b\n", "only on side");
    project.ok(&["switch", "main"]);
    assert!(!project.ok(&["log"]).contains("only on side"));
    assert!(project.ok(&["log", "--all"]).contains("only on side"));
}

#[test]
fn a_reader_that_stops_early_is_not_an_error() {
    let project = Project::new();
    for number in 0..3 {
        project.commit_file("a.txt", &format!("{number}\n"), &"long message ".repeat(4000));
    }
    let mut log = Command::new(env!("CARGO_BIN_EXE_dits"))
        .arg("log")
        .current_dir(project.path(""))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(log.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert!(line.starts_with("commit"), "{line}");
    let output = log.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

#[test]
fn show_describes_each_kind_of_change() {
    let project = Project::new();
    project.write("kept.txt", "kept\n");
    project.write("old name.txt", "moved\n");
    project.commit_file("gone.txt", "gone\n", "first");
    project.ok(&["add", "."]);
    project.ok(&["commit", "-m", "second"]);
    std::fs::rename(project.path("old name.txt"), project.path("new name.txt")).unwrap();
    std::fs::remove_file(project.path("gone.txt")).unwrap();
    project.write("kept.txt", "changed\n");
    project.write("added.txt", "added\n");
    project.ok(&["add", "."]);
    project.ok(&["commit", "-m", "third"]);

    let shown = project.ok(&["show", "--name-status"]);
    for line in ["A\tadded.txt", "D\tgone.txt", "M\tkept.txt", "R\told name.txt\tnew name.txt"] {
        assert!(shown.contains(line), "{line} missing:\n{shown}");
    }
    assert!(project
        .ok(&["show", "--stat"])
        .contains("4 file(s) changed"));
    assert!(project.fails(&["show", "nowhere"]).contains("nowhere"));
}

#[test]
fn diff_compares_what_it_was_asked_to_compare() {
    let project = Project::new();
    project.commit_file("notes.txt", "one\ntwo\nthree\n", "first");
    project.write("notes.txt", "one\nTWO\nthree\n");
    project.ok(&["add", "notes.txt"]);
    project.write("notes.txt", "one\nTWO\nTHREE\n");

    let unstaged = project.ok(&["diff"]);
    assert!(unstaged.contains("+THREE") && !unstaged.contains("+TWO"), "{unstaged}");
    let staged = project.ok(&["diff", "--staged"]);
    assert!(staged.contains("+TWO") && !staged.contains("+THREE"), "{staged}");
    let both = project.ok(&["diff", "--commit", "HEAD"]);
    assert!(both.contains("+TWO") && both.contains("+THREE"), "{both}");
    project.ok(&["commit", "-m", "second"]);
    let between = project.ok(&["diff", "--commit", "HEAD~1..HEAD"]);
    assert!(between.contains("-two") && between.contains("+TWO"), "{between}");
    assert!(project.ok(&["diff", "--staged"]).contains("No changes"));
    project.fails(&["diff", "--commit", "nowhere"]);
}

#[test]
fn diff_shows_text_in_other_encodings() {
    let project = Project::new();
    project.write("credits.txt", b"Regie: M\xfcller\nTon: Meier\n");
    project.ok(&["add", "."]);
    project.ok(&["commit", "-m", "first"]);
    project.write("credits.txt", b"Regie: M\xfcller\nTon: Schmidt\n");
    let diff = project.ok(&["diff"]);
    assert!(diff.contains("-Ton: Meier") && diff.contains("+Ton: Schmidt"), "{diff}");
}

#[test]
fn diff_does_not_print_media() {
    let project = Project::new();
    let frame = |seed: u32| -> Vec<u8> {
        (0..200_000u32)
            .flat_map(|index| (index ^ seed).wrapping_mul(2_654_435_761).to_le_bytes())
            .collect()
    };
    project.write("clip.bin", frame(1));
    project.ok(&["add", "."]);
    project.ok(&["commit", "-m", "first"]);
    project.write("clip.bin", frame(2));
    let diff = project.ok(&["diff"]);
    assert!(diff.contains("Binary content differs"), "{diff}");
    assert!(diff.len() < 1000);
}

#[test]
fn the_reflog_remembers_every_move() {
    let project = Project::new();
    project.commit_file("a.txt", "1\n", "first");
    project.commit_file("a.txt", "2\n", "second");
    let second = project.hash("HEAD");
    project.ok(&["reset", "--hard", "HEAD~1"]);
    let log = project.ok(&["reflog"]);
    assert!(log.contains("reset: moving to HEAD~1"), "{log}");
    project.ok(&["reset", "--hard", "HEAD@{1}"]);
    assert_eq!(project.hash("main"), second);
    assert!(project.ok(&["reflog", "main"]).contains("main@{0}"));
    assert!(project.ok(&["reflog", "refs/heads/main"]).contains("reset"));
}
