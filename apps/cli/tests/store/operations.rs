//! Merge, cherry-pick, and rebase.

use dits::{
    core::Hash,
    store::{ConflictKind, OperationKind, Outcome, RepoError, Side},
};

use crate::support::{finished, media, stopped, Fixture};

/// Two branches from one commit. `ours` and `theirs` prepare the commits on
/// `main` and `feature`. `main` is checked out at the end.
fn diverged(ours: impl FnOnce(&Fixture), theirs: impl FnOnce(&Fixture)) -> (Fixture, Hash, Hash) {
    let fixture = Fixture::new();
    fixture.write("clip.bin", media(1, 900));
    fixture.write("notes.txt", "one\ntwo\nthree\nfour\nfive\n");
    fixture.write("old.bin", media(2, 900));
    fixture.commit("base");
    fixture.branch("feature");
    ours(&fixture);
    let our_commit = fixture.commit("ours");
    fixture.switch("feature");
    theirs(&fixture);
    let their_commit = fixture.commit("theirs");
    fixture.switch("main");
    (fixture, our_commit, their_commit)
}

#[test]
fn a_fast_forward_moves_the_branch() {
    let fixture = Fixture::new();
    fixture.commit_file("clip.bin", media(1, 900));
    fixture.branch("feature");
    fixture.switch("feature");
    let theirs = fixture.commit_file("clip.bin", media(2, 900));
    fixture.switch("main");

    let outcome = fixture.repo.merge(&theirs, "feature", "merge").unwrap();

    assert!(matches!(outcome, Outcome::FastForward { commit, .. } if commit == theirs));
    assert!(fixture.is_on_branch("main"));
    assert_eq!(fixture.repo.find_revision("main").unwrap(), theirs);
    assert_eq!(fixture.read("clip.bin"), media(2, 900));
    fixture.assert_clean();

    // The next commit belongs to the branch.
    let next = fixture.commit_file("next.txt", "next");
    assert_eq!(fixture.repo.find_revision("main").unwrap(), next);
    let outcome = fixture.repo.merge(&theirs, "feature", "merge").unwrap();
    assert!(matches!(outcome, Outcome::UpToDate));
}

#[test]
fn changes_from_both_sides_are_combined() {
    let (fixture, ours, theirs) = diverged(
        |fixture| {
            fixture.write("notes.txt", "ONE\ntwo\nthree\nfour\nfive\n");
            fixture.write("ours.bin", media(3, 900));
        },
        |fixture| {
            fixture.write("notes.txt", "one\ntwo\nthree\nfour\nFIVE\n");
            fixture.write("clip.bin", media(4, 900));
            fixture.write("theirs.bin", media(5, 900));
            fixture.remove("old.bin");
        },
    );

    let commits = finished(
        fixture
            .repo
            .merge(&theirs, "feature", "merge feature")
            .unwrap(),
    );

    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].all_parents(), [ours, theirs]);
    assert_eq!(fixture.head(), commits[0].hash);
    assert!(fixture.is_on_branch("main"));
    assert_eq!(fixture.text("notes.txt"), "ONE\ntwo\nthree\nfour\nFIVE\n");
    assert_eq!(fixture.read("clip.bin"), media(4, 900));
    assert_eq!(fixture.read("ours.bin"), media(3, 900));
    assert_eq!(fixture.read("theirs.bin"), media(5, 900));
    assert!(!fixture.exists("old.bin"));
    fixture.assert_clean();
}

#[test]
fn a_merge_does_not_touch_uncommitted_work() {
    let (fixture, ours, theirs) = diverged(
        |fixture| fixture.write("ours.bin", media(3, 900)),
        |fixture| fixture.write("clip.bin", media(4, 900)),
    );
    fixture.write("clip.bin", media(9, 900));
    let before = fixture.snapshot();
    assert!(matches!(
        fixture.repo.merge(&theirs, "feature", "merge"),
        Err(RepoError::WouldOverwrite(_))
    ));
    assert_eq!(fixture.snapshot(), before);
    assert_eq!(fixture.head(), ours);

    // An edit to a file that the merge does not change is no obstacle.
    fixture.write("clip.bin", media(1, 900));
    fixture.write("old.bin", media(9, 900));
    finished(fixture.repo.merge(&theirs, "feature", "merge").unwrap());
    assert_eq!(fixture.read("old.bin"), media(9, 900));
    assert_eq!(fixture.status().modified, ["old.bin"]);
}

