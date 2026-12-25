use std::fs;

use dits::{
    proxy::{ProxyStore, ProxyVariant, VariantType},
    Hasher,
};

use super::support::Project;

#[test]
fn clean_protects_staged_deleted_ignored_and_excluded_descendants() {
    let p = Project::new();
    p.commit_file("media/master.mov", "master", "original");
    p.write("staging/take.mov", "irreplaceable");
    p.ok(&["add", "staging"]);
    p.write("staging/take.mov", "newer than the index");
    fs::remove_file(p.path("media/master.mov")).unwrap();
    p.ok(&["add", "media"]);
    p.write("media/master.mov", "reshoot");
    p.write(".ditsignore", "cache/\n!cache/expired.log\n");
    p.write("cache/expired.log", "old");
    p.write("cache/keep", "ignored");
    p.write("output/keep/nested.txt", "exclude directory");
    p.write("output/delete", "delete");
    p.write("nested/.git/HEAD", "other repo");
    p.write("nested/untracked", "other project");
    p.write("other/.dits", "worktree");
    p.write("other/footage", "other Dits project");
    let preview = p.ok(&["clean", "-nd", "-e", "output/keep"]);
    assert!(
        preview.contains("cache/expired.log") && preview.contains("output/delete"),
        "{preview}"
    );
    assert!(!preview.contains("keep") && !preview.contains("Would remove output/\n"));
    assert!(p.exists("output/delete"));
    p.ok(&["clean", "-fd", "-e", "output/keep"]);
    assert!(!p.exists("output/delete") && !p.exists("cache/expired.log"));
    for path in [
        "media/master.mov",
        "staging/take.mov",
        "cache/keep",
        "output/keep/nested.txt",
        "nested/untracked",
        "other/footage",
        ".dits/HEAD",
        ".ditsignore",
    ] {
        assert!(p.exists(path), "{path}");
    }
    p.ok(&["clean", "-fdX"]);
    assert!(!p.exists("cache") && p.exists("output/keep/nested.txt"));
    p.ok(&["clean", "-fdx"]);
    assert!(!p.exists("output"));
    assert_eq!(p.read("staging/take.mov"), "newer than the index");
    assert_eq!(p.read("media/master.mov"), "reshoot");
    assert!(p.exists("nested/untracked") && p.exists("other/footage"));
}

#[test]
fn clean_requires_force_and_scopes_paths_to_the_invocation_folder() {
    let mut p = Project::new();
    p.write("take", "outside");
    p.write("edit/take", "inside");
    p.write("edit/sub/temp", "nested");
    p.enter("edit");
    p.fails(&["clean"]);
    p.fails(&["clean", "-fdx", "../.dits"]);
    p.fails(&["clean", "-fd", "take", "../../"]);
    p.fails(&["clean", "-fxX"]);
    p.ok(&["clean", "-fn"]);
    assert!(p.exists("edit/take"));
    p.ok(&["clean", "-f", "take", "./take"]);
    assert!(!p.exists("edit/take") && p.exists("take"));
    p.ok(&["clean", "-f"]);
    assert!(p.exists("edit/sub/temp"));
    p.ok(&["clean", "-fd"]);
    assert!(!p.exists("edit/sub") && p.exists("edit") && p.exists("take"));
}

#[test]
fn clean_cannot_treat_index_or_ignore_failures_as_permission_to_delete() {
    let p = Project::new();
    p.write("master", "untouched");
    p.write(".ditsignore", "[\n");
    p.fails(&["clean", "-f"]);
    p.write(".ditsignore", "");
    p.ok(&["add", "master"]);
    p.write(".dits/index", "broken");
    p.fails(&["clean", "-fdx"]);
    assert_eq!(p.read(".dits/index"), "broken");
    fs::remove_file(p.path(".dits/index")).unwrap();
    p.fails(&["clean", "-fdx"]);
    assert_eq!(p.read("master"), "untouched");
}

#[cfg(unix)]
#[test]
fn clean_never_follows_links_even_when_explicitly_selected() {
    let p = Project::new();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("valuable"), "safe").unwrap();
    std::os::unix::fs::symlink(outside.path(), p.path("linked")).unwrap();
    p.fails(&["clean", "-fdx", "linked/valuable"]);
    p.fails(&["clean", "-fdx", "linked"]);
    p.ok(&["clean", "-fdx"]);
    assert!(outside.path().join("valuable").exists());
    assert!(p.exists("linked"));
}

fn proxy(p: &Project) -> std::path::PathBuf {
    let data = b"proxy";
    let hash = Hasher::hash(data);
    let store = ProxyStore::new(&p.path(".dits"));
    store.init().unwrap();
    store.store_data(&hash, data).unwrap();
    store
        .store(&ProxyVariant::new(
            Hasher::hash(b"master"),
            VariantType::Proxy720p,
            hash,
            data.len() as u64,
            vec![hash],
        ))
        .unwrap();
    p.path(".dits/proxies/data").join(hash.object_path())
}

#[test]
fn proxy_checkout_exports_a_verified_isolated_view_without_switching() {
    let p = Project::new();
    p.commit_file("shots/scene.mov", "master", "first");
    p.ok(&["branch", "first"]);
    p.commit_file("shots/scene.mov", "second", "new");
    p.write("shots/scene.mov", "staged");
    p.ok(&["add", "shots"]);
    p.write("shots/scene.mov", "unsaved");
    let index = p.read(".dits/index");
    let head = p.head();
    let data = proxy(&p);
    p.ok(&["checkout", "--mode", "proxy", "first"]);
    let views = p.path(".dits/proxies/views");
    let path = fs::read_dir(&views)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join("shots/scene.mov.proxy.mp4");
    assert_eq!(fs::read(&path).unwrap(), b"proxy");
    fs::write(&path, b"edited").unwrap();
    assert_eq!(fs::read(&data).unwrap(), b"proxy");
    fs::write(data, b"bogus").unwrap();
    p.fails(&["checkout", "--mode", "proxy", "first"]);
    p.fails(&["checkout", "--mode", "proxy", "HEAD"]);
    assert_eq!(fs::read_dir(views).unwrap().count(), 1);
    assert_eq!(p.read("shots/scene.mov"), "unsaved");
    assert_eq!(p.head(), head);
    assert_eq!(p.read(".dits/index"), index);
}
