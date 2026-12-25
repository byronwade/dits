//! `branch`, `switch`, `checkout`, `tag`, and `reset`.

use crate::support::Project;

fn with_two_commits() -> Project {
    let project = Project::new();
    project.commit_file("notes.txt", "one\n", "first");
    project.commit_file("notes.txt", "two\n", "second");
    project
}

#[test]
fn commands_that_return_to_head_keep_the_branch() {
    let project = with_two_commits();
    for command in [
        &["checkout", "HEAD"][..],
        &["checkout", "@", "--force"],
        &["checkout", "main"],
        &["reset", "--hard"],
        &["reset", "--hard", "HEAD"],
        &["reset"],
    ] {
        project.ok(command);
        assert_eq!(project.head(), "ref: refs/heads/main", "{command:?}");
    }
    project.commit_file("notes.txt", "three\n", "third");
    project.ok(&["switch", "--create", "next"]);
    assert_eq!(project.head(), "ref: refs/heads/next");
    assert!(project.ok(&["log", "--oneline"]).contains("third"));
    project.assert_clean();
}

#[test]
fn checkout_accepts_every_way_to_name_a_commit() {
    let project = with_two_commits();
    let first = project.hash("HEAD~1");
    project.ok(&["tag", "v1", "HEAD~1"]);
    for target in ["v1", "HEAD~1", "main^", "HEAD@{1}", &first, &first[..10]] {
        project.ok(&["checkout", "main"]);
        project.ok(&["checkout", target]);
        assert_eq!(project.head(), first, "{target}");
        assert_eq!(project.read("notes.txt"), "one\n");
    }
    project.ok(&["checkout", "main"]);
    let error = project.fails(&["checkout", "nowhere"]);
    assert!(error.contains("nowhere"), "{error}");
    let error = project.fails(&["checkout", "main", "--mode", "banana"]);
    assert!(error.contains("proxy"), "{error}");
}

#[test]
fn local_changes_survive_a_switch_unless_forced() {
    let project = with_two_commits();
    project.write("notes.txt", "unsaved\n");
    let error = project.fails(&["checkout", "HEAD~1"]);
    assert!(error.contains("notes.txt"), "{error}");
    assert_eq!(project.head(), "ref: refs/heads/main");
    project.ok(&["checkout", "HEAD"]);
    assert_eq!(project.read("notes.txt"), "unsaved\n");
    project.ok(&["checkout", "HEAD", "--force"]);
    project.assert_clean();
}

#[test]
fn leaving_an_unnamed_commit_tells_how_to_keep_it() {
    let project = with_two_commits();
    let detached = project.ok(&["checkout", "HEAD~1"]);
    assert!(detached.contains("detached"), "{detached}");
    project.write("notes.txt", "experiment\n");
    project.ok(&["add", "notes.txt"]);
    let committed = project.ok(&["commit", "-m", "experiment"]);
    assert!(committed.contains("detached"), "{committed}");
    let experiment = project.hash("HEAD");

    let left = project.ok(&["switch", "main"]);
    assert!(left.contains(&experiment[..8]), "{left}");
    project.ok(&["branch", "kept", &experiment[..8]]);
    assert_eq!(project.hash("kept"), experiment);

    project.ok(&["checkout", "kept~1"]);
    let left = project.ok(&["switch", "main"]);
    assert!(!left.contains("dits branch"), "{left}");
}

#[test]
fn branches_are_not_lost_by_accident() {
    let project = with_two_commits();
    project.ok(&["branch", "side"]);
    project.ok(&["switch", "side"]);
    project.commit_file("notes.txt", "side\n", "side work");
    let tip = project.hash("side");
    project.ok(&["switch", "main"]);

    let error = project.fails(&["branch", "-d", "side"]);
    assert!(error.contains("branch -D side"), "{error}");
    assert!(project
        .fails(&["branch", "side"])
        .contains("already exists"));
    assert!(project.fails(&["branch", "HEAD"]).contains("HEAD"));
    project.fails(&["branch", "main", "-D"]);
    assert_eq!(project.hash("side"), tip);

    let moved = project.ok(&["branch", "--force", "side", "HEAD~1"]);
    assert!(moved.contains(&tip[..8]), "{moved}");
    assert_eq!(project.hash("side"), project.hash("HEAD~1"));
    project.ok(&["branch", "side", &tip, "-f"]);
    assert!(project.ok(&["branch", "-D", "side"]).contains(&tip[..8]));

    assert!(project
        .fails(&["branch", "-d", "side"])
        .contains("not found"));
    assert!(project.fails(&["switch", "side"]).contains("not found"));
    assert!(project.fails(&["tag", "-d", "side"]).contains("not found"));
}

#[test]
fn a_failed_switch_does_not_leave_a_new_branch_behind() {
    let project = Project::new();
    project.fails(&["switch", "--create", "early"]);
    project.commit_file("notes.txt", "one\n", "first");
    project.fails(&["switch", "--create", "bad..name"]);
    assert!(!project.ok(&["branch"]).contains("early"));
}

#[test]
fn tags_can_be_listed_by_date() {
    let project = Project::new();
    project.commit_file("notes.txt", "one\n", "first");
    project.ok(&["tag", "zebra"]);
    std::thread::sleep(std::time::Duration::from_millis(5));
    project.commit_file("notes.txt", "two\n", "second");
    project.ok(&["tag", "aardvark"]);
    let order = |arguments: &[&str]| {
        let list = project.ok(arguments);
        list.find("zebra").unwrap() < list.find("aardvark").unwrap()
    };
    assert!(!order(&["tag"]));
    assert!(!order(&["tag", "--sort", "created"]));
    project.ok(&["tag", "newest", "aardvark"]);
    project.ok(&["tag", "oldest", "zebra"]);
    let list = project.ok(&["tag", "--sort", "created"]);
    assert!(list.find("newest").unwrap() < list.find("oldest").unwrap(), "{list}");
    assert!(project.fails(&["tag", "zebra"]).contains("already exists"));
    project.fails(&["tag", "--sort", "banana"]);
}

#[test]
fn reset_modes_exclude_each_other() {
    let project = with_two_commits();
    project.write("notes.txt", "unsaved\n");
    for command in [
        &["reset", "--soft", "--hard"][..],
        &["reset", "--mixed", "--hard"],
        &["reset", "--hard", "HEAD", "--", "notes.txt"],
        &["reset", "nowhere"],
    ] {
        project.fails(command);
        assert_eq!(project.read("notes.txt"), "unsaved\n");
    }

    project.ok(&["reset", "--soft", "HEAD~1"]);
    let status = project.ok(&["status"]);
    assert!(status.contains("Changes to be committed"), "{status}");
    assert!(status.contains("Changes not staged"), "{status}");
    project.ok(&["reset", "--mixed", "HEAD"]);
    assert!(!project.ok(&["status"]).contains("Changes to be committed"));
    let hard = project.ok(&["reset", "--hard", "HEAD@{2}"]);
    assert!(hard.contains("second"), "{hard}");
    assert_eq!(project.read("notes.txt"), "two\n");
    project.assert_clean();
}
