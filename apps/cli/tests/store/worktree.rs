//! Moving the working tree between commits.

use std::fs;

use dits::{
    core::FileMode,
    store::{OverwritePolicy, OverwriteReason, RepoError},
};

use crate::support::{media, Fixture};

/// `main` and `feature` differ in `shared.bin`, `only-main.bin`, and
/// `only-feature.bin`. `same.bin` is identical. `main` is checked out.
fn two_branches() -> Fixture {
    let fixture = Fixture::new();
    fixture.write("same.bin", media(1, 5_000));
    fixture.commit_file("shared.bin", media(2, 5_000));
    fixture.branch("feature");
    fixture.write("only-main.bin", media(3, 100));
    fixture.commit_file("shared.bin", media(4, 5_000));
    fixture.switch("feature");
    fixture.write("only-feature.bin", media(5, 100));
    fixture.commit_file("shared.bin", media(6, 6_000));
    fixture.switch("main");
    fixture
}

fn refused(fixture: &Fixture, branch: &str) -> Vec<(String, OverwriteReason)> {
    let before = fixture.snapshot();
    let error = fixture.repo.checkout_branch(branch).unwrap_err();
    assert_eq!(fixture.snapshot(), before, "a refused switch changed something");
    match error {
        RepoError::WouldOverwrite(conflicts) => conflicts
            .into_iter()
            .map(|conflict| (conflict.path, conflict.reason))
            .collect(),
        other => panic!("{other}"),
    }
}

#[test]
fn switching_changes_only_what_differs() {
    let fixture = two_branches();
    let before = fs::metadata(fixture.path("same.bin")).unwrap();

    let result = fixture.repo.checkout_branch("feature").unwrap();

    assert_eq!((result.files_restored, result.files_removed), (2, 1));
    assert_eq!(result.bytes_restored, 6_100);
    assert_eq!(fixture.read("shared.bin"), media(6, 6_000));
    assert!(fixture.exists("only-feature.bin") && !fixture.exists("only-main.bin"));
    assert_eq!(
        fs::metadata(fixture.path("same.bin"))
            .unwrap()
            .modified()
            .unwrap(),
        before.modified().unwrap()
    );
    fixture.assert_clean();
    assert!(fixture.is_on_branch("feature"));
}

#[test]
fn edits_to_files_that_do_not_differ_survive_a_switch() {
    let fixture = two_branches();
    fixture.write("same.bin", media(7, 5_000));
    fixture.write("notes.txt", "untracked");

    fixture.switch("feature");

    assert_eq!(fixture.read("same.bin"), media(7, 5_000));
    assert_eq!(fixture.status().modified, ["same.bin"]);
    assert_eq!(fixture.status().untracked, ["notes.txt"]);
}

#[test]
fn staged_versions_of_files_that_do_not_differ_survive_a_switch() {
    let fixture = two_branches();
    fixture.write("same.bin", media(7, 5_000));
    fixture.write("added.bin", media(8, 50));
    fixture.add(".");

    fixture.switch("feature");

    let status = fixture.status();
    assert_eq!(status.staged_modified, ["same.bin"]);
    assert_eq!(status.staged_new, ["added.bin"]);
    assert_eq!(status.modified, [""; 0]);
}

#[test]
fn an_edited_file_is_not_overwritten() {
    let fixture = two_branches();
    fixture.write("shared.bin", media(9, 5_000));
    let expected = [("shared.bin".to_string(), OverwriteReason::Modified)];
    assert_eq!(refused(&fixture, "feature"), expected);
    assert!(fixture.is_on_branch("main"));
}

#[test]
fn an_edited_file_is_not_deleted() {
    let fixture = two_branches();
    fixture.write("only-main.bin", media(9, 100));
    let expected = [("only-main.bin".to_string(), OverwriteReason::Modified)];
    assert_eq!(refused(&fixture, "feature"), expected);
}

