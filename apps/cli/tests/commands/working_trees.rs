use std::{fs, path::PathBuf};

use super::support::{run_in, Project};

fn admin(p: &Project, path: &str) -> PathBuf {
    let pointer = p.read(&format!("{path}/.dits"));
    PathBuf::from(pointer.trim().strip_prefix("gitdir: ").unwrap())
}

#[test]
fn relative_paths_checkout_the_selected_commit_and_keep_changes_separate() {
    let mut p = Project::new();
    p.commit_file("shots/clip.mov", "original", "one");
    p.ok(&["branch", "cut"]);
    p.commit_file("shots/clip.mov", "second", "two");
    p.write("shots/clip.mov", "staged");
    p.ok(&["add", "shots/clip.mov"]);
    p.write("shots/clip.mov", "unsaved");
    p.enter("temp");
    p.ok(&["worktree", "add", "../other", "--branch", "cut"]);
    assert_eq!(p.read("other/shots/clip.mov"), "original");
    let state = admin(&p, "other");
    assert!(state.is_absolute());
    assert_eq!(
        fs::read_to_string(state.join("gitdir")).unwrap().trim(),
        p.path("other/.dits")
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
    );
    let status = run_in(&p.path("other/shots"), &["status"]);
    assert!(status.success && status.text.contains("working tree clean"), "{}", status.text);
    p.ok(&["worktree", "add", "../fresh"]);
    assert_eq!(p.read("fresh/shots/clip.mov"), "second");
    assert_eq!(p.read("shots/clip.mov"), "unsaved");
    assert_eq!(p.hash("fresh"), p.hash("main"));
    p.fails(&["worktree", "add", "../third", "--branch", "cut"]);
    p.fails(&["worktree", "add", "../third", "--branch", "main", "--force"]);
    p.fails(&["worktree", "add", "../third", "--branch", "absent"]);
    assert!(!p.exists("third"));
    let out = run_in(&p.path("other"), &["worktree", "list"]);
    assert!(
        out.success && out.text.contains("refs/heads/cut") && out.text.contains("refs/heads/main")
    );
}

#[test]
fn force_never_overwrites_a_folder_and_never_removes_unsaved_or_ignored_files() {
    let p = Project::new();
    p.commit_file("shots/a.raw", "master", "commit");
    p.commit_file(".ditsignore", "*.cache\n", "ignore");
    p.write("busy/keep", "unrelated");
    p.fails(&["worktree", "add", "busy", "--force"]);
    p.fails(&["worktree", "add", ".dits/hidden"]);
    assert_eq!(p.read("busy/keep"), "unrelated");
    assert!(!p.exists(".dits/hidden"));
    fs::create_dir(p.path("clean")).unwrap();
    p.ok(&["worktree", "add", "clean", "--force"]);
    let state = admin(&p, "clean");
    for path in ["notes.cache", "scratch", "extra/raw", ".git/config"] {
        let full = p.path(&format!("clean/{path}"));
        p.write(&format!("clean/{path}"), "only copy");
        p.fails(&["worktree", "remove", "clean", "--force"]);
        assert!(state.is_dir());
        assert_eq!(fs::read_to_string(&full).unwrap(), "only copy");
        assert_eq!(p.read("clean/shots/a.raw"), "master");
        fs::remove_file(&full).unwrap();
        if path.contains('/') {
            fs::remove_dir(full.parent().unwrap()).unwrap();
        }
    }
    p.write("clean/shots/a.raw", "edit");
    p.fails(&["worktree", "remove", "clean", "--force"]);
    assert_eq!(p.read("clean/shots/a.raw"), "edit");
    assert!(run_in(&p.path("clean"), &["add", "shots/a.raw"]).success);
    p.write("clean/shots/a.raw", "master");
    p.fails(&["worktree", "remove", "clean", "--force"]);
    assert!(state.join("index").is_file());
    assert!(run_in(&p.path("clean"), &["add", "shots/a.raw"]).success);
    p.ok(&["worktree", "remove", "clean", "--force"]);
    assert!(!p.exists("clean") && !state.exists());
    assert_eq!(p.read("shots/a.raw"), "master");
    assert!(p.exists(".dits/refs/heads/clean"));
}

#[test]
fn locks_match_complete_paths_and_prune_preserves_absent_staging() {
    let p = Project::new();
    p.commit_file("m", "version", "base");
    p.ok(&["worktree", "add", "alpha/other"]);
    p.ok(&["branch", "two"]);
    p.ok(&["worktree", "add", "beta/other", "-b", "two"]);
    let first = admin(&p, "alpha/other");
    let second = admin(&p, "beta/other");
    assert_ne!(first, second);
    p.ok(&["worktree", "lock", "alpha/other"]);
    p.fails(&["worktree", "remove", "alpha/other", "--force"]);
    p.ok(&["worktree", "unlock", "beta/other"]);
    assert!(first.join("locked").is_file());
    fs::rename(p.path("alpha"), p.path("offline")).unwrap();
    p.ok(&["worktree", "prune"]);
    assert!(first.exists());
    fs::rename(p.path("offline"), p.path("alpha")).unwrap();
    p.ok(&["worktree", "unlock", "alpha/other"]);
    p.ok(&["worktree", "remove", "alpha/other"]);
    assert!(!first.exists() && !p.exists("alpha/other/.dits"));
    assert_eq!(p.read("alpha/other/m"), "version");
    p.write("beta/other/take", "uncommitted");
    assert!(run_in(&p.path("beta/other"), &["add", "take"]).success);
    fs::rename(p.path("beta"), p.path("offline")).unwrap();
    p.ok(&["worktree", "prune"]);
    assert!(second.join("index").is_file());
    p.ok(&["worktree", "add", "third"]);
    let third = admin(&p, "third");
    fs::rename(p.path("third"), p.path("missing")).unwrap();
    p.ok(&["worktree", "prune"]);
    assert!(!third.exists());
    assert!(
        fs::read_dir(p.path(".dits/retired-worktrees"))
            .unwrap()
            .count()
            >= 2
    );
}

#[cfg(unix)]
#[test]
fn copied_links_replaced_paths_and_admin_symlinks_do_not_authorize_removal() {
    use std::os::unix::fs::symlink;
    let p = Project::new();
    p.commit_file("take", "recorded", "base");
    p.ok(&["worktree", "add", "linked"]);
    let state = admin(&p, "linked");
    fs::rename(p.path("linked"), p.path("moved")).unwrap();
    p.write("linked/take", "a different project");
    p.fails(&["worktree", "remove", "linked", "--force"]);
    assert_eq!(p.read("linked/take"), "a different project");
    assert!(state.exists());
    p.write("linked/.dits", "gitdir: /nonexistent");
    p.fails(&["worktree", "lock", "linked"]);
    symlink(p.path("moved"), p.path("alias")).unwrap();
    p.fails(&["worktree", "add", "alias", "--force"]);
    p.fails(&["worktree", "remove", "alias", "--force"]);
    assert_eq!(p.read("moved/take"), "recorded");
    let q = Project::new();
    q.commit_file("a", "q", "base");
    symlink(p.path("moved"), q.path(".dits/worktrees")).unwrap();
    q.fails(&["worktree", "add", "escape"]);
    assert!(!q.exists("escape") && state.exists());
}