fn conflicting() -> (Fixture, Hash, Hash) {
    diverged(
        |fixture| {
            fixture.write("clip.bin", media(3, 900));
            fixture.write("notes.txt", "one\ntwo\nOURS\nfour\nfive\n");
            fixture.write("ours.bin", media(5, 900));
        },
        |fixture| {
            fixture.write("clip.bin", media(4, 900));
            fixture.write("notes.txt", "one\ntwo\nTHEIRS\nfour\nfive\n");
            fixture.write("theirs.bin", media(6, 900));
        },
    )
}

#[test]
fn a_conflict_stops_the_merge_and_shows_both_sides() {
    let (fixture, ours, theirs) = conflicting();

    let outcome = fixture
        .repo
        .merge(&theirs, "feature", "merge feature")
        .unwrap();

    assert_eq!(stopped(outcome), ["clip.bin", "notes.txt"]);
    assert_eq!(fixture.head(), ours);
    // Nothing of the other side is left out.
    assert_eq!(fixture.read("theirs.bin"), media(6, 900));
    assert_eq!(fixture.read("clip.bin"), media(3, 900));
    let notes = fixture.text("notes.txt");
    assert_eq!(
        notes,
        "one\ntwo\n<<<<<<< main\nOURS\n=======\nTHEIRS\n>>>>>>> feature\nfour\nfive\n"
    );
    let status = fixture.status();
    assert_eq!(status.operation, Some(OperationKind::Merge));
    assert_eq!(
        status.conflicts,
        [
            ("clip.bin".to_string(), ConflictKind::BothModified),
            ("notes.txt".to_string(), ConflictKind::BothModified)
        ]
    );
    assert_eq!(status.staged_new, ["theirs.bin"]);

    // It cannot be committed or forgotten by accident.
    assert!(matches!(
        fixture.repo.commit("too early"),
        Err(RepoError::UnresolvedConflicts(paths)) if paths.len() == 2
    ));
    assert!(fixture.repo.checkout_branch("feature").is_err());
    assert!(fixture.repo.merge(&theirs, "feature", "again").is_err());
    assert!(fixture.repo.stash_push(None).is_err());
}

#[test]
fn resolved_conflicts_become_a_merge_commit() {
    let (fixture, ours, theirs) = conflicting();
    stopped(
        fixture
            .repo
            .merge(&theirs, "feature", "merge feature")
            .unwrap(),
    );

    // Choose a side for media, write a new version of the text.
    fixture
        .repo
        .resolve_conflicts(&["clip.bin".to_string()], Side::Theirs)
        .unwrap();
    assert_eq!(fixture.read("clip.bin"), media(4, 900));
    fixture.write("notes.txt", "one\ntwo\nBOTH\nfour\nfive\n");
    fixture.add("notes.txt");
    assert_eq!(fixture.status().conflicts, []);

    let commits = finished(
        fixture
            .repo
            .continue_operation(OperationKind::Merge)
            .unwrap(),
    );

    assert_eq!(commits[0].all_parents(), [ours, theirs]);
    assert_eq!(commits[0].message, "merge feature");
    assert!(fixture.is_on_branch("main"));
    assert!(fixture.repo.operation().unwrap().is_none());
    let tree = fixture.repo.manifest_of(&fixture.head()).unwrap();
    let recorded: Vec<&String> = tree.entries.keys().collect();
    assert_eq!(recorded, ["clip.bin", "notes.txt", "old.bin", "ours.bin", "theirs.bin"]);
    fixture.assert_clean();
    // The other branch now counts as merged.
    let outcome = fixture.repo.merge(&theirs, "feature", "again").unwrap();
    assert!(matches!(outcome, Outcome::UpToDate));
}

#[test]
fn adding_an_unrelated_file_does_not_settle_a_conflict() {
    let (fixture, _, theirs) = conflicting();
    stopped(fixture.repo.merge(&theirs, "feature", "merge").unwrap());
    fixture.write("another.txt", "another");
    fixture.add("another.txt");
    assert_eq!(fixture.status().conflicts.len(), 2);
    fixture.add("clip.bin");
    assert_eq!(fixture.status().conflicts.len(), 1);
    // Settling everything in favour of our side is still a merge.
    fixture
        .repo
        .resolve_conflicts(&["notes.txt".to_string()], Side::Ours)
        .unwrap();
    assert_eq!(fixture.text("notes.txt"), "one\ntwo\nOURS\nfour\nfive\n");
    let commit = fixture.repo.commit("keep ours").unwrap();
    assert!(commit.is_merge());
}

