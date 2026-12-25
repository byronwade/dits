//! Restoring files, resetting, and stashing.

use dits::store::{RepoError, ResetMode, RestoreRequest, RestoreResult};

use crate::support::{media, stopped, Fixture};

fn restore(
    fixture: &Fixture,
    paths: &[&str],
    source: Option<dits::core::Hash>,
    (staged, worktree): (bool, bool),
) -> Result<RestoreResult, RepoError> {
    let paths: Vec<String> = paths.iter().map(|path| path.to_string()).collect();
    fixture
        .repo
        .restore_paths(&RestoreRequest { paths: &paths, source, staged, worktree })
}

const STAGED: (bool, bool) = (true, false);
const WORKTREE: (bool, bool) = (false, true);

#[test]
fn files_and_folders_return_to_the_staged_version() {
    let fixture = Fixture::new();
    fixture.write("a/one.bin", media(1, 900));
    fixture.write("a/two.txt", "two\n");
    let first = fixture.commit("first");
    fixture.write("a/one.bin", media(2, 900));
    fixture.add("a/one.bin");
    fixture.write("a/one.bin", media(3, 900));
    fixture.remove("a/two.txt");
    fixture.write("b.txt", "not restored");

    let result = restore(&fixture, &["a"], None, WORKTREE).unwrap();
    assert_eq!(result.restored, ["a/one.bin", "a/two.txt"]);
    assert_eq!(fixture.read("a/one.bin"), media(2, 900));
    assert_eq!(fixture.text("a/two.txt"), "two\n");
    assert_eq!(fixture.status().staged_modified, ["a/one.bin"]);

    // A commit can be named instead. The index does not change.
    restore(&fixture, &["a/one.bin"], Some(first), WORKTREE).unwrap();
    assert_eq!(fixture.read("a/one.bin"), media(1, 900));
    assert_eq!(fixture.status().staged_modified, ["a/one.bin"]);
    assert_eq!(fixture.status().modified, ["a/one.bin"]);
    assert_eq!(fixture.text("b.txt"), "not restored");
}

#[test]
fn unstaging_restores_the_committed_version_in_the_index_only() {
    let fixture = Fixture::new();
    fixture.write("edited.bin", media(1, 900));
    fixture.write("deleted.bin", media(2, 900));
    fixture.commit("first");
    fixture.write("edited.bin", media(3, 900));
    fixture.write("new.bin", media(4, 900));
    fixture.remove("deleted.bin");
    fixture.add(".");

    let result = restore(&fixture, &["."], None, STAGED).unwrap();
    assert_eq!(result.unstaged, ["deleted.bin", "edited.bin", "new.bin"]);

    let status = fixture.status();
    assert!(!status.has_staged());
    assert_eq!(status.modified, ["edited.bin"]);
    assert_eq!(status.deleted, ["deleted.bin"]);
    assert_eq!(status.untracked, ["new.bin"]);
    // What was unstaged must not reappear in the next commit.
    assert!(matches!(fixture.repo.commit("empty"), Err(RepoError::NothingToCommit)));
}

#[test]
fn staged_and_working_versions_can_be_restored_together() {
    let fixture = Fixture::new();
    fixture.commit_file("clip.bin", media(1, 900));
    fixture.write("clip.bin", media(2, 900));
    fixture.add(".");
    restore(&fixture, &["clip.bin"], None, (true, true)).unwrap();
    assert_eq!(fixture.read("clip.bin"), media(1, 900));
    fixture.assert_clean();
}

#[test]
fn an_unknown_path_changes_nothing() {
    let fixture = Fixture::new();
    fixture.commit_file("clip.bin", media(1, 900));
    fixture.write("clip.bin", media(2, 900));
    for path in ["clip.bi", "missing", "../clip.bin"] {
        let before = fixture.snapshot();
        assert!(restore(&fixture, &["clip.bin", path], None, WORKTREE).is_err(), "{path}");
        assert_eq!(fixture.snapshot(), before);
    }
}

