//! Real files, ordinary BLAKE3 and full replay are independent oracles for
//! partial authentication. Damaged proofs must never move a ref.
use dits::{
    core::{Hash, Hasher},
    store::Repository,
};
use dits_core::{
    range_index::WIDTH,
    recipe::{Edit, Patch, Transform},
};

use crate::support::{media, Fixture};

fn source(repo: &Repository, base: Hash) -> Edit {
    let id = repo.load_commit(&base).unwrap().manifest;
    let size = repo.load_manifest(&id).unwrap().get("m.raw").unwrap().size;
    Edit::source(id, "m.raw".into(), size)
}

#[test]
fn a_chain_of_partial_edits_matches_full_replay_even_with_a_short_last_subtree() {
    let f = Fixture::new();
    let original = media(41, 262_177);
    let initial = f.commit_file("m.raw", &original);
    let mut looped = source(&f.repo, initial);
    looped.repeat = 81;
    let (movie, entry) = f.repo.commit_edit(initial, "loop", looped, "loop").unwrap();
    let mut expected = original.repeat(81);
    assert_eq!(f.repo.build_verification_index(&entry).unwrap(), 16 + 10 * 32);
    let mut parent = movie.hash;
    for (i, offset) in [0, WIDTH - 240, WIDTH * 2 + 52, entry.size - 1000, 42, WIDTH * 4 - 64]
        .into_iter()
        .enumerate()
    {
        let mut edit = source(&f.repo, parent);
        if i % 2 == 0 {
            edit.transform = Transform::Region {
                delta:  11,
                begin:  offset,
                length: 960,
                period: 96,
                active: 64,
            };
            for (j, b) in expected[offset as usize..][..960].iter_mut().enumerate() {
                if j % 96 < 64 {
                    *b = b.saturating_add(11);
                }
            }
        } else {
            let data = media(i as u64 + 11, 1000);
            expected[offset as usize..][..1000].copy_from_slice(&data);
            edit.patches.push(Patch { at: offset, remove: 1000, data });
        }
        let (c, e) = f
            .repo
            .commit_indexed_edit(parent, &format!("v{i}"), edit, "local")
            .unwrap();
        assert_eq!(e.content_hash, Hasher::hash(&expected));
        assert!(f.repo.reconstruct_entry_bytes(&e).unwrap() == expected);
        let overlay = f.read(&format!(".dits/verification-v1/{}", e.content_hash));
        assert_eq!(&overlay[..8], b"DTSB3DL\x01");
        parent = c.hash;
    }
    assert_eq!(f.head(), initial);
    assert_eq!(f.read("m.raw"), original);
}

#[test]
fn missing_truncated_and_wrong_siblings_fail_before_publication() {
    let f = Fixture::new();
    let mut input = media(41, WIDTH as usize + 170);
    let first = f.commit_file("m.raw", &input);
    let mut edit = source(&f.repo, first);
    let entry = f.repo.head_tree().unwrap().remove("m.raw").unwrap();
    input[0] ^= 80;
    edit.patches
        .push(Patch { at: 0, remove: 1, data: vec![input[0]] });
    let attempt = || {
        f.repo
            .commit_indexed_edit(first, "variant", edit.clone(), "change")
    };
    assert!(attempt().is_err());
    f.repo.build_verification_index(&entry).unwrap();
    let cache = format!(".dits/verification-v1/{}", entry.content_hash);
    let raw = f.read(&cache);
    assert_eq!(raw.len(), 80);
    for index in [0, 7, 8, 48, 79] {
        let mut damaged = raw.clone();
        damaged[index] ^= 1;
        f.write(&cache, damaged);
        assert!(attempt().is_err());
        assert!(!f.repo.branch_exists("variant").unwrap());
    }
    f.write(&cache, &raw[..79]);
    assert!(attempt().is_err());
    f.repo.build_verification_index(&entry).unwrap();
    let (_, updated) = attempt().unwrap();
    assert_eq!(updated.content_hash, Hasher::hash(&input));
    let mut invalid = source(&f.repo, first);
    invalid.transform = Transform::Add { delta: 8, period: 1, active: 1 };
    assert!(f
        .repo
        .commit_indexed_edit(first, "global", invalid, "global")
        .is_err());
    assert!(!f.repo.branch_exists("global").unwrap());
    let id = entry.chunks.last().unwrap().hash.to_hex();
    let path = format!(".dits/objects/chunks/{}/{}", &id[..2], &id[2..]);
    std::fs::remove_file(f.path(&path)).unwrap();
    assert!(f
        .repo
        .commit_indexed_edit(first, "missing", edit, "missing")
        .is_err());
    assert!(!f.repo.branch_exists("missing").unwrap());
    assert_eq!(f.head(), first);
}