#[test]
fn a_staged_version_is_not_dropped() {
    let fixture = two_branches();
    fixture.write("shared.bin", media(9, 5_000));
    fixture.add(".");
    let expected = [("shared.bin".to_string(), OverwriteReason::Staged)];
    assert_eq!(refused(&fixture, "feature"), expected);
}

#[test]
fn an_untracked_file_is_not_overwritten_unless_it_is_identical() {
    let fixture = two_branches();
    fixture.write("only-feature.bin", media(9, 100));
    let expected = [("only-feature.bin".to_string(), OverwriteReason::Untracked)];
    assert_eq!(refused(&fixture, "feature"), expected);

    fixture.write("only-feature.bin", media(5, 100));
    fixture.switch("feature");
    fixture.assert_clean();
}

#[test]
fn an_untracked_folder_is_not_replaced_by_a_file() {
    let fixture = two_branches();
    fixture.write("only-feature.bin/precious.txt", "keep me");
    let expected = [("only-feature.bin".to_string(), OverwriteReason::Obstructed)];
    assert_eq!(refused(&fixture, "feature"), expected);

    // Not even when local changes may be discarded.
    let discard = OverwritePolicy::Discard;
    assert!(fixture
        .repo
        .checkout_branch_with("feature", discard)
        .is_err());
    assert_eq!(fixture.text("only-feature.bin/precious.txt"), "keep me");
}

#[test]
fn local_changes_can_be_discarded_explicitly() {
    let fixture = two_branches();
    fixture.write("shared.bin", media(9, 5_000));
    fixture.write("only-main.bin", media(9, 100));
    fixture.write("only-feature.bin", media(9, 100));
    fixture.write("same.bin", media(9, 5_000));
    fixture.write("notes.txt", "untracked");
    fixture.add("shared.bin");

    let discard = OverwritePolicy::Discard;
    fixture
        .repo
        .checkout_branch_with("feature", discard)
        .unwrap();

    assert_eq!(fixture.read("same.bin"), media(1, 5_000));
    assert_eq!(fixture.read("shared.bin"), media(6, 6_000));
    assert!(fixture.status().is_clean());
    assert_eq!(fixture.text("notes.txt"), "untracked");
}

#[test]
fn a_file_that_was_deleted_by_accident_comes_back() {
    let fixture = two_branches();
    fixture.remove("same.bin");
    fixture.switch("feature");
    assert_eq!(fixture.read("same.bin"), media(1, 5_000));
    fixture.assert_clean();
}

#[test]
fn a_staged_deletion_survives_a_switch() {
    let fixture = two_branches();
    fixture.remove("same.bin");
    fixture.add(".");
    fixture.switch("feature");
    assert!(!fixture.exists("same.bin"));
    assert_eq!(fixture.status().staged_deleted, ["same.bin"]);
}