#[test]
fn a_folder_with_content_is_not_replaced_by_a_file() {
    let fixture = Fixture::new();
    fixture.commit_file("clip", media(1, 900));
    fixture.remove("clip");
    fixture.write("clip/precious.txt", "keep me");
    let error = restore(&fixture, &["clip"], None, WORKTREE).unwrap_err();
    assert!(matches!(error, RepoError::WouldOverwrite(_)), "{error}");
    assert_eq!(fixture.text("clip/precious.txt"), "keep me");
}

fn three_commits() -> (Fixture, [dits::core::Hash; 3]) {
    let fixture = Fixture::new();
    let first = fixture.commit_file("clip.bin", media(1, 900));
    let second = fixture.commit_file("clip.bin", media(2, 900));
    fixture.write("extra.txt", "extra");
    let third = fixture.commit_file("clip.bin", media(3, 900));
    (fixture, [first, second, third])
}

#[test]
fn every_reset_stays_on_the_branch() {
    for mode in [ResetMode::Soft, ResetMode::Mixed, ResetMode::Hard] {
        let (fixture, [first, ..]) = three_commits();
        fixture.repo.reset(&first, mode, "reset").unwrap();
        assert!(fixture.is_on_branch("main"));
        assert_eq!(fixture.repo.find_revision("main").unwrap(), first);
        let next = fixture.commit_file("next.txt", "next");
        assert_eq!(fixture.repo.find_revision("main").unwrap(), next);
        assert_eq!(fixture.repo.find_revision("main~1").unwrap(), first);
    }
}

#[test]
fn a_soft_reset_keeps_everything_staged() {
    let (fixture, [first, ..]) = three_commits();
    fixture
        .repo
        .reset(&first, ResetMode::Soft, "reset")
        .unwrap();
    let status = fixture.status();
    assert_eq!(status.staged_modified, ["clip.bin"]);
    assert_eq!(status.staged_new, ["extra.txt"]);
    assert_eq!(status.modified, [""; 0]);

    // Squashing: the result is the same tree on top of the first commit.
    let squashed = fixture.repo.commit("squashed").unwrap();
    assert_eq!(squashed.parent, Some(first));
    fixture
        .repo
        .reset(&first, ResetMode::Hard, "reset")
        .unwrap();
    fixture.repo.checkout(&squashed.hash).unwrap();
    assert_eq!(fixture.read("clip.bin"), media(3, 900));
}

#[test]
fn a_mixed_reset_keeps_files_and_unstages_everything() {
    let (fixture, [first, ..]) = three_commits();
    fixture
        .repo
        .reset(&first, ResetMode::Mixed, "reset")
        .unwrap();
    let status = fixture.status();
    assert!(!status.has_staged());
    assert_eq!(status.modified, ["clip.bin"]);
    assert_eq!(status.untracked, ["extra.txt"]);
    assert_eq!(fixture.read("clip.bin"), media(3, 900));

    // The index must describe versions that can be restored.
    fixture.write("other.txt", "other");
    fixture.add("other.txt");
    let commit = fixture.repo.commit("other").unwrap();
    fixture
        .repo
        .reset(&commit.hash, ResetMode::Hard, "reset")
        .unwrap();
    assert_eq!(fixture.read("clip.bin"), media(1, 900));
}

#[test]
fn a_hard_reset_discards_edits_but_not_files_that_were_never_committed() {
    let (fixture, [first, ..]) = three_commits();
    fixture.write("clip.bin", media(9, 900));
    fixture.write("untracked.bin", media(8, 900));
    fixture.write("staged-new.bin", media(7, 900));
    fixture.add("staged-new.bin");

    fixture
        .repo
        .reset(&first, ResetMode::Hard, "reset")
        .unwrap();

    assert_eq!(fixture.read("clip.bin"), media(1, 900));
    assert!(!fixture.exists("extra.txt"));
    assert_eq!(fixture.read("staged-new.bin"), media(7, 900));
    assert_eq!(fixture.status().untracked, ["staged-new.bin", "untracked.bin"]);
    assert!(fixture.status().is_clean());
}

