//! `merge`, `cherry-pick`, and `rebase` when both sides changed the same file.

use crate::support::Project;

/// `main` and `side` both changed `scene.txt`; `side` also added a file.
fn diverged() -> Project {
    let project = Project::new();
    project.commit_file("scene.txt", "take 1\n", "base");
    project.ok(&["switch", "--create", "side"]);
    project.write("clean.txt", "from side\n");
    project.commit_file("scene.txt", "take side\n", "side edit");
    project.ok(&["add", "clean.txt"]);
    project.ok(&["commit", "-m", "side extra"]);
    project.ok(&["switch", "main"]);
    project.commit_file("scene.txt", "take main\n", "main edit");
    project
}

#[test]
fn a_conflicting_merge_fails_and_can_be_finished() {
    let project = diverged();
    let main = project.hash("main");
    let side = project.hash("side");

    let output = project.fails(&["merge", "side"]);
    for expected in ["scene.txt", "--continue", "--abort", "--ours"] {
        assert!(output.contains(expected), "{expected} missing:\n{output}");
    }
    assert_eq!(project.head(), "ref: refs/heads/main");
    assert_eq!(project.hash("main"), main);

    let status = project.ok(&["status"]);
    assert!(status.contains("merge is in progress"), "{status}");
    assert!(status.contains("Unresolved conflicts"), "{status}");

    // Nothing that would mix the merge up with other work is possible.
    for command in [
        &["commit", "-m", "too early"][..],
        &["merge", "--continue"],
        &["merge", "side"],
        &["switch", "side"],
        &["rebase", "side"],
        &["cherry-pick", "--abort"],
        &["stash"],
    ] {
        project.fails(command);
        assert_eq!(project.hash("main"), main, "{command:?}");
    }

    project.write("scene.txt", "take both\n");
    project.ok(&["add", "scene.txt"]);
    project.ok(&["merge", "--continue"]);
    let shown = project.ok(&["show", "HEAD"]);
    assert!(shown.contains(&format!("Merge:  {} {}", &main[..8], &side[..8])), "{shown}");
    assert!(shown.contains("Merge branch 'side' into main"), "{shown}");
    assert_eq!(project.read("scene.txt"), "take both\n");
    assert_eq!(project.read("clean.txt"), "from side\n");
    assert_eq!(project.head(), "ref: refs/heads/main");
    project.assert_clean();
}

#[test]
fn a_merge_can_be_finished_with_commit() {
    let project = diverged();
    project.fails(&["merge", "side", "-m", "combine takes"]);
    let resolved = project.ok(&["restore", "--theirs", "scene.txt"]);
    assert!(resolved.contains("scene.txt"), "{resolved}");
    // The message was given when the merge began.
    let committed = project.ok(&["commit"]);
    assert!(committed.contains("combine takes"), "{committed}");
    assert_eq!(project.read("scene.txt"), "take side\n");
    assert!(project.ok(&["log", "--oneline"]).contains("side edit"));
    project.assert_clean();
}

#[test]
fn aborting_returns_to_the_state_before() {
    for command in [&["merge", "side"][..], &["cherry-pick", "side~1", "side"], &["rebase", "side"]]
    {
        let project = diverged();
        let main = project.hash("main");
        project.fails(command);
        project.ok(&[command[0], "--abort"]);
        assert_eq!(project.head(), "ref: refs/heads/main", "{command:?}");
        assert_eq!(project.hash("main"), main);
        assert_eq!(project.read("scene.txt"), "take main\n");
        assert!(!project.exists("clean.txt"));
        project.assert_clean();
        project.fails(&[command[0], "--abort"]);
    }
}

#[test]
fn a_rebase_can_skip_or_continue() {
    let project = diverged();
    project.ok(&["switch", "side"]);
    let output = project.fails(&["rebase", "main"]);
    assert!(output.contains("--skip"), "{output}");
    project.ok(&["rebase", "--skip"]);
    assert_eq!(project.head(), "ref: refs/heads/side");
    let log = project.ok(&["log", "--oneline"]);
    assert!(log.contains("side extra") && log.contains("main edit"), "{log}");
    assert!(!log.contains("side edit"), "{log}");
    project.assert_clean();

    let project = diverged();
    project.ok(&["switch", "side"]);
    project.fails(&["rebase", "main"]);
    project.write("scene.txt", "take 3\n");
    project.ok(&["add", "scene.txt"]);
    project.ok(&["rebase", "--continue"]);
    let log = project.ok(&["log", "--oneline"]);
    let position = |message: &str| log.find(message).unwrap_or_else(|| panic!("{log}"));
    assert!(position("side extra") < position("side edit"));
    assert!(position("side edit") < position("main edit"));
    assert_eq!(project.read("scene.txt"), "take 3\n");
    project.assert_clean();
}

#[test]
fn changes_can_be_taken_over_without_a_commit() {
    let project = diverged();
    let main = project.hash("main");
    project.ok(&["cherry-pick", "--no-commit", "side"]);
    assert_eq!(project.hash("main"), main);
    let status = project.ok(&["status"]);
    assert!(status.contains("new file: clean.txt"), "{status}");
}

#[test]
fn arguments_that_make_no_sense_together_are_refused() {
    let project = diverged();
    for command in [
        &["merge"][..],
        &["merge", "side", "--abort"],
        &["merge", "--continue", "--abort"],
        &["rebase"],
        &["rebase", "--onto", "main"],
        &["cherry-pick"],
        &["cherry-pick", "side", "--skip"],
        &["merge", "nowhere"],
    ] {
        project.fails(command);
        assert!(!project.exists(".dits/operation.json"), "{command:?}");
    }
    project.assert_clean();
}