#[test]
fn an_aborted_merge_leaves_no_trace() {
    let (fixture, _, theirs) = conflicting();
    fixture.write("old.bin", media(9, 900));
    fixture.write("untracked.txt", "mine");
    let before = fixture.snapshot();
    stopped(fixture.repo.merge(&theirs, "feature", "merge").unwrap());
    // Work on the resolution is part of what is given up.
    fixture.write("notes.txt", "half resolved");
    fixture.add("notes.txt");
    fixture.write("clip.bin", media(8, 900));

    fixture.repo.abort_operation(OperationKind::Merge).unwrap();

    let mut after = fixture.snapshot();
    after.remove(".dits/index");
    let mut before = before;
    before.remove(".dits/index");
    assert_eq!(after, before);
    let status = fixture.status();
    assert_eq!(status.modified, ["old.bin"]);
    assert!(!status.has_staged() && status.conflicts.is_empty());
    assert!(matches!(
        fixture.repo.abort_operation(OperationKind::Merge),
        Err(RepoError::NoOperation(OperationKind::Merge))
    ));
}

#[test]
fn deleting_and_changing_a_file_is_a_conflict() {
    let (fixture, _, theirs) = diverged(
        |fixture| {
            fixture.remove("clip.bin");
            fixture.write("old.bin", media(3, 900));
        },
        |fixture| {
            fixture.write("clip.bin", media(4, 900));
            fixture.remove("old.bin");
        },
    );
    stopped(fixture.repo.merge(&theirs, "feature", "merge").unwrap());
    let status = fixture.status();
    assert_eq!(
        status.conflicts,
        [
            ("clip.bin".to_string(), ConflictKind::DeletedByUs),
            ("old.bin".to_string(), ConflictKind::DeletedByThem)
        ]
    );
    // The surviving versions are there to look at.
    assert_eq!(fixture.read("clip.bin"), media(4, 900));
    assert_eq!(fixture.read("old.bin"), media(3, 900));

    fixture
        .repo
        .resolve_conflicts(&[".".to_string()], Side::Ours)
        .unwrap();
    assert!(!fixture.exists("clip.bin") && fixture.exists("old.bin"));
    finished(
        fixture
            .repo
            .continue_operation(OperationKind::Merge)
            .unwrap(),
    );
    fixture.assert_clean();
}

#[test]
fn branches_merged_into_each_other_keep_their_last_decision() {
    // A criss-cross history has two best common ancestors.
    let fixture = Fixture::new();
    fixture.commit_file("notes.txt", "one\ntwo\nthree\n");
    fixture.branch("feature");
    let ours = fixture.commit_file("ours.bin", media(1, 100));
    fixture.switch("feature");
    let theirs = fixture.commit_file("theirs.bin", media(2, 100));
    finished(fixture.repo.merge(&ours, "main", "m1").unwrap());
    fixture.switch("main");
    finished(fixture.repo.merge(&theirs, "feature", "m2").unwrap());
    fixture.commit_file("notes.txt", "one\ntwo\nTHREE\n");
    let feature = fixture.repo.find_revision("feature").unwrap();
    let main = fixture.head();
    let mut bases = fixture.repo.merge_bases(&main, &feature).unwrap();
    let mut expected = vec![ours, theirs];
    bases.sort();
    expected.sort();
    assert_eq!(bases, expected);

    fixture.switch("feature");
    fixture.commit_file("notes.txt", "ONE\ntwo\nthree\n");
    finished(fixture.repo.merge(&main, "main", "m3").unwrap());
    assert_eq!(fixture.text("notes.txt"), "ONE\ntwo\nTHREE\n");
    fixture.assert_clean();
}

