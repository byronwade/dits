//! The index, branches, and linked working trees.

use std::fs;

use dits::store::{RepoError, Repository};

use crate::support::{media, Fixture};

fn committed() -> Fixture {
    let fixture = Fixture::new();
    fixture.write("notes.txt", "notes");
    fixture.write("media/take1.bin", media(1, 900));
    fixture.write("media/take2.bin", media(2, 900));
    fixture.commit("first");
    fixture
}

#[test]
fn a_missing_index_does_not_delete_files_from_the_next_commit() {
    let fixture = committed();
    fs::remove_file(fixture.path(".dits/index")).unwrap();
    let repo = Repository::open(fixture.temp.path()).unwrap();
    assert_eq!(repo.load_index_read_only().unwrap().entries.len(), 3);
    fixture.write("notes.txt", "changed");
    repo.add("notes.txt").unwrap();
    let commit = repo.commit("second").unwrap();
    assert_eq!(repo.manifest_of(&commit.hash).unwrap().len(), 3);
}

#[test]
fn a_damaged_index_is_set_aside_and_rebuilt() {
    let fixture = committed();
    for round in 1..=2 {
        fs::write(fixture.path(".dits/index"), "{ cut off").unwrap();
        let repo = Repository::open(fixture.temp.path()).unwrap();
        // Looking must not change anything.
        assert!(repo.load_index_read_only().is_err());
        assert_eq!(repo.load_index().unwrap().entries.len(), 3);
        let kept = fs::read_dir(repo.dits_dir())
            .unwrap()
            .filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                name.to_string_lossy().starts_with("damaged-index")
            })
            .count();
        assert_eq!(kept, round, "an earlier copy was overwritten");
        fixture.write("notes.txt", format!("round {round}"));
        repo.add("notes.txt").unwrap();
        let commit = repo.commit("next").unwrap();
        assert_eq!(repo.manifest_of(&commit.hash).unwrap().len(), 3);
    }
}

#[test]
fn a_branch_moved_from_outside_is_not_undone() {
    let fixture = committed();
    let first = fixture.head();
    let second = fixture.commit_file("media/take3.bin", media(3, 900));
    // A fetch or another tool moves the branch under the index.
    fixture.repo.move_branch("main", &first, "moved").unwrap();
    let status = fixture.status();
    assert_eq!(status.staged_new, ["media/take3.bin"]);
    assert_eq!(status.modified, [""; 0]);
    fixture.repo.move_branch("main", &second, "moved").unwrap();
    fixture.assert_clean();
}

#[test]
fn a_missing_head_is_not_guessed() {
    let fixture = committed();
    fs::remove_file(fixture.path(".dits/HEAD")).unwrap();
    assert!(fixture.repo.status().is_err());
    assert!(fixture.repo.commit("lost").is_err());
}

#[test]
fn a_branch_is_not_moved_by_creating_it_again() {
    let fixture = committed();
    fixture.branch("edit");
    fixture.switch("edit");
    let work = fixture.commit_file("cut.bin", media(5, 900));
    fixture.switch("main");
    for name in ["edit", "main"] {
        assert!(matches!(fixture.repo.create_branch(name), Err(RepoError::BranchExists(_))));
    }
    for name in ["HEAD", "-f", "a..b", "with space"] {
        assert!(fixture.repo.create_branch(name).is_err(), "{name}");
    }
    assert_eq!(fixture.repo.find_revision("edit").unwrap(), work);
}

#[test]
fn deleting_a_branch_protects_its_commits() {
    let fixture = committed();
    fixture.branch("merged");
    fixture.branch("edit");
    fixture.switch("edit");
    fixture.commit_file("cut.bin", media(5, 900));
    assert!(matches!(fixture.repo.delete_branch("edit"), Err(RepoError::BranchInUse { .. })));
    fixture.switch("main");
    assert!(fixture.repo.delete_merged_branch("merged").unwrap());
    assert!(!fixture.repo.delete_merged_branch("merged").unwrap());
    assert!(matches!(fixture.repo.delete_merged_branch("edit"), Err(RepoError::NotMerged(_))));
    assert!(fixture.repo.delete_branch("edit").unwrap());
}

#[test]
fn an_empty_repository_can_be_used_and_left() {
    let fixture = Fixture::new();
    assert!(fixture.status().is_clean());
    assert!(matches!(fixture.repo.create_branch("x"), Err(RepoError::NoCommits)));
    fixture.repo.checkout_branch("main").unwrap();
    assert!(fixture.repo.log(5).unwrap().is_empty());
}

