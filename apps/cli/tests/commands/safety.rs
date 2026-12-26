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

#[test]
fn sparse_changes_preserve_local_work_and_rehydrate_from_the_index() {
    let p = Project::new();
    p.commit_file("a/cut.txt", "v1", "text");
    p.commit_file("b/master.mov", "recorded", "media");
    p.write("b/master.mov", "edit");
    p.fails(&["sparse-checkout", "set", "--cone", "a"]);
    assert_eq!(p.read("b/master.mov"), "edit");
    assert!(!p.exists(".dits/info/sparse-checkout"));
    p.ok(&["add", "b"]);
    p.fails(&["sparse-checkout", "set", "--cone", "a"]);
    p.ok(&["commit", "-m", "edited"]);
    p.ok(&["sparse-checkout", "set", "--cone", "a"]);
    p.assert_clean();
    assert!(p.exists("a/cut.txt") && !p.exists("b/master.mov"));
    p.fails(&["sparse-checkout", "set", "["]);
    p.write("a/cut.txt", "v2");
    p.ok(&["add", "."]);
    p.ok(&["commit", "-m", "only text"]);
    p.ok(&["sparse-checkout", "add", "--cone", "b"]);
    assert_eq!(p.read("b/master.mov"), "edit");
    p.ok(&["sparse-checkout", "set", "*.mov"]);
    assert!(!p.exists("a/cut.txt"));
    p.ok(&["sparse-checkout", "disable"]);
    assert_eq!(p.read("a/cut.txt"), "v2");
    p.assert_clean();
}

#[test]
fn archives_are_complete_verified_snapshots_and_never_overwrite() {
    use std::io::{Cursor, Read};
    let p = Project::new();
    p.commit_file("a/cut.txt", "v1", "text");
    p.commit_file("b/master.mov", "recorded", "media");
    p.commit_file("a/cut.txt", "v2", "new");
    p.write("a/cut.txt", "unsaved");
    fs::remove_file(p.path("b/master.mov")).unwrap();
    for kind in ["tar", "tar.gz", "zip"] {
        p.ok(&["archive", "HEAD~1", "--format", kind, "-o", kind]);
        p.fails(&["archive", "--format", kind, "-o", "a/cut.txt"]);
        assert_eq!(p.read("a/cut.txt"), "unsaved");
        let data = fs::read(p.path(kind)).unwrap();
        let mut files = std::collections::BTreeMap::new();
        if kind == "zip" {
            let mut zip = zip::ZipArchive::new(Cursor::new(data)).unwrap();
            for i in 0..zip.len() {
                let mut item = zip.by_index(i).unwrap();
                let mut text = String::new();
                item.read_to_string(&mut text).unwrap();
                files.insert(item.name().to_string(), text);
            }
        } else {
            let raw: Box<dyn Read> = if kind == "tar" {
                Box::new(Cursor::new(data))
            } else {
                Box::new(flate2::read::GzDecoder::new(Cursor::new(data)))
            };
            for item in tar::Archive::new(raw).entries().unwrap() {
                let mut item = item.unwrap();
                let mut text = String::new();
                item.read_to_string(&mut text).unwrap();
                files.insert(item.path().unwrap().to_string_lossy().into_owned(), text);
            }
        }
        assert_eq!(files["a/cut.txt"], "v1");
        assert_eq!(files["b/master.mov"], "recorded");
    }
    let hash = Hasher::hash(b"recorded");
    fs::write(p.path(".dits/objects/chunks").join(hash.object_path()), b"corrupt!").unwrap();
    p.fails(&["archive", "-o", "bad.tgz"]);
    assert!(!p.exists("bad.tgz"));
}
