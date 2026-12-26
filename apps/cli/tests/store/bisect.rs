use assert_cmd::Command;
use dits::{core::Hash, store::Repository};

use super::support::Fixture;

fn history(n: u32) -> (Fixture, Vec<Hash>) {
    let repo = Fixture::new();
    let versions = (0..=n)
        .map(|i| repo.commit_file("clip.raw", i.to_le_bytes()))
        .collect();
    (repo, versions)
}

#[test]
fn every_transition_shrinks_the_interval_without_touching_the_master() {
    let (f, history) = history(17);
    f.write("clip.raw", "local changes");
    f.write("draft", "in index");
    f.add("draft");
    let initial = f.read(".dits/index");
    for boundary in 1..history.len() {
        f.repo.bisect_start(true).unwrap();
        f.repo.bisect_mark(false, None).unwrap();
        let mut status = f
            .repo
            .bisect_mark(true, Some(&history[0].to_hex()))
            .unwrap();
        assert_eq!(status.candidates, 17);
        while let Some(next) = status.next {
            let i = history.iter().position(|&h| h == next).unwrap();
            let previous = status.candidates;
            status = f.repo.bisect_mark(i < boundary, None).unwrap();
            assert!(status.candidates <= previous.div_ceil(2));
        }
        assert_eq!(status.result(), Some(history[boundary]));
        assert!(status.tested <= 5);
        assert!(f.repo.bisect_mark(true, None).is_err());
        f.repo.bisect_reset().unwrap();
        assert_eq!(f.head(), history[17]);
        assert_eq!(f.repo.current_branch().unwrap().as_deref(), Some("main"));
        assert_eq!(f.read(".dits/index"), initial);
        assert_eq!(f.text("clip.raw"), "local changes");
    }
}

#[test]
fn checkout_refusals_keep_the_search_recoverable_and_restore_a_detached_checkout() {
    let (f, h) = history(8);
    f.repo.checkout(&h[1]).unwrap();
    f.repo.bisect_start(false).unwrap();
    f.repo.bisect_mark(true, Some(&h[0].to_hex())).unwrap();
    let status = f.repo.bisect_mark(false, Some("main")).unwrap();
    assert_eq!(status.next, Some(h[4]));
    assert_eq!(f.head(), h[4]);
    let original_state = f.read(".dits/BISECT");
    f.write("clip.raw", "work in progress");
    assert!(f.repo.bisect_mark(true, None).is_err());
    assert!(f.repo.bisect_reset().is_err());
    assert_eq!(f.read(".dits/BISECT"), original_state);
    assert_eq!(f.text("clip.raw"), "work in progress");
    f.write("clip.raw", 4u32.to_le_bytes());
    f.repo.checkout(&h[3]).unwrap();
    assert!(f.repo.bisect_mark(false, None).is_err());
    f.repo.bisect_resume().unwrap();
    assert_eq!(f.head(), h[4]);
    f.repo.bisect_reset().unwrap();
    assert_eq!(f.repo.current_branch().unwrap(), None);
    assert_eq!(f.head(), h[1]);
    assert_eq!(f.read("clip.raw"), 1u32.to_le_bytes());
    assert!(!f.exists(".dits/BISECT"));
}

#[test]
fn reject_disjoint_reversed_duplicate_and_unknown_bounds_and_keep_the_final_bad_commit() {
    let (f, h) = history(6);
    f.repo.checkout(&h[1]).unwrap();
    let side = f.commit_file("side", "a different line");
    f.switch("main");
    f.repo.bisect_start(false).unwrap();
    assert!(f.repo.bisect_start(false).is_err());
    f.repo.bisect_mark(false, Some(&h[4].to_hex())).unwrap();
    let saved = f.read(".dits/BISECT");
    for wrong in ["unknown", &side.to_hex(), &h[4].to_hex(), "main"] {
        assert!(f.repo.bisect_mark(true, Some(wrong)).is_err());
        assert_eq!(f.read(".dits/BISECT"), saved);
        assert_eq!(f.head(), h[6]);
    }
    let status = f.repo.bisect_mark(true, Some(&h[3].to_hex())).unwrap();
    assert_eq!(status.result(), Some(h[4]));
    assert_eq!(f.repo.bisect_reset().unwrap(), Some(h[6]));
    assert_eq!(f.repo.current_branch().unwrap().unwrap(), "main");
}