#[test]
fn a_damaged_version_stops_the_switch_before_anything_changes() {
    let fixture = two_branches();
    let tree = fixture
        .repo
        .manifest_of(&fixture.repo.find_revision("feature").unwrap())
        .unwrap();
    let hex = tree.get("shared.bin").unwrap().chunks[0].hash.to_hex();
    let object = format!("objects/chunks/{}/{}", &hex[..2], &hex[2..]);
    fs::remove_file(fixture.repo.dits_dir().join(object)).unwrap();

    let before = fixture.snapshot();
    let error = fixture.repo.checkout_branch("feature").unwrap_err();
    assert!(
        matches!(&error, RepoError::Unrestorable { path, .. } if path == "shared.bin"),
        "{error}"
    );
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn emptied_folders_go_and_folders_with_other_content_stay() {
    let fixture = Fixture::new();
    fixture.commit_file("base.txt", "base");
    fixture.branch("bare");
    fixture.write("deep/er/gone.bin", media(1, 10));
    fixture.commit_file("mixed/gone.bin", media(2, 10));
    fixture.write("mixed/mine.txt", "untracked");

    fixture.switch("bare");

    assert!(!fixture.exists("deep"));
    assert_eq!(fixture.text("mixed/mine.txt"), "untracked");
}

#[test]
fn a_name_can_change_between_file_and_folder() {
    let fixture = Fixture::new();
    fixture.commit_file("shot", media(1, 500));
    fixture.branch("file");
    fixture.remove("shot");
    fixture.write("shot/a.exr", media(2, 500));
    fixture.commit_file("shot/b.exr", media(3, 500));

    fixture.switch("file");
    assert_eq!(fixture.read("shot"), media(1, 500));
    fixture.assert_clean();

    fixture.switch("main");
    assert_eq!(fixture.read("shot/a.exr"), media(2, 500));
    fixture.assert_clean();
}

#[test]
fn a_file_that_became_a_folder_does_not_block_leaving_the_commit() {
    let fixture = Fixture::new();
    fixture.commit_file("base.txt", "base");
    fixture.branch("other");
    fixture.commit_file("shot", media(1, 500));
    fixture.remove("shot");
    fixture.write("shot/new.exr", media(2, 500));

    fixture.switch("other");

    assert_eq!(fixture.read("shot/new.exr"), media(2, 500));
    assert_eq!(fixture.status().untracked, ["shot/new.exr"]);
}

#[test]
fn partial_files_of_an_interrupted_command_are_reported_and_removed() {
    let fixture = two_branches();
    let name = format!(".{}.dits.tmp", "0123456789abcdef".repeat(2));
    fixture.write(&name, "partial");

    let status = fixture.status();
    assert_eq!(status.leftovers, [name.as_str()]);
    assert_eq!(status.untracked, [""; 0]);
    assert_eq!(fixture.repo.add(".").unwrap().files_staged, 0);

    fixture.switch("feature");
    assert!(!fixture.exists(&name));
}

#[test]
fn repository_metadata_in_a_commit_is_never_written() {
    let fixture = Fixture::new();
    fixture.commit_file("clip.bin", media(1, 100));
    let hook = fixture.stored("sub/.git/hooks/post-checkout", b"#!/bin/sh\necho pwned\n");
    let spelled = fixture.stored(".GIT/config", b"[core]");
    let clip = fixture.stored("clip.bin", &media(2, 100));
    let crafted = fixture.craft_commit([hook, spelled, clip]);

    fixture.repo.checkout(&crafted).unwrap();

    assert_eq!(fixture.read("clip.bin"), media(2, 100));
    assert!(!fixture.exists("sub") && !fixture.exists(".GIT"));
    // The missing files are not a change the user has to deal with ...
    fixture.assert_clean();
    // ... and the next add stops tracking them.
    assert_eq!(fixture.repo.add(".").unwrap().files_deleted, 2);

    // Leaving the commit does not delete a real repository in the same place.
    fixture.write("sub/.git/hooks/post-checkout", "mine");
    fixture
        .repo
        .checkout_branch_with("main", OverwritePolicy::Discard)
        .unwrap();
    assert_eq!(fixture.text("sub/.git/hooks/post-checkout"), "mine");
}

#[test]
fn a_tree_with_a_file_and_a_folder_of_the_same_name_is_refused() {
    let fixture = Fixture::new();
    fixture.commit_file("clip.bin", media(1, 100));
    let json = {
        // Such trees cannot be stored any more, so write one the way an old
        // version would have.
        let file = fixture.stored("a", b"file");
        let below = fixture.stored("a/b", b"below");
        let mut tree = dits::core::Manifest::new();
        tree.add(file);
        tree.add(below);
        assert!(fixture.repo.objects().store_manifest(&tree).is_err());
        tree.to_json()
    };
    let hash = dits::core::Hasher::hash(json.as_bytes());
    let hex = hash.to_hex();
    let folder = fixture
        .repo
        .dits_dir()
        .join("objects/manifests")
        .join(&hex[..2]);
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join(&hex[2..]), json).unwrap();
    let author = dits::core::Author::new("Old", "old@example.com");
    let commit = dits::core::Commit::new(Some(fixture.head()), hash, "old", author);
    fixture.repo.objects().store_commit(&commit).unwrap();

    let before = fixture.snapshot();
    let error = fixture.repo.checkout(&commit.hash).unwrap_err();
    assert!(error.to_string().contains("both a file and a folder"), "{error}");
    assert_eq!(fixture.snapshot(), before);
}

