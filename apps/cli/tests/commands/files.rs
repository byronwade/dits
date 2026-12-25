//! `add`, `commit`, `restore`, `stash`, and `status`.

use crate::support::Project;

#[test]
fn paths_are_relative_to_the_current_folder() {
    let mut project = Project::new();
    project.write("top.txt", "top\n");
    project.write("scenes/one/a.txt", "a\n");
    project.write("scenes/two/b.txt", "b\n");
    project.enter("scenes/one");

    project.ok(&["add", "a.txt", "../two"]);
    let status = project.ok(&["status"]);
    assert!(status.contains("new file: a.txt"), "{status}");
    assert!(status.contains("new file: ../two/b.txt"), "{status}");
    assert!(status.contains("../../top.txt"), "{status}");
    project.ok(&["add", "."]);
    project.ok(&["commit", "-m", "scenes"]);
    assert!(project.ok(&["status"]).contains("nothing added to commit"));

    project.write("scenes/one/a.txt", "changed\n");
    project.write("scenes/two/b.txt", "changed\n");
    let diff = project.ok(&["diff", "a.txt"]);
    assert!(diff.contains("scenes/one/a.txt") && !diff.contains("b.txt"), "{diff}");
    project.ok(&["restore", "a.txt"]);
    assert_eq!(project.read("scenes/one/a.txt"), "a\n");
    assert_eq!(project.read("scenes/two/b.txt"), "changed\n");
    project.ok(&["add", "../two/b.txt"]);
    project.ok(&["restore", "--staged", "../two/b.txt"]);
    let absolute = project.path("scenes/two/b.txt");
    project.ok(&["restore", absolute.to_str().unwrap()]);
    assert_eq!(project.read("scenes/two/b.txt"), "b\n");

    for command in [&["add", "../../../outside"][..], &["restore", "b.txt"], &["add", ""]] {
        project.fails(command);
    }
}

#[test]
fn add_fails_if_anything_could_not_be_added() {
    let project = Project::new();
    project.write("good.txt", "good\n");
    let output = project.fails(&["add", "good.txt", "missing.txt"]);
    assert!(output.contains("missing.txt"), "{output}");
    assert!(project.ok(&["status"]).contains("new file: good.txt"));
}

#[test]
fn commit_needs_a_message_and_a_change() {
    let project = Project::new();
    project.fails(&["commit", "-m", "nothing yet"]);
    project.write("notes.txt", "one\n");
    project.ok(&["add", "."]);
    project.fails(&["commit"]);
    project.fails(&["commit", "-m", " \n"]);
    project.ok(&["commit", "-m", "first\n\nwith details"]);
    assert!(project.ok(&["log"]).contains("with details"));
    project.fails(&["commit", "-m", "nothing new"]);
}

#[test]
fn restore_uses_the_staged_version_by_default() {
    let project = Project::new();
    project.commit_file("notes.txt", "committed\n", "first");
    project.write("notes.txt", "staged\n");
    project.ok(&["add", "notes.txt"]);
    project.write("notes.txt", "unsaved\n");
    project.ok(&["restore", "notes.txt"]);
    assert_eq!(project.read("notes.txt"), "staged\n");
    // Naming a commit restores the file. It used to do nothing.
    project.ok(&["restore", "--source", "HEAD", "notes.txt"]);
    assert_eq!(project.read("notes.txt"), "committed\n");
    project.ok(&["restore", "--staged", "--worktree", "notes.txt"]);
    project.assert_clean();

    project.fails(&["restore", "missing.txt"]);
    project.fails(&["restore"]);
    project.fails(&["restore", "--ours", "notes.txt"]);
    project.fails(&["restore", "--ours", "--theirs", "notes.txt"]);
}

#[test]
fn reset_unstages_files_with_and_without_a_separator() {
    let project = Project::new();
    project.commit_file("notes.txt", "one\n", "first");
    project.commit_file("main", "a file named like the branch\n", "second");
    for command in
        [&["reset", "notes.txt", "new.txt"][..], &["reset", "--", "notes.txt", "new.txt"]]
    {
        project.write("notes.txt", "two\n");
        project.write("new.txt", "new\n");
        project.ok(&["add", "."]);
        project.ok(command);
        let status = project.ok(&["status"]);
        assert!(!status.contains("Changes to be committed"), "{status}");
        assert_eq!(project.read("notes.txt"), "two\n");
        assert_eq!(project.head(), "ref: refs/heads/main");
    }
    project.ok(&["reset", "HEAD~1", "notes.txt"]);
    assert!(project
        .fails(&["reset", "main"])
        .contains("both a commit and a file"));
    project.ok(&["reset", "refs/heads/main"]);
    project.fails(&["reset", "missing.txt"]);
    project.fails(&["reset", "--hard", "notes.txt"]);
    assert_eq!(project.read("notes.txt"), "two\n");
}

#[test]
fn a_stash_brings_back_staged_and_unstaged_changes() {
    let project = Project::new();
    project.commit_file("a.txt", "a\n", "first");
    project.commit_file("b.txt", "b\n", "second");
    project.write("a.txt", "a staged\n");
    project.ok(&["add", "a.txt"]);
    project.write("b.txt", "b unsaved\n");

    let stashed = project.ok(&["stash", "push", "-m", "wip"]);
    assert!(stashed.contains("wip"), "{stashed}");
    project.assert_clean();
    let shown = project.ok(&["stash", "show"]);
    let (staged, other) = shown.split_once("Other changes").unwrap();
    assert!(staged.contains("a.txt") && !staged.contains("b.txt"), "{shown}");
    assert!(other.contains("b.txt") && !other.contains("a.txt"), "{shown}");

    project.ok(&["stash", "pop"]);
    let status = project.ok(&["status"]);
    let (staged, unstaged) = status.split_once("Changes not staged").unwrap();
    assert!(staged.contains("a.txt") && unstaged.contains("b.txt"), "{status}");
    assert!(project.ok(&["stash", "list"]).contains("No stashes"));

    for command in [&["stash", "pop"][..], &["stash", "show"], &["stash", "banana"]] {
        project.fails(command);
    }
}

#[cfg(unix)]
#[test]
fn a_lost_executable_bit_is_a_visible_change() {
    use std::os::unix::fs::PermissionsExt;
    let project = Project::new();
    project.commit_file("render.sh", "#!/bin/sh\n", "first");
    let script = project.path("render.sh");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(project.ok(&["diff"]).contains("now executable"));
    project.ok(&["add", "render.sh"]);
    assert!(project.ok(&["status"]).contains("mode changed"));
    project.ok(&["commit", "-m", "executable"]);
    assert!(project.ok(&["show"]).contains("now executable"));
    project.ok(&["checkout", "HEAD~1"]);
    assert_eq!(script.metadata().unwrap().permissions().mode() & 0o111, 0);
}