#[test]
fn sessions_and_reset_are_worktree_local_and_the_old_unsafe_format_can_only_reset() {
    let (f, h) = history(4);
    f.branch("other");
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("linked");
    f.repo
        .add_working_tree(&dest, Some("other"), false)
        .unwrap();
    let other = Repository::open(&dest).unwrap();
    other.bisect_start(true).unwrap();
    assert!(f.repo.bisect_status().unwrap().is_none());
    assert!(f.repo.remove_working_tree(&dest, false).is_err());
    other.bisect_reset().unwrap();
    f.repo.remove_working_tree(&dest, false).unwrap();
    let old = serde_json::json!({"original_head":h[1].to_hex(),"good":h[0],"bad":h[4],
        "commits":[h[3],h[2],h[1]],"good_commits":[],"bad_commits":[],"current":null});
    f.write(".dits/BISECT", old.to_string());
    assert!(f.repo.bisect_mark(true, None).is_err());
    assert!(f.repo.reachable().unwrap().problems.is_empty());
    f.repo.bisect_reset().unwrap();
    assert_eq!(f.read("clip.raw"), 1u32.to_le_bytes());
    assert_eq!(f.head(), h[1]);
    for value in ["null", "{}", "not-json", r#"{"version":3}"#] {
        f.write(".dits/BISECT", value);
        assert!(f.repo.bisect_start(false).is_err());
        assert!(f.repo.bisect_reset().is_err());
        assert_eq!(f.text(".dits/BISECT"), value);
    }
}

#[test]
fn virtual_cli_prints_a_machine_readable_id_and_cat_streams_the_candidate() {
    let (f, h) = history(8);
    let command = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_dits"))
            .current_dir(f.temp.path())
            .args(args)
            .assert()
    };
    command(&["bisect", "start", "--no-checkout"]).success();
    command(&["bisect", "good", &h[0].to_hex()]).success();
    command(&["bisect", "bad", "main"]).success();
    command(&["bisect", "current"])
        .success()
        .stdout(format!("{}\n", h[4]));
    command(&["cat", "clip.raw", "-s", &h[4].to_hex(), "--offset", "0", "--length", "1"])
        .success()
        .stdout(vec![4]);
    command(&["bisect", "bad"]).success();
    command(&["bisect", "good"]).success();
    command(&["bisect", "bad"]).success();
    command(&["bisect", "current"])
        .success()
        .stdout(format!("{}\n", h[3]));
    command(&["bisect", "reset"]).success();
    assert_eq!(f.head(), h[8]);
    assert_eq!(f.read("clip.raw"), 8u32.to_le_bytes());
}

#[cfg(unix)]
#[test]
fn reject_a_symlink_without_following_or_removing_it() {
    let (f, _) = history(2);
    f.repo.bisect_start(true).unwrap();
    let state = f.temp.path().join(".dits/BISECT");
    let other = f.temp.path().join("copy");
    std::fs::rename(&state, &other).unwrap();
    std::os::unix::fs::symlink(&other, &state).unwrap();
    assert!(f.repo.bisect_status().is_err());
    assert!(f.repo.bisect_reset().is_err());
    assert!(state.is_symlink());
    assert!(other.exists());
}

#[test]
fn detach_at_the_start_if_another_worktree_took_the_branch() {
    let (f, h) = history(4);
    f.repo.bisect_start(false).unwrap();
    f.repo.bisect_mark(false, None).unwrap();
    f.repo.bisect_mark(true, Some(&h[0].to_hex())).unwrap();
    assert_eq!(f.head(), h[2]);
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("linked");
    f.repo.add_working_tree(&dest, Some("main"), false).unwrap();
    f.repo.bisect_reset().unwrap();
    assert_eq!(f.head(), h[4]);
    assert_eq!(f.repo.current_branch().unwrap(), None);
    assert_eq!(f.read("clip.raw"), 4u32.to_le_bytes());
    let other = Repository::open(&dest).unwrap();
    assert_eq!(other.current_branch().unwrap().unwrap(), "main");
    assert_eq!(other.head().unwrap(), Some(h[4]));
}