/// Register `folder` as a second working tree the way `dits worktree add` does.
fn link(fixture: &Fixture, folder: &std::path::Path, name: &str, branch: &str) -> Repository {
    let state = fixture.repo.dits_dir().join("worktrees").join(name);
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("HEAD"), format!("ref: refs/heads/{branch}\n")).unwrap();
    fs::write(state.join("gitdir"), format!("{}\n", folder.join(".dits").display())).unwrap();
    fs::write(folder.join(".dits"), format!("gitdir: {}\n", state.display())).unwrap();
    let repo = Repository::open(folder).unwrap();
    // An empty index next to an existing commit means: nothing checked out yet.
    let head = repo.head().unwrap().unwrap();
    repo.move_worktree_to(&head, dits::store::OverwritePolicy::Preserve)
        .unwrap();
    repo
}

#[test]
fn linked_working_trees_have_their_own_head_and_index() {
    let fixture = committed();
    fixture.branch("feature");
    let folder = tempfile::tempdir().unwrap();
    let linked = link(&fixture, folder.path(), "feature-tree", "feature");

    assert_eq!(fs::read(folder.path().join("media/take1.bin")).unwrap(), media(1, 900));
    assert_eq!(linked.current_branch().unwrap().as_deref(), Some("feature"));
    fs::write(folder.path().join("notes.txt"), "from the second tree").unwrap();
    linked.add("notes.txt").unwrap();
    // Staging there does not affect the first tree.
    fixture.assert_clean();
    let commit = linked.commit("second tree").unwrap();
    assert_eq!(fixture.repo.find_revision("feature").unwrap(), commit.hash);
    assert_ne!(fixture.head(), commit.hash);
    fixture.assert_clean();
    assert!(linked.status().unwrap().is_clean());

    // One branch cannot be checked out twice, or deleted while in use.
    assert!(matches!(fixture.repo.checkout_branch("feature"), Err(RepoError::BranchInUse { .. })));
    assert!(matches!(fixture.repo.delete_branch("feature"), Err(RepoError::BranchInUse { .. })));
    assert_eq!(fixture.repo.working_trees().unwrap().len(), 2);
}

#[test]
fn a_copied_link_does_not_reach_the_repository() {
    let fixture = committed();
    fixture.branch("feature");
    let folder = tempfile::tempdir().unwrap();
    link(&fixture, folder.path(), "feature-tree", "feature");
    let copy = tempfile::tempdir().unwrap();
    fs::copy(folder.path().join(".dits"), copy.path().join(".dits")).unwrap();
    assert!(matches!(Repository::open(copy.path()), Err(RepoError::BrokenWorktree { .. })));
}

#[test]
fn a_sparse_checkout_does_not_delete_what_it_leaves_out() {
    let fixture = committed();
    fs::create_dir_all(fixture.path(".dits/info")).unwrap();
    fs::write(fixture.path(".dits/info/sparse-checkout"), "/notes.txt\n").unwrap();
    fixture.remove("media");
    let repo = Repository::open(fixture.temp.path()).unwrap();

    assert!(repo.status().unwrap().is_clean());
    fixture.write("notes.txt", "changed");
    repo.add(".").unwrap();
    let commit = repo.commit("only notes").unwrap();
    assert_eq!(repo.manifest_of(&commit.hash).unwrap().len(), 3);
    repo.checkout(&commit.hash).unwrap();
    assert!(!fixture.exists("media"));
}

#[test]
fn the_embedded_text_store_works_without_its_empty_folders() {
    let fixture = committed();
    let git = fixture.path(".dits/objects/git");
    // Copying a repository with a tool that skips empty folders.
    for folder in ["refs/heads", "refs/tags", "refs", "objects/info", "objects/pack"] {
        let _ = fs::remove_dir(git.join(folder));
    }
    assert!(!git.join("refs").exists());

    let read_only = Repository::open_read_only(fixture.temp.path()).unwrap();
    let head = read_only.head().unwrap().unwrap();
    let tree = read_only.manifest_of(&head).unwrap();
    let notes = read_only
        .reconstruct_entry_bytes(tree.get("notes.txt").unwrap())
        .unwrap();
    assert_eq!(notes, b"notes");
    assert!(!git.join("refs").exists(), "read-only access changed the store");

    let repo = Repository::open(fixture.temp.path()).unwrap();
    fixture.write("notes.txt", "changed");
    repo.add("notes.txt").unwrap();
    repo.commit("second").unwrap();
}
