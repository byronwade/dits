//! Recording files.

use dits::{core::StorageStrategy, store::RepoError};

use crate::support::{media, Fixture};

fn strategy(fixture: &Fixture, path: &str) -> StorageStrategy {
    fixture
        .repo
        .load_index()
        .unwrap()
        .get(path)
        .unwrap_or_else(|| panic!("{path} is not staged"))
        .storage
}

#[test]
fn media_with_a_text_name_is_stored_as_media() {
    let fixture = Fixture::new();
    // One MPEG transport stream packet with a program association table.
    let mut stream = vec![0x47, 0x40, 0x00, 0x10, 0x00, 0x00, 0xb0, 0x0d];
    stream.resize(188 * 50, 0xff);
    fixture.write("00001.ts", &stream);
    fixture.write("app.ts", "export const answer = 42;\n");
    let utf16: Vec<u8> = "Shot list\r\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    fixture.write("list.txt", &utf16);
    let commit = fixture.commit("mixed");

    assert_eq!(strategy(&fixture, "00001.ts"), StorageStrategy::DitsChunk);
    assert_eq!(strategy(&fixture, "app.ts"), StorageStrategy::GitText);
    assert_eq!(strategy(&fixture, "list.txt"), StorageStrategy::DitsChunk);
    for path in ["00001.ts", "app.ts", "list.txt"] {
        fixture.remove(path);
    }
    fixture.repo.checkout(&commit).unwrap();
    assert_eq!(fixture.read("00001.ts"), stream);
    assert_eq!(fixture.read("list.txt"), utf16);
}

#[cfg(target_os = "linux")]
#[test]
fn one_unusable_name_does_not_keep_the_rest_from_being_added() {
    use std::os::unix::ffi::OsStrExt;

    let fixture = Fixture::new();
    fixture.write("cards/a.bin", media(1, 900));
    fixture.write("cards/z.bin", media(2, 900));
    let latin1 = std::ffi::OsStr::from_bytes(b"caf\xe9.mov");
    std::fs::write(fixture.path("cards").join(latin1), "clip").unwrap();

    let result = fixture.repo.add(".").unwrap();

    assert_eq!(result.files_staged, 2);
    assert_eq!(result.failures.len(), 1);
    assert_eq!(result.failures[0].path, "cards/caf\u{fffd}.mov");
    assert!(result.failures[0].reason.contains("Unicode"), "{:?}", result.failures);
    // It stays visible as long as it is not recorded.
    assert_eq!(fixture.status().untracked, ["cards/caf\u{fffd}.mov"]);
}

#[test]
fn a_folder_that_replaces_a_file_is_staged_with_the_deletion() {
    let fixture = Fixture::new();
    fixture.commit_file("shot", media(1, 900));
    fixture.remove("shot");
    fixture.write("shot/a.exr", media(2, 900));
    let status = fixture.status();
    assert_eq!(status.deleted, ["shot"]);
    assert_eq!(status.untracked, ["shot/a.exr"]);

    // Naming the path is enough.
    let result = fixture.repo.add("shot").unwrap();
    assert_eq!((result.files_staged, result.files_deleted), (2, 1));
    let commit = fixture.repo.commit("folder").unwrap();
    let tree = fixture.repo.manifest_of(&commit.hash).unwrap();
    assert_eq!(tree.entries.keys().collect::<Vec<_>>(), ["shot/a.exr"]);

    // And back again.
    fixture.remove("shot");
    fixture.write("shot", media(3, 900));
    fixture.add("shot");
    let commit = fixture.repo.commit("file").unwrap();
    let tree = fixture.repo.manifest_of(&commit.hash).unwrap();
    assert_eq!(tree.entries.keys().collect::<Vec<_>>(), ["shot"]);
    fixture.assert_clean();
}

#[test]
fn metadata_of_repositories_is_not_recorded() {
    let fixture = Fixture::new();
    fixture.write(".git/config", "[core]");
    fixture.write("nested/.git/HEAD", "ref: refs/heads/main");
    fixture.write("nested/clip.bin", media(1, 900));
    fixture.add(".");
    let index = fixture.repo.load_index().unwrap();
    assert_eq!(index.entries.keys().collect::<Vec<_>>(), ["nested/clip.bin"]);
    assert_eq!(fixture.status().untracked, [""; 0]);
    for path in [".git", ".git/config", "nested/.git/HEAD"] {
        assert!(matches!(fixture.repo.add(path), Err(RepoError::FileIgnored(_))), "{path}");
    }
}

#[test]
fn an_edit_after_adding_is_not_part_of_the_commit() {
    let fixture = Fixture::new();
    fixture.commit_file("clip.bin", media(1, 900));
    fixture.write("clip.bin", media(2, 900));
    fixture.add("clip.bin");
    fixture.write("clip.bin", media(3, 900));

    let status = fixture.status();
    assert_eq!(status.staged_modified, ["clip.bin"]);
    assert_eq!(status.modified, ["clip.bin"]);
    let commit = fixture.repo.commit("staged version").unwrap();
    let tree = fixture.repo.manifest_of(&commit.hash).unwrap();
    assert_eq!(
        tree.get("clip.bin").unwrap().content_hash,
        dits::core::Hasher::hash(&media(2, 900))
    );
    assert_eq!(fixture.read("clip.bin"), media(3, 900));
    assert_eq!(fixture.status().modified, ["clip.bin"]);
}

#[test]
fn adding_unchanged_files_stages_nothing() {
    let fixture = Fixture::new();
    fixture.write("notes.txt", "notes");
    let first = fixture.commit_file("clip.bin", media(1, 90_000));
    // The same bytes written again, as an export to the same file would.
    std::thread::sleep(std::time::Duration::from_millis(30));
    fixture.write("clip.bin", media(1, 90_000));

    let result = fixture.repo.add(".").unwrap();

    assert_eq!(result.files_staged, 0);
    assert!(matches!(fixture.repo.commit("same"), Err(RepoError::NothingToCommit)));
    assert_eq!(fixture.head(), first);
}

#[test]
fn an_ignored_file_that_is_tracked_is_still_updated() {
    let fixture = Fixture::new();
    fixture.commit_file("renders/final.bin", media(1, 900));
    fixture.write(".ditsignore", "renders/\n");
    let repo = dits::store::Repository::open(fixture.temp.path()).unwrap();
    fixture.write("renders/final.bin", media(2, 900));
    fixture.write("renders/draft.bin", media(3, 900));
    repo.add(".").unwrap();
    let status = repo.status().unwrap();
    assert_eq!(status.staged_modified, ["renders/final.bin"]);
    assert_eq!(status.staged_new, [".ditsignore"]);
    assert_eq!(status.untracked, [""; 0]);
}

#[test]
fn a_chunk_size_that_cannot_work_only_affects_adding() {
    let fixture = Fixture::new();
    let commit = fixture.commit_file("clip.bin", media(1, 90_000));
    std::fs::write(
        fixture.path(".dits/config.toml"),
        "[chunking]\nmin_size = 5368709120\ntarget_size = 5368709120\nmax_size = 5368709120\n",
    )
    .unwrap();
    let repo = dits::store::Repository::open(fixture.temp.path()).unwrap();
    assert!(repo.status().unwrap().is_clean());
    fixture.remove("clip.bin");
    repo.checkout(&commit).unwrap();
    assert_eq!(fixture.read("clip.bin"), media(1, 90_000));
    fixture.write("clip.bin", media(2, 90_000));
    let error = repo.add("clip.bin").unwrap_err();
    assert!(error.to_string().contains("chunking.min_size"), "{error}");
}