#[test]
fn a_hard_reset_ends_a_stopped_merge() {
    let fixture = Fixture::new();
    fixture.commit_file("clip.bin", media(1, 900));
    fixture.branch("feature");
    let ours = fixture.commit_file("clip.bin", media(2, 900));
    fixture.switch("feature");
    fixture.write("theirs.bin", media(4, 900));
    let theirs = fixture.commit_file("clip.bin", media(3, 900));
    fixture.switch("main");
    let outcome = fixture.repo.merge(&theirs, "feature", "merge").unwrap();
    assert_eq!(stopped(outcome), ["clip.bin"]);
    assert!(fixture.exists("theirs.bin"));
    assert!(matches!(
        fixture.repo.reset(&ours, ResetMode::Soft, "reset"),
        Err(RepoError::OperationInProgress(_))
    ));

    fixture.repo.reset(&ours, ResetMode::Hard, "reset").unwrap();

    assert!(fixture.repo.operation().unwrap().is_none());
    assert!(!fixture.exists("theirs.bin"));
    assert_eq!(fixture.read("clip.bin"), media(2, 900));
    fixture.assert_clean();
}

#[test]
fn a_stash_returns_exactly_what_was_set_aside() {
    let fixture = Fixture::new();
    fixture.write("staged.bin", media(1, 900));
    fixture.write("both.bin", media(2, 900));
    fixture.write("worktree.txt", "one\n");
    fixture.write("deleted.bin", media(3, 900));
    fixture.write("deleted-staged.bin", media(4, 900));
    fixture.commit("first");

    fixture.write("staged.bin", media(11, 900));
    fixture.write("both.bin", media(12, 900));
    fixture.write("new.bin", media(13, 900));
    fixture.remove("deleted-staged.bin");
    fixture.add(".");
    fixture.write("both.bin", media(14, 900));
    fixture.write("worktree.txt", "one\ntwo\n");
    fixture.remove("deleted.bin");
    fixture.write("untracked.bin", media(15, 900));
    let before = fixture.snapshot();

    fixture.repo.stash_push(Some("wip")).unwrap().unwrap();

    // Same size, different bytes: older versions missed exactly this change.
    assert_eq!(fixture.read("staged.bin"), media(1, 900));
    assert_eq!(fixture.read("both.bin"), media(2, 900));
    assert_eq!(fixture.text("worktree.txt"), "one\n");
    assert_eq!(fixture.read("deleted.bin"), media(3, 900));
    assert_eq!(fixture.read("deleted-staged.bin"), media(4, 900));
    assert!(!fixture.exists("new.bin"));
    assert!(fixture.status().is_clean());
    assert_eq!(fixture.status().untracked, ["untracked.bin"]);
    assert!(fixture.is_on_branch("main"));

    fixture.repo.stash_pop(0).unwrap();

    let mut after = fixture.snapshot();
    let mut before = before;
    assert!(fixture.repo.stashes().unwrap().entries.is_empty());
    for snapshot in [&mut before, &mut after] {
        snapshot.remove(".dits/stash.json");
        // Compared through status below, because times differ.
        snapshot.remove(".dits/index");
    }
    assert_eq!(after, before);
    let status = fixture.status();
    assert_eq!(status.staged_modified, ["both.bin", "staged.bin"]);
    assert_eq!(status.staged_new, ["new.bin"]);
    assert_eq!(status.staged_deleted, ["deleted-staged.bin"]);
    assert_eq!(status.modified, ["both.bin", "worktree.txt"]);
    assert_eq!(status.deleted, ["deleted.bin"]);
}