#[test]
fn a_cherry_pick_repeats_one_change_and_keeps_the_rest() {
    let (fixture, ours, _) = diverged(
        |fixture| fixture.write("ours.bin", media(3, 900)),
        |fixture| fixture.write("picked.bin", media(4, 900)),
    );
    fixture.switch("feature");
    let not_picked = fixture.commit_file("later.bin", media(5, 900));
    let picked = fixture.repo.find_revision("feature~1").unwrap();
    fixture.switch("main");

    let commits = finished(fixture.repo.cherry_pick(&[picked]).unwrap());

    assert_eq!(commits[0].all_parents(), [ours]);
    assert!(commits[0]
        .message
        .starts_with("theirs\n\n(cherry picked from commit "));
    assert_eq!(fixture.read("picked.bin"), media(4, 900));
    assert_eq!(fixture.read("ours.bin"), media(3, 900));
    assert_eq!(fixture.read("clip.bin"), media(1, 900));
    assert!(!fixture.exists("later.bin"));
    fixture.assert_clean();

    // A change that is already there does not produce an empty commit.
    match fixture.repo.cherry_pick(&[picked, not_picked]).unwrap() {
        Outcome::Finished(applied) => {
            assert_eq!(applied.skipped, [picked]);
            assert_eq!(applied.commits.len(), 1);
        },
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_change_can_be_picked_without_a_commit() {
    let (fixture, ours, theirs) = diverged(
        |fixture| fixture.write("ours.bin", media(3, 900)),
        |fixture| fixture.write("clip.bin", media(4, 900)),
    );
    fixture.repo.apply_commit(&theirs).unwrap();
    assert_eq!(fixture.head(), ours);
    assert_eq!(fixture.status().staged_modified, ["clip.bin"]);
    assert_eq!(fixture.read("clip.bin"), media(4, 900));
}

#[test]
fn a_stopped_cherry_pick_continues_with_the_next_commit() {
    let (fixture, ours, theirs) = conflicting();
    fixture.switch("feature");
    let last = fixture.commit_file("last.bin", media(7, 900));
    fixture.switch("main");
    stopped(fixture.repo.cherry_pick(&[theirs, last]).unwrap());
    fixture
        .repo
        .resolve_conflicts(&[".".to_string()], Side::Theirs)
        .unwrap();

    let commits = finished(
        fixture
            .repo
            .continue_operation(OperationKind::CherryPick)
            .unwrap(),
    );

    assert_eq!(commits.len(), 2);
    assert_eq!(commits[0].all_parents(), [ours]);
    assert_eq!(commits[1].all_parents(), [commits[0].hash]);
    assert_eq!(fixture.read("last.bin"), media(7, 900));
    assert_eq!(fixture.read("clip.bin"), media(4, 900));
    assert!(fixture.is_on_branch("main"));
    fixture.assert_clean();
}

/// `main` has one commit. `feature` has three, the second of which conflicts.
fn before_rebase() -> (Fixture, [Hash; 4]) {
    let fixture = Fixture::new();
    fixture.commit_file("clip.bin", media(1, 900));
    fixture.branch("feature");
    let onto = fixture.commit_file("clip.bin", media(2, 900));
    fixture.switch("feature");
    let first = fixture.commit_file("first.bin", media(3, 900));
    let second = fixture.commit_file("clip.bin", media(4, 900));
    let third = fixture.commit_file("third.bin", media(5, 900));
    (fixture, [onto, first, second, third])
}

#[test]
fn a_rebase_repeats_commits_in_order_on_the_branch() {
    let fixture = Fixture::new();
    fixture.commit_file("clip.bin", media(1, 900));
    fixture.branch("feature");
    let onto = fixture.commit_file("clip.bin", media(2, 900));
    fixture.switch("feature");
    fixture.commit_file("first.bin", media(3, 900));
    fixture.commit_file("second.bin", media(4, 900));

    let commits = finished(fixture.repo.rebase(&onto, &onto).unwrap());

    let messages: Vec<&str> = commits
        .iter()
        .map(|commit| commit.message.as_str())
        .collect();
    assert_eq!(messages, ["first.bin", "second.bin"]);
    assert_eq!(commits[0].all_parents(), [onto]);
    assert_eq!(commits[1].all_parents(), [commits[0].hash]);
    assert!(fixture.is_on_branch("feature"));
    assert_eq!(fixture.head(), commits[1].hash);
    assert_eq!(fixture.read("clip.bin"), media(2, 900));
    assert_eq!(fixture.read("first.bin"), media(3, 900));
    assert_eq!(fixture.read("second.bin"), media(4, 900));
    fixture.assert_clean();
    assert!(matches!(fixture.repo.rebase(&onto, &onto).unwrap(), Outcome::UpToDate));
}

#[test]
fn a_stopped_rebase_can_continue() {
    let (fixture, [onto, ..]) = before_rebase();
    stopped(fixture.repo.rebase(&onto, &onto).unwrap());
    assert_eq!(fixture.status().operation, Some(OperationKind::Rebase));
    assert_eq!(fixture.repo.current_branch().unwrap(), None);
    // The branch only moves once everything has worked.
    assert_ne!(fixture.repo.find_revision("feature~3").unwrap(), onto);
    fixture.write("clip.bin", media(6, 900));
    fixture.add("clip.bin");

    let commits = finished(
        fixture
            .repo
            .continue_operation(OperationKind::Rebase)
            .unwrap(),
    );

    assert_eq!(commits.len(), 2);
    assert!(fixture.is_on_branch("feature"));
    assert_eq!(fixture.repo.find_revision("feature~3").unwrap(), onto);
    assert_eq!(fixture.read("clip.bin"), media(6, 900));
    assert_eq!(fixture.read("first.bin"), media(3, 900));
    assert_eq!(fixture.read("third.bin"), media(5, 900));
    assert!(fixture.repo.operation().unwrap().is_none());
    fixture.assert_clean();
}

#[test]
fn a_conflicting_commit_can_be_left_out_of_a_rebase() {
    let (fixture, [onto, _, second, _]) = before_rebase();
    stopped(fixture.repo.rebase(&onto, &onto).unwrap());
    match fixture.repo.skip_commit(OperationKind::Rebase).unwrap() {
        Outcome::Finished(applied) => assert_eq!(applied.skipped, [second]),
        other => panic!("{other:?}"),
    }
    assert!(fixture.is_on_branch("feature"));
    assert_eq!(fixture.repo.find_revision("feature~2").unwrap(), onto);
    assert_eq!(fixture.read("clip.bin"), media(2, 900));
    assert_eq!(fixture.read("third.bin"), media(5, 900));
    fixture.assert_clean();
}

#[test]
fn an_aborted_rebase_returns_to_the_branch() {
    let (fixture, [onto, _, _, third]) = before_rebase();
    stopped(fixture.repo.rebase(&onto, &onto).unwrap());
    fixture.repo.abort_operation(OperationKind::Rebase).unwrap();
    assert!(fixture.is_on_branch("feature"));
    assert_eq!(fixture.head(), third);
    assert_eq!(fixture.read("clip.bin"), media(4, 900));
    assert_eq!(fixture.read("first.bin"), media(3, 900));
    assert_eq!(fixture.read("third.bin"), media(5, 900));
    fixture.assert_clean();
}

#[test]
fn a_rebase_needs_a_clean_start() {
    let (fixture, [onto, ..]) = before_rebase();
    fixture.write("first.bin", media(9, 900));
    let before = fixture.snapshot();
    assert!(matches!(
        fixture.repo.rebase(&onto, &onto),
        Err(RepoError::UncommittedChanges(paths)) if paths == ["first.bin"]
    ));
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn a_rebase_keeps_the_author() {
    let (fixture, [onto, ..]) = before_rebase();
    let author = dits::core::Author::new("Colorist", "color@example.com");
    let tree = fixture.repo.load_commit(&fixture.head()).unwrap().manifest;
    let mut extended = fixture.repo.load_manifest(&tree).unwrap();
    extended.add(fixture.stored("graded.bin", &media(7, 100)));
    extended.remove("clip.bin");
    let base_clip = fixture.repo.manifest_of(&onto).unwrap();
    extended.add(base_clip.get("clip.bin").unwrap().clone());
    let manifest = fixture.repo.objects().store_manifest(&extended).unwrap();
    let base = fixture.repo.find_revision("main~1").unwrap();
    let theirs = dits::core::Commit::new(Some(base), manifest, "graded", author);
    fixture.repo.objects().store_commit(&theirs).unwrap();
    fixture
        .repo
        .create_branch_at("graded", &theirs.hash)
        .unwrap();
    fixture.switch("graded");

    let commits = finished(fixture.repo.rebase(&onto, &onto).unwrap());

    assert_eq!(commits[0].author.name, "Colorist");
    assert_eq!(fixture.read("graded.bin"), media(7, 100));
}