#[cfg(unix)]
#[test]
fn index_directory_cannot_redirect_cache_output() {
    let f = Fixture::new();
    f.commit_file("m.raw", media(3, WIDTH as usize + 32));
    let entry = f.repo.head_tree().unwrap().remove("m.raw").unwrap();
    let target = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(target.path(), f.path(".dits/verification-v1")).unwrap();
    assert!(f.repo.build_verification_index(&entry).is_err());
    assert_eq!(std::fs::read_dir(target.path()).unwrap().count(), 0);
}

#[test]
fn fused_histories_keep_direct_inputs_and_apply_overlapping_words_and_patches_in_order() {
    let f = Fixture::new();
    let tile = media(197, 65536);
    let first = f.commit_file("m.raw", &tile);
    let mut movie = source(&f.repo, first);
    movie.repeat = 66;
    let (start, base) = f.repo.commit_edit(first, "loop", movie, "source").unwrap();
    f.repo.build_verification_index(&base).unwrap();
    let mut expected = tile.repeat(66);
    let mut parent = start.hash;
    let mut rolls = 0;
    for i in 0..65 {
        let mut edit = source(&f.repo, parent);
        let at = WIDTH as usize - 12 + (i % 3) * 2;
        match i % 3 {
            0 => {
                edit.transform = Transform::Words {
                    bits:   16,
                    delta:  257,
                    begin:  at as u64,
                    length: 28,
                    period: 2,
                    active: 2,
                };
                for pair in expected[at..at + 28].as_chunks_mut::<2>().0 {
                    let value = u16::from_le_bytes([pair[0], pair[1]]).saturating_add(257);
                    pair.copy_from_slice(&value.to_le_bytes());
                }
            },
            1 => {
                let data = media(i as u64, 19);
                edit.patches.push(Patch {
                    at:     at as u64 + 1,
                    remove: 19,
                    data:   data.clone(),
                });
                expected[at + 1..at + 20].copy_from_slice(&data);
            },
            _ => {
                edit.transform = Transform::Region {
                    begin:  at as u64 + 1,
                    length: 17,
                    delta:  -5,
                    period: 1,
                    active: 1,
                };
                for byte in &mut expected[at + 1..at + 18] {
                    *byte = byte.saturating_sub(5);
                }
            },
        }
        let (commit, entry) = f
            .repo
            .commit_indexed_edit(parent, &format!("grade{i}"), edit.clone(), "grade")
            .unwrap();
        assert_eq!(entry.content_hash, Hasher::hash(&expected));
        assert_eq!(f.repo.recipe(&entry).unwrap(), Some(dits_core::recipe::Recipe::Edit(edit)));
        let map = f.repo.content_map(&entry).unwrap();
        for (offset, len) in [(WIDTH - 11, 25), (WIDTH - 1, 1), (WIDTH + 1, 4), (3, 1)] {
            let mut bytes = vec![0; len];
            assert_eq!(map.read_at(f.repo.objects(), offset, &mut bytes).unwrap(), len);
            assert_eq!(bytes, expected[offset as usize..][..len]);
        }
        let state = f.read(&format!(".dits/verification-v1/{}", entry.content_hash));
        if &state[16..48] == base.content_hash.as_bytes() {
            rolls += 1;
        }
        if i % 16 == 0 {
            assert!(f.repo.reconstruct_entry_bytes(&entry).unwrap() == expected);
            f.repo.file_stats_for_commit(&commit.hash).unwrap();
        }
        parent = commit.hash;
    }
    assert!(rolls > 6);
    assert_eq!(f.head(), first);
    assert_eq!(f.read("m.raw"), tile);
}