#[cfg(unix)]
#[test]
fn the_executable_bit_is_the_only_mode_that_counts() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let set_mode = |mode| {
        fs::set_permissions(fixture.path("render.sh"), fs::Permissions::from_mode(mode)).unwrap()
    };
    let mode = || {
        fs::metadata(fixture.path("render.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    fixture.write("render.sh", "#!/bin/sh\n");
    set_mode(0o600);
    fixture.commit("private file");
    fixture.branch("plain");

    set_mode(0o664);
    fixture.assert_clean();
    set_mode(0o755);
    assert_eq!(fixture.status().modified, ["render.sh"]);
    let script = fixture.commit("make it executable");
    let tree = fixture.repo.manifest_of(&script).unwrap();
    assert_eq!(tree.get("render.sh").unwrap().mode, FileMode::Executable);

    fixture.switch("plain");
    assert_eq!(mode() & 0o111, 0);
    fixture.assert_clean();
    fixture.switch("main");
    assert_eq!(mode() & 0o111, 0o111);
    fixture.assert_clean();

    // Changing only the mode locally protects the file like any other edit.
    set_mode(0o644);
    fixture.branch("same");
    fixture.switch("same");
    assert_eq!(mode(), 0o644);
}

#[cfg(unix)]
#[test]
fn a_symbolic_link_in_place_of_a_file_is_not_followed_or_dropped() {
    use std::os::unix::fs::symlink;

    let fixture = two_branches();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("target.bin");
    fs::write(&target, "outside").unwrap();
    fixture.remove("shared.bin");
    symlink(&target, fixture.path("shared.bin")).unwrap();

    let expected = [("shared.bin".to_string(), OverwriteReason::Obstructed)];
    assert_eq!(refused(&fixture, "feature"), expected);

    let discard = OverwritePolicy::Discard;
    fixture
        .repo
        .checkout_branch_with("feature", discard)
        .unwrap();
    assert_eq!(fixture.read("shared.bin"), media(6, 6_000));
    assert_eq!(fs::read(&target).unwrap(), b"outside");
}

#[test]
fn checking_out_the_same_commit_twice_reads_nothing_back() {
    let fixture = two_branches();
    fixture.switch("feature");
    let result = fixture.repo.checkout_branch("feature").unwrap();
    assert_eq!((result.files_restored, result.files_removed), (0, 0));
    assert!(fixture.is_on_branch("feature"));
}

#[cfg(unix)]
#[test]
fn checkout_writes_only_the_different_bytes_even_across_a_window() {
    use std::os::unix::fs::MetadataExt;
    let f = Fixture::new();
    let old = media(80, (4 << 20) + 120);
    let mut new = old.clone();
    for at in [0, (4 << 20) - 2, (4 << 20) - 1, 4 << 20, (4 << 20) + 1, new.len() - 1] {
        new[at] ^= 127;
    }
    let base = f.commit_file("take.raw", &old);
    f.branch("base");
    f.commit_file("take.raw", &new);
    let inode = || fs::metadata(f.path("take.raw")).unwrap().ino();
    let prior = inode();
    let result = f.repo.checkout_branch("base").unwrap();
    assert_eq!((result.files_patched, result.bytes_patched), (1, 6));
    assert_eq!(result.files_restored, 1);
    assert_eq!(result.bytes_restored, old.len() as u64);
    assert_eq!(inode(), prior);
    assert!(f.read("take.raw") == old);
    f.assert_clean();
    f.switch("main");
    assert!(f.read("take.raw") == new);
    assert_eq!(inode(), prior);
    assert_eq!(f.repo.restore_in_place("take.raw", Some(base)).unwrap(), 6);
    assert_eq!(inode(), prior);
    assert!(f.read("take.raw") == old);
    assert_eq!(f.status().modified, vec!["take.raw"]);
}

#[cfg(unix)]
#[test]
fn never_patch_hard_links_and_never_replace_a_file_on_strict_restore() {
    use std::os::unix::fs::MetadataExt;
    let f = Fixture::new();
    let old = media(1, 5000);
    let mut new = old.clone();
    new[80] ^= 1;
    let base = f.commit_file("take.raw", &old);
    f.branch("base");
    f.commit_file("take.raw", &new);
    fs::hard_link(f.path("take.raw"), f.path("linked.bin")).unwrap();
    let inode = || fs::metadata(f.path("take.raw")).unwrap().ino();
    let prior = inode();
    assert!(f.repo.restore_in_place("take.raw", Some(base)).is_err());
    assert_eq!(inode(), prior);
    let result = f.repo.checkout_branch("base").unwrap();
    assert_eq!(result.files_patched, 0);
    assert!(f.read("linked.bin") == new);
    assert_ne!(inode(), prior);
    let dense = media(3, 5000);
    f.write("take.raw", &dense);
    let prior = inode();
    assert!(f.repo.restore_in_place("take.raw", Some(base)).is_err());
    assert!(f.read("take.raw") == dense);
    assert_eq!(inode(), prior);
    f.write("take.raw", "wrong length");
    assert!(f.repo.restore_in_place("take.raw", Some(base)).is_err());
    assert_eq!(f.text("take.raw"), "wrong length");
}

#[cfg(unix)]
#[test]
fn streaming_dense_restore_writes_only_changed_bytes_and_requires_the_exact_basis() {
    use std::os::unix::fs::MetadataExt;

    use assert_cmd::Command;
    use dits_core::recipe::{Edit, Transform};
    let f = super::support::Fixture::new();
    let path = f.path("master.raw");
    let mut raw = vec![42; (12 << 20) + 120];
    raw[10..5000].fill(255);
    let base = f.commit_file("master.raw", &raw);
    let mut edit = Edit::source(
        f.repo.load_commit(&base).unwrap().manifest,
        "master.raw".into(),
        raw.len() as u64,
    );
    edit.transform = Transform::Add { delta: 7, period: 120, active: 100 };
    let (changed, _) = f
        .repo
        .commit_edit(base, "light", edit, "large change")
        .unwrap();
    let expected: Vec<u8> = raw
        .iter()
        .enumerate()
        .map(|(i, &v)| {
            if i % 120 < 100 {
                v.saturating_add(7)
            } else {
                v
            }
        })
        .collect();
    let count = expected.iter().zip(&raw).filter(|(x, y)| x != y).count() as u64;
    assert!(count > 8 << 20);
    let inode = path.metadata().unwrap().ino();
    let index = f.read(".dits/index");
    assert!(f
        .repo
        .restore_in_place("master.raw", Some(changed.hash))
        .is_err());
    let (n, journal) = f
        .repo
        .restore_streaming("master.raw", base, changed.hash)
        .unwrap();
    assert_eq!((n, journal), (count, 172));
    assert_eq!(path.metadata().unwrap().ino(), inode);
    assert!(f.read("master.raw") == expected);
    assert!(f
        .repo
        .restore_streaming("master.raw", base, changed.hash)
        .is_err());
    let mut dirty = expected.clone();
    dirty[9000] = 133;
    f.write("master.raw", &dirty);
    assert!(f
        .repo
        .restore_streaming("master.raw", changed.hash, base)
        .is_err());
    assert!(f.read("master.raw") == dirty);
    f.write("master.raw", &expected);
    Command::cargo_bin("dits")
        .unwrap()
        .current_dir(f.temp.path())
        .args([
            "restore",
            "--stream",
            "--basis",
            "light",
            "--in-place",
            "--source",
            "main",
            "master.raw",
        ])
        .assert()
        .success();
    assert!(f.read("master.raw") == raw);
    assert_eq!(f.read(".dits/index"), index);
    assert_eq!(path.metadata().unwrap().ino(), inode);
    assert_eq!(f.head(), base);
    assert!(f.repo.recover_updates().unwrap().is_empty());
}