#[test]
fn nothing_to_stash_is_not_an_entry() {
    let fixture = Fixture::new();
    assert!(matches!(fixture.repo.stash_push(None), Err(RepoError::NoCommits)));
    fixture.commit_file("clip.bin", media(1, 900));
    fixture.write("untracked.bin", media(2, 900));
    assert!(fixture.repo.stash_push(None).unwrap().is_none());
    assert!(fixture.repo.stashes().unwrap().entries.is_empty());
    assert!(matches!(fixture.repo.stash_apply(0), Err(RepoError::NoSuchStash(0))));
}

#[test]
fn a_stash_applies_on_top_of_another_commit() {
    let fixture = Fixture::new();
    fixture.write("notes.txt", "one\ntwo\nthree\nfour\nfive\n");
    fixture.commit_file("clip.bin", media(1, 900));
    fixture.write("notes.txt", "one\ntwo\nthree\nfour\nFIVE\n");
    fixture.write("clip.bin", media(2, 900));
    fixture.repo.stash_push(None).unwrap().unwrap();
    fixture.commit_file("notes.txt", "ONE\ntwo\nthree\nfour\nfive\n");

    fixture.repo.stash_apply(0).unwrap();

    assert_eq!(fixture.text("notes.txt"), "ONE\ntwo\nthree\nfour\nFIVE\n");
    assert_eq!(fixture.read("clip.bin"), media(2, 900));
    assert_eq!(fixture.repo.stashes().unwrap().entries.len(), 1);
}

#[test]
fn a_stash_that_does_not_fit_changes_nothing_and_is_kept() {
    let fixture = Fixture::new();
    fixture.commit_file("clip.bin", media(1, 900));
    fixture.write("clip.bin", media(2, 900));
    fixture.repo.stash_push(None).unwrap().unwrap();

    // Conflicting commit.
    fixture.commit_file("clip.bin", media(3, 900));
    let before = fixture.snapshot();
    let error = fixture.repo.stash_pop(0).unwrap_err();
    assert!(
        matches!(&error, RepoError::StashConflicts(paths) if paths == &["clip.bin"]),
        "{error}"
    );
    assert_eq!(fixture.snapshot(), before);

    // Uncommitted work in the way.
    let first = fixture.repo.find_revision("main~1").unwrap();
    fixture
        .repo
        .reset(&first, ResetMode::Hard, "reset")
        .unwrap();
    fixture.write("clip.bin", media(4, 900));
    let before = fixture.snapshot();
    assert!(matches!(fixture.repo.stash_pop(0), Err(RepoError::WouldOverwrite(_))));
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn stashes_of_older_versions_can_still_be_applied() {
    let fixture = Fixture::new();
    fixture.write("clip.bin", media(1, 900));
    fixture.write("other.bin", media(5, 900));
    let base = fixture.commit("first");

    // Older versions recorded only the files whose size had changed.
    let mut changed = dits::core::Manifest::new();
    changed.add(fixture.stored("clip.bin", &media(2, 1_000)));
    let objects = fixture.repo.objects();
    let changed = objects.store_manifest(&changed).unwrap();
    let nothing = objects
        .store_manifest(&dits::core::Manifest::new())
        .unwrap();
    let json = format!(
        r#"{{"entries": [{{"id": 0, "timestamp": "2025-01-01T00:00:00Z", "message": null,
            "base_commit": {}, "branch": "main", "index_manifest": {},
            "worktree_manifest": {}}}], "next_id": 1}}"#,
        serde_json::to_string(&base).unwrap(),
        serde_json::to_string(&nothing).unwrap(),
        serde_json::to_string(&changed).unwrap(),
    );
    std::fs::write(fixture.repo.dits_dir().join("stash.json"), json).unwrap();

    fixture.repo.stash_pop(0).unwrap();

    assert_eq!(fixture.read("clip.bin"), media(2, 1_000));
    assert_eq!(fixture.read("other.bin"), media(5, 900));
    assert_eq!(fixture.status().modified, ["clip.bin"]);
}
