use std::fs;

use dits::store::Repository;
use serde_json::Value;

use super::support::Project;

fn record() -> Project {
    let p = Project::new();
    p.write("movie.raw", (0..4096).map(|n| (n % 256) as u8).collect::<Vec<_>>());
    p.write("keep.txt", "same\n");
    p.ok(&["add", "."]);
    p.ok(&["commit", "-m", "original"]);
    p
}

fn grade(p: &Project, branch: &str, delta: &str, window: &str) {
    p.ok(&[
        "edit",
        "movie.raw",
        "-b",
        branch,
        "--brightness",
        delta,
        "--layout",
        "gray8",
        "--within",
        window,
    ]);
}

#[test]
fn disjoint_recipes_reuse_each_immutable_body_in_a_two_parent_commit() {
    let p = record();
    let before = fs::read(p.path("movie.raw")).unwrap();
    grade(&p, "intro", "9", "0:512");
    grade(&p, "outro", "-17", "3500:596");
    let status = p.ok(&["status"]);
    let args = ["combine", "movie.raw", "--left", "intro", "--right", "outro", "--json"];
    let preview: Value =
        serde_json::from_str(&p.ok(&[&args[..], &["--dry-run"]].concat())).unwrap();
    assert_eq!(preview["accepted"], true);
    assert_eq!(preview["comparison"]["shared_units"], 0);
    assert!(preview["commit"].is_null());
    let result: Value = serde_json::from_str(&p.ok(&[&args[..], &["-b", "mix"]].concat())).unwrap();
    assert_eq!(result["recipe_bytes"], 96);
    assert!(result["blake3"].is_string());
    assert_eq!(status, p.ok(&["status"]));
    let repo = Repository::open_read_only(&p.path(".")).unwrap();
    let tip = repo.find_revision("mix").unwrap();
    assert_eq!(
        repo.load_commit(&tip).unwrap().all_parents(),
        vec![repo.find_revision("intro").unwrap(), repo.find_revision("outro").unwrap()]
    );
    let tree = repo.manifest_of(&tip).unwrap();
    assert!(tree.contains("keep.txt"));
    let mut wanted = before.clone();
    for b in &mut wanted[..512] {
        *b = b.saturating_add(9);
    }
    for b in &mut wanted[3500..] {
        *b = b.saturating_sub(17);
    }
    assert!(
        repo.reconstruct_entry_bytes(tree.get("movie.raw").unwrap())
            .unwrap()
            == wanted
    );
    assert!(fs::read(p.path("movie.raw")).unwrap() == before);
    assert!(repo.reachable().unwrap().problems.is_empty());
    p.fails(&[&args[..], &["-b", "mix"]].concat());
    assert_eq!(repo.find_revision("mix").unwrap(), tip);
}

#[test]
fn conflicts_are_explicit_and_an_order_sensitive_merge_never_publishes() {
    let p = record();
    grade(&p, "a", "14", "0:512");
    grade(&p, "b", "8", "128:384");
    grade(&p, "c", "-18", "0:512");
    grade(&p, "same", "14", "0:512");
    let args = ["combine", "movie.raw", "--left", "a", "--right"];
    p.fails(&[&args[..], &["b", "-b", "unsafe"]].concat());
    p.fails(&[&args[..], &["c", "--commute", "-b", "clipped"]].concat());
    let report: Value =
        serde_json::from_str(&p.ok(&[&args[..], &["c", "--dry-run", "--json"]].concat())).unwrap();
    assert_eq!(report["accepted"], false);
    assert_eq!(report["comparison"]["order_conflicts"], 64);
    assert_eq!(report["comparison"]["first_order_conflict"], 0);
    p.ok(&[&args[..], &["b", "-b", "overlap", "--commute"]].concat());
    p.ok(&[&args[..], &["same", "-b", "once"]].concat());
    let repo = Repository::open_read_only(&p.path(".")).unwrap();
    for name in ["unsafe", "clipped"] {
        assert!(!repo.branch_exists(name).unwrap());
    }
    let bytes = |name| {
        repo.reconstruct_entry_bytes(
            repo.manifest_of(&repo.find_revision(name).unwrap())
                .unwrap()
                .get("movie.raw")
                .unwrap(),
        )
        .unwrap()
    };
    assert_eq!(bytes("a"), bytes("once"));
    let mut expected = bytes("a");
    for b in &mut expected[128..512] {
        *b = b.saturating_add(8);
    }
    assert_eq!(bytes("overlap"), expected);
}

#[test]
fn refuse_non_siblings_length_changes_or_silent_loss_of_another_file() {
    let p = record();
    grade(&p, "left", "2", "0:128");
    p.ok(&["edit", "movie.raw", "-b", "cut", "--start", "2"]);
    p.ok(&["edit", "movie.raw", "--from", "left", "-b", "later", "--start", "10"]);
    p.write("new.txt", "important\n");
    p.ok(&["add", "new.txt"]);
    p.ok(&["commit", "-m", "an unrelated change"]);
    for right in ["cut", "later", "main"] {
        p.fails(&["combine", "movie.raw", "--left", "left", "--right", right, "-b", "bad"]);
        assert!(!p.path(".dits/refs/heads/bad").exists());
    }
    assert_eq!(p.read("new.txt"), "important\n");
}
