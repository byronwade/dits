//! Exercise real commits, range reads, storage accounting and failure paths.
use std::io::{Read, Seek, SeekFrom};

use dits::{
    core::{Chunk, ChunkRef, Hash, Hasher, ManifestEntry, StorageStrategy},
    store::{Repository, VerifyOnly},
};
use dits_core::recipe::{Block, Edit, Patch, Recipe, Transform, MAX_DEPTH};

use crate::support::{media, Fixture};

fn source(repo: &Repository, commit: Hash) -> Edit {
    let id = repo.load_commit(&commit).unwrap().manifest;
    let mut tree = repo.load_manifest(&id).unwrap();
    let entry = tree.remove("take.raw").unwrap();
    Edit::source(id, entry.path, entry.size)
}

fn check(repo: &Repository, entry: &ManifestEntry, expected: &[u8]) {
    assert_eq!(entry.storage, StorageStrategy::RecipeV1);
    assert_eq!(entry.content_hash, Hasher::hash(expected));
    let actual = repo.reconstruct_entry_bytes(entry).unwrap();
    assert!(actual == expected, "full replay differs");
    let mut reader = repo.open_entry(entry).unwrap();
    let map = repo.content_map(entry).unwrap();
    for i in 0..128usize {
        let start = (i * 8719) % (expected.len() + 1);
        let len = (i * 211) % 203;
        let mut buf = vec![0; len];
        let n = map.read_at(repo.objects(), start as u64, &mut buf).unwrap();
        let want = &expected[start..(start + len).min(expected.len())];
        assert_eq!(&buf[..n], want);
        reader.seek(SeekFrom::Start(start as u64)).unwrap();
        buf.fill(0);
        reader.read_exact(&mut buf[..n]).unwrap();
        assert_eq!(&buf[..n], want);
    }
}

#[test]
fn virtual_grade_keeps_original_index_head_and_other_branches() {
    let f = Fixture::new();
    let bytes = media(7, 24000);
    let base = f.commit_file("take.raw", &bytes);
    f.write("notes.txt", "pending");
    f.add("notes.txt");
    let index = f.read(".dits/index");
    let mut repeat = source(&f.repo, base);
    repeat.start = 42;
    repeat.length = 2400;
    repeat.repeat = 9;
    let (looped, entry) = f
        .repo
        .commit_edit(base, "looped", repeat, "nine loops")
        .unwrap();
    let mut expected = bytes[42..2442].repeat(9);
    check(&f.repo, &entry, &expected);
    let mut grade = source(&f.repo, looped.hash);
    grade.transform = Transform::Add { delta: 17, period: 24, active: 16 };
    let (graded, entry) = f
        .repo
        .commit_edit(looped.hash, "graded", grade.clone(), "lift")
        .unwrap();
    assert!(entry.chunks[0].size <= 100);
    for (i, b) in expected.iter_mut().enumerate() {
        if i % 24 < 16 {
            *b = b.saturating_add(17);
        }
    }
    check(&f.repo, &entry, &expected);
    assert_eq!(f.repo.find_revision("graded").unwrap(), graded.hash);
    assert!(f
        .repo
        .commit_edit(looped.hash, "graded", grade, "no overwrite")
        .is_err());
    assert_eq!(f.read("take.raw"), bytes);
    assert_eq!(f.head(), base);
    assert_eq!(f.read(".dits/index"), index);
    f.switch("graded");
    assert!(f.read("take.raw") == expected);
    assert_eq!(f.text("notes.txt"), "pending");
    f.switch("main");
    assert!(f.read("take.raw") == bytes);
}

#[test]
fn pcm_gain_odd_seeks_and_every_kind_of_splice() {
    let f = Fixture::new();
    let bytes = media(11, 8192);
    let base = f.commit_file("take.raw", &bytes);
    for (i, (at, remove, insert)) in
        [(0, 0, 3), (0, 31, 0), (8, 1, 19), (1, 21, 5), (701, 5, 5), (8192, 0, 73), (0, 8192, 0)]
            .into_iter()
            .enumerate()
    {
        let mut edit = source(&f.repo, base);
        edit.transform = Transform::Gain(32768);
        let mut expected = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|p| {
                let sample = i16::from_le_bytes(*p);
                (((i32::from(sample) + 1) >> 1) as i16).to_le_bytes()
            })
            .collect::<Vec<_>>();
        let data = media(6, insert);
        expected.splice(at..at + remove, data.clone());
        edit.patches
            .push(Patch { at: at as u64, remove: remove as u64, data });
        let (_, entry) = f
            .repo
            .commit_edit(base, &format!("edit{i}"), edit, "splice")
            .unwrap();
        check(&f.repo, &entry, &expected);
    }
}

#[test]
fn automatic_detection_round_trips_channels_sparse_changes_and_shifted_bytes() {
    let f = Fixture::new();
    let bytes = media(31, 180_000);
    let base = f.commit_file("take.raw", &bytes);
    let mut graded = bytes.clone();
    for (i, b) in graded.iter_mut().enumerate() {
        *b = match i % 3 {
            0 => b.saturating_add(18),
            1 => 255 - *b,
            _ => *b / 2,
        };
    }
    graded[53421..53450].fill(42);
    f.write("take.raw", &graded);
    let result = f.repo.add("take.raw").unwrap();
    assert_eq!(result.recipe_files, 1);
    assert!(result.new_bytes < 1000);
    let first = f.repo.commit("RGB curves and a scratch").unwrap();
    let tree = f.repo.head_tree().unwrap();
    let entry = tree.get("take.raw").unwrap();
    check(&f.repo, entry, &graded);
    assert_eq!(first.parent, Some(base));
    let mut pasted = graded.clone();
    pasted.splice(999..1009, [12, 13, 33]);
    f.write("take.raw", &pasted);
    let result = f.repo.add("take.raw").unwrap();
    assert!(result.new_bytes < 128);
    f.repo.commit("short splice").unwrap();
    let tree = f.repo.head_tree().unwrap();
    check(&f.repo, tree.get("take.raw").unwrap(), &pasted);
    let found = f.repo.reachable().unwrap();
    assert!(found.problems.is_empty());
    assert!(found.chunks.contains(&entry.chunks[0].hash));
    let other = media(12, 180_000);
    f.write("take.raw", &other);
    assert_eq!(f.repo.add("take.raw").unwrap().recipe_files, 0);
    f.repo.commit("independent file").unwrap();
    let tree = f.repo.head_tree().unwrap();
    let full = tree.get("take.raw").unwrap();
    assert!(f.repo.recipe(full).unwrap().is_none());
    assert!(f.repo.reconstruct_entry_bytes(full).unwrap() == other);
}

fn object_path(hash: Hash) -> String {
    let name = hash.to_hex();
    format!(".dits/objects/chunks/{}/{}", &name[..2], &name[2..])
}

#[test]
fn no_reference_is_installed_if_an_input_or_staged_program_is_damaged() {
    let f = Fixture::new();
    let mut bytes = media(91, 22000);
    let base = f.commit_file("take.raw", &bytes);
    bytes[821] ^= 1;
    f.write("take.raw", &bytes);
    f.add("take.raw");
    let index = f.repo.load_index().unwrap();
    let staged = index.get("take.raw").unwrap().to_manifest_entry();
    assert_eq!(staged.storage, StorageStrategy::RecipeV1);
    let path = object_path(staged.chunks[0].hash);
    let mut corrupted = f.read(&path);
    corrupted[0] ^= 1;
    f.write(&path, corrupted);
    assert!(f.repo.commit("damaged program").is_err());
    assert_eq!(f.head(), base);
    let mut edit = source(&f.repo, base);
    edit.repeat = 2;
    let hash = f.repo.head_tree().unwrap().get("take.raw").unwrap().chunks[0].hash;
    let path = object_path(hash);
    let mut corrupt = f.read(&path);
    corrupt[3] ^= 1;
    f.write(&path, corrupt);
    assert!(f.repo.commit_edit(base, "bad", edit, "error").is_err());
    assert!(!f.repo.branch_exists("bad").unwrap());
    assert!(f.read("take.raw") == bytes);
    assert_eq!(f.head(), base);
}

#[test]
fn repeated_blocks_are_reachable_and_their_logical_length_is_checked() {
    let f = Fixture::new();
    let data = b"DITSRCP\x01\x02is just a normal binary file";
    let ordinary = f.stored("take.raw", data);
    assert!(f.repo.recipe(&ordinary).unwrap().is_none());
    let part = ordinary.chunks[0].hash;
    let root = Chunk::new(
        Recipe::Blocks(vec![Block { hash: part, size: data.len() as u32, count: 50 }])
            .encode()
            .unwrap(),
    );
    f.repo.objects().store_chunk(&root).unwrap();
    let bytes = data.repeat(50);
    let mut entry = ManifestEntry::new(
        "take.raw".into(),
        bytes.len() as u64,
        Hasher::hash(&bytes),
        vec![ChunkRef::new(root.hash, 0, root.size() as u64)],
    );
    entry.storage = StorageStrategy::RecipeV1;
    let id = f.craft_commit([entry.clone()]);
    f.repo.create_branch_at("run", &id).unwrap();
    let found = f.repo.reachable().unwrap();
    assert!(found.chunks.contains(&part));
    check(&f.repo, &entry, &bytes);
    entry.size += 1;
    assert!(f.repo.materialize(&entry, &mut VerifyOnly).is_err());
    entry.size -= 1;
    entry.content_hash = Hash::ZERO;
    assert!(f.repo.materialize(&entry, &mut VerifyOnly).is_err());
}

#[test]
fn excessive_or_inconsistent_chains_fail_before_publication() {
    let f = Fixture::new();
    let mut prior = f.commit_file("take.raw", media(3, 600));
    let mut bad = source(&f.repo, prior);
    bad.length += 1;
    assert!(f.repo.commit_edit(prior, "too-long", bad, "error").is_err());
    for i in 0..MAX_DEPTH {
        let mut edit = source(&f.repo, prior);
        // Repetitions change length. They deliberately do not use
        // position-preserving patch composition.
        edit.repeat = 2;
        prior = f
            .repo
            .commit_edit(prior, &format!("revision{i}"), edit, "step")
            .unwrap()
            .0
            .hash;
    }
    let mut edit = source(&f.repo, prior);
    edit.repeat = 2;
    assert!(f
        .repo
        .commit_edit(prior, "too-deep", edit, "error")
        .is_err());
    assert!(!f.repo.branch_exists("too-deep").unwrap());
}

#[test]
fn infer_one_exposure_change_across_large_or_interleaved_ranges() {
    for planar in [true, false] {
        let f = Fixture::new();
        let mut bytes = media(77, 12 * 1024 * 1024);
        bytes[0] = 17;
        f.commit_file("take.raw", &bytes);
        let mut changed = bytes.clone();
        for (i, b) in changed.iter_mut().enumerate() {
            if if planar {
                i % 98_304 < 65_536
            } else {
                (119_000..9_480_400).contains(&i)
            } {
                *b = b.saturating_add(21);
            }
        }
        f.write("take.raw", &changed);
        let result = f.repo.add("take.raw").unwrap();
        assert_eq!(result.recipe_files, 1);
        assert!(result.new_bytes < 120);
        f.repo.commit("partial offset").unwrap();
        let tree = f.repo.head_tree().unwrap();
        let entry = tree.get("take.raw").unwrap();
        assert_eq!(entry.content_hash, Hasher::hash(&changed));
        assert!(f.repo.reconstruct_entry_bytes(entry).unwrap() == changed);
        let Some(Recipe::Edit(edit)) = f.repo.recipe(entry).unwrap() else {
            panic!("expected edit")
        };
        assert!(edit.patches.is_empty());
        if planar {
            assert!(matches!(
                edit.transform,
                Transform::Add { delta: 21, period: 98_304, active: 65_536 }
            ));
        } else {
            assert!(matches!(edit.transform, Transform::Region { delta: 21, .. }));
        }
    }
}

#[test]
fn cut_lists_can_seek_repeat_and_mix_immutable_ranges_with_literal_repairs() {
    use dits_core::assemble::{Assembly, Piece};
    let f = Fixture::new();
    let original = media(72, 198_011);
    let base = f.commit_file("take.raw", &original);
    let pieces = vec![
        Piece::Copy { at: 80_000, length: 91_000 },
        Piece::Fill { value: 123, length: 9_000 },
        Piece::Copy { at: 43, length: 24_500 },
        Piece::Literal(vec![1, 2, 3]),
        Piece::Copy { at: 0, length: 36_000 },
    ];
    let mut expected = original[80_000..171_000].to_vec();
    expected.resize(100_000, 123);
    expected.extend(&original[43..24_543]);
    expected.extend([1, 2, 3]);
    expected.extend(&original[..36_000]);
    let plan = Assembly {
        manifest: f.repo.load_commit(&base).unwrap().manifest,
        path: "take.raw".into(),
        source_size: original.len() as u64,
        pieces,
    };
    let (_, entry) = f
        .repo
        .commit_assembly(base, "manual", plan, "combine")
        .unwrap();
    check(&f.repo, &entry, &expected);
    assert!(entry.chunks[0].size < 128);
    f.write("take.raw", &expected);
    let add = f.repo.add("take.raw").unwrap();
    assert_eq!(add.recipe_files, 1);
    assert!(add.new_bytes < 160);
    let c = f.repo.commit("infer").unwrap();
    let entry = f.repo.head_tree().unwrap().remove("take.raw").unwrap();
    assert!(matches!(f.repo.recipe(&entry).unwrap(), Some(Recipe::Assembly(_))));
    check(&f.repo, &entry, &expected);
    let mut lift = source(&f.repo, c.hash);
    lift.transform = Transform::Add { delta: -13, period: 1, active: 1 };
    let (_, e) = f
        .repo
        .commit_edit(c.hash, "after-cut", lift, "after cut")
        .unwrap();
    for b in &mut expected {
        *b = b.saturating_sub(13);
    }
    check(&f.repo, &e, &expected);
    assert!(f.repo.reachable().unwrap().problems.is_empty());
}

#[test]
fn public_copy_ranges_are_checked_and_resolve_from_the_recorded_source() {
    let f = Fixture::new();
    let original = media(90, 4_000);
    f.commit_file("take.raw", &original);
    f.write("take.raw", "dirty master");
    let run = |args: &[&str]| {
        let mut cmd = assert_cmd::Command::new(env!("CARGO_BIN_EXE_dits"));
        cmd.current_dir(f.temp.path()).args(args).assert()
    };
    run(&[
        "edit",
        "take.raw",
        "-b",
        "reordered",
        "--copy",
        "2000:2000",
        "--copy",
        "0:1000",
        "--copy",
        "1000:1000",
    ])
    .success();
    let expected = [&original[2000..], &original[..2000]].concat();
    run(&["cat", "take.raw", "--source", "reordered"])
        .success()
        .stdout(expected);
    for bad in ["0:0", "2", "0:4001", "18446744073709551615:1"] {
        run(&["edit", "take.raw", "-b", "bad", "--copy", bad]).failure();
    }
    run(&["edit", "take.raw", "-b", "bad", "--copy", "0:2", "--gain-q16", "1000"]).failure();
    assert_eq!(f.read("take.raw"), b"dirty master");
    assert!(!f.repo.branch_exists("bad").unwrap());
}

#[test]
fn high_bit_depth_odd_reads_and_automatic_luma() {
    let f = Fixture::new();
    let bytes: Vec<u8> = (0..552_960)
        .map(|n| ((n * 31 + 5) % 1024) as u16)
        .flat_map(u16::to_le_bytes)
        .collect();
    let parent = f.commit_file("take.raw", &bytes);
    let mut edit = source(&f.repo, parent);
    let mut expected = bytes.clone();
    for (i, pair) in expected.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        if i % 23040 < 15360 {
            *pair = (u16::from_le_bytes(*pair) + 64).min(1023).to_le_bytes();
        }
    }
    edit.transform = Transform::Words {
        bits:   10,
        delta:  64,
        begin:  0,
        length: bytes.len() as u64,
        period: 46080,
        active: 30720,
    };
    let (_, entry) = f
        .repo
        .commit_edit(parent, "toned", edit, "brightness")
        .unwrap();
    check(&f.repo, &entry, &expected);
    f.write("take.raw", &expected);
    let stats = f.repo.add("take.raw").unwrap();
    assert_eq!(stats.recipe_files, 1);
    f.repo.commit("external grade").unwrap();
    let auto = f.repo.head_tree().unwrap().remove("take.raw").unwrap();
    check(&f.repo, &auto, &expected);
    assert_eq!(auto.chunks[0].hash, entry.chunks[0].hash);
}

#[test]
fn repeated_or_constant_inserts_reference_existing_bytes_without_losing_literal_fallback() {
    let f = Fixture::new();
    let original = media(237, 1024 * 128);
    let parent = f.commit_file("take.raw", &original);
    for (i, (at, origin)) in [
        (0, Some(0)),
        (5000, Some(904)),
        (5000, Some(5000)),
        (original.len(), Some(0)),
        (original.len(), Some(original.len() - 4096)),
        (8137, None),
        (7000, Some(100)),
    ]
    .into_iter()
    .enumerate()
    {
        let data = origin
            .map(|start| original[start..start + 4096].to_vec())
            .unwrap_or_else(|| vec![13; 4096]);
        let mut expected = original.clone();
        expected.splice(at..at, data.iter().copied());
        let mut edit = source(&f.repo, parent);
        edit.patches.push(Patch { at: at as u64, remove: 0, data });
        let (_, entry) = f
            .repo
            .commit_edit(parent, &format!("insert-{i}"), edit, "paste")
            .unwrap();
        check(&f.repo, &entry, &expected);
        if origin != Some(100) {
            assert!(entry.chunks[0].size < 110);
            assert!(matches!(f.repo.recipe(&entry).unwrap(), Some(Recipe::Assembly(_))));
        } else {
            assert!(entry.chunks[0].size > 4096);
        }
    }
}

#[test]
fn long_patch_and_grade_history_is_verified_and_bounded() {
    let f = Fixture::new();
    let mut before = media(671, 4096);
    let original = f.commit_file("take.raw", &before);
    let mut parent = original;
    for index in 0..72 {
        let mut edit = source(&f.repo, parent);
        let delta = if index % 3 == 0 { 5 } else { -2 };
        edit.transform = Transform::Add { delta, period: 4, active: 3 };
        for (i, x) in before.iter_mut().enumerate() {
            if i % 4 != 3 {
                *x = (i16::from(*x) + delta).clamp(0, 255) as u8;
            }
        }
        let pos = (index * 17) % 1024;
        let data = vec![index as u8; 21];
        before[pos..pos + 21].copy_from_slice(&data);
        edit.patches
            .push(Patch { at: pos as u64, remove: 21, data });
        let (commit, entry) = f
            .repo
            .commit_edit(parent, &format!("change-{index}"), edit, "take")
            .unwrap();
        assert_eq!(commit.parent, Some(parent));
        assert!(f.repo.reconstruct_entry_bytes(&entry).unwrap() == before);
        let mut depth = 0;
        let mut prior = entry;
        while let Some(Recipe::Edit(layer)) = f.repo.recipe(&prior).unwrap() {
            depth += 1;
            prior = f
                .repo
                .load_manifest(&layer.manifest)
                .unwrap()
                .remove("take.raw")
                .unwrap();
        }
        assert!(depth <= 3, "unbounded chain at step {index}");
        parent = commit.hash;
    }
    assert_eq!(f.head(), original);
    assert!(f.read("take.raw") == media(671, 4096));
}

#[test]
fn automatic_multi_cut_search_streams_beyond_the_whole_buffer_limit() {
    use dits_core::assemble::Piece;
    let f = Fixture::new();
    let take = media(39, (65 << 20) + 287);
    let cut = 22_517_413;
    let middle = 41_101_057;
    let end = take.len();
    f.commit_file("take.raw", &take);
    // A long unaligned rotation, a changed cut header and a 22 MB paste.
    let mut target = take[middle..].to_vec();
    target.extend_from_slice(b"new header");
    target.extend_from_slice(&take[..middle]);
    target.extend_from_slice(&take[..cut]);
    f.write("take.raw", &target);
    let stats = f.repo.add("take.raw").unwrap();
    assert!(stats.recipe_bytes > 0 && stats.recipe_bytes < 256);
    f.repo.commit("cuts").unwrap();
    let entry = f.repo.head_tree().unwrap().remove("take.raw").unwrap();
    let Some(Recipe::Assembly(recipe)) = f.repo.recipe(&entry).unwrap() else {
        panic!("expected COPYs")
    };
    assert_eq!(recipe.source_size, end as u64);
    assert!(
        recipe
            .pieces
            .iter()
            .filter(|p| matches!(p, Piece::Copy { .. }))
            .count()
            >= 3
    );
    assert_eq!(entry.content_hash, Hasher::hash(&target));
    f.repo.materialize(&entry, &mut VerifyOnly).unwrap();
}

#[test]
fn learns_unsampled_lookup_entries_instead_of_exploding_the_correction_budget() {
    let f = Fixture::new();
    let mut base = media(83, 1_048_576);
    for pos in [0, (base.len() - 49152) / 2, base.len() - 49152] {
        let start = pos - pos % 12;
        for value in &mut base[start..start + 49152] {
            *value &= 63;
        }
    }
    f.commit_file("take.raw", &base);
    let mut curve: Vec<_> = base.iter().map(|&v| v.wrapping_mul(131)).collect();
    curve[84_567] ^= 13;
    f.write("take.raw", &curve);
    let result = f.repo.add("take.raw").unwrap();
    assert!(result.new_bytes < 400, "{}", result.new_bytes);
    f.repo.commit("learn a curve with one correction").unwrap();
    let tree = f.repo.head_tree().unwrap();
    let entry = tree.get("take.raw").unwrap();
    check(&f.repo, entry, &curve);
    let Some(Recipe::Edit(e)) = f.repo.recipe(entry).unwrap() else {
        panic!()
    };
    assert!(matches!(e.transform, Transform::Tables(_)));
    assert_eq!(e.patches.len(), 1);
}

#[test]
fn ordinary_y4m_add_recognizes_luma_while_retaining_non_pixel_bytes() {
    let f = Fixture::new();
    let mut base = b"YUV4MPEG2 W256 H128 C422 F24:1 Ip\n".to_vec();
    let mut target = base.clone();
    for i in 1..=8 {
        let frame = media(i, 65536);
        for bytes in [&mut base, &mut target] {
            bytes.extend(b"FRAME\n");
            bytes.extend(&frame);
        }
        let end = target.len() - 32768;
        for v in &mut target[end - 32768..end] {
            *v = v.saturating_add(17);
        }
    }
    f.commit_file("take.y4m", &base);
    f.write("take.y4m", &target);
    let result = f.repo.add("take.y4m").unwrap();
    assert!(result.new_bytes < 150);
    f.repo.commit("grade Y").unwrap();
    let tree = f.repo.head_tree().unwrap();
    let entry = tree.get("take.y4m").unwrap();
    check(&f.repo, entry, &target);
    let Some(Recipe::Edit(e)) = f.repo.recipe(entry).unwrap() else {
        panic!()
    };
    assert!(matches!(e.transform, Transform::Samples(_)));
    assert!(e.patches.is_empty());
}

#[test]
fn repeated_rotated_source_with_a_replaced_header_survives_arbitrary_seeks() {
    let f = Fixture::new();
    let original = media(823, 16411);
    let base = f.commit_file("take.raw", &original);
    let seed = &original[17..16391];
    let mut edit = source(&f.repo, base);
    edit.start = 17;
    edit.length = seed.len() as u64;
    edit.repeat = 401;
    let prefix = media(7, 2903);
    edit.patches
        .push(Patch { at: 0, remove: 13107, data: prefix.clone() });
    let (_, entry) = f
        .repo
        .commit_edit(base, "header", edit, "replace header")
        .unwrap();
    let mut expected = prefix;
    expected.extend(&seed[13107..]);
    expected.extend(seed.repeat(400));
    check(&f.repo, &entry, &expected);
    let map = f.repo.content_map(&entry).unwrap();
    let mut bytes = [0; 63];
    for pos in [0, 2902, 2903, 6168, 6169, 6170, 4 << 20, expected.len() - 1] {
        let n = map
            .read_at(f.repo.objects(), pos as u64, &mut bytes)
            .unwrap();
        assert_eq!(bytes[..n], expected[pos..pos + n]);
    }
}

#[test]
fn escaped_prefix_materializes_only_the_bounded_scan_and_checks_nested_input() {
    use dits_core::{
        assemble::{Assembly, Piece},
        entropy::Prefix,
    };
    let f = Fixture::new();
    let mut data = vec![0x45, 0x7f, 0xfb];
    data.extend(media(433, 16000));
    let base = f.commit_file("take.raw", &data);
    let root = source(&f.repo, base);
    let (mut p, bytes) = Prefix::plan(1, &data[1..3], 2, 1, 3, 7).unwrap();
    let make = |from: Edit, spec| Assembly {
        manifest:    from.manifest,
        path:        from.path,
        source_size: from.length,
        pieces:      vec![
            Piece::Copy { at: 0, length: 1 },
            Piece::Prefix(spec),
            Piece::Copy { at: 3, length: from.length - 3 },
        ],
    };
    p.output += 1;
    let err = f
        .repo
        .commit_assembly(base, "bad", make(root.clone(), p.clone()), "mismatch");
    assert!(err.is_err());
    assert!(f.repo.find_revision("bad").is_err());
    p.output -= 1;
    let (commit, entry) = f
        .repo
        .commit_assembly(base, "edited", make(root, p), "prefix")
        .unwrap();
    let mut expected = data.clone();
    expected.splice(1..3, bytes);
    check(&f.repo, &entry, &expected);
    let (repeat, _) = Prefix::plan(1, &expected[1..3], 1, 0, 1, 0).unwrap();
    let err = f.repo.commit_assembly(
        commit.hash,
        "nested",
        make(source(&f.repo, commit.hash), repeat),
        "cannot nest",
    );
    assert!(err.unwrap_err().to_string().contains("cannot nest"));
    assert!(f.repo.find_revision("nested").is_err());
    assert_eq!(f.read("take.raw"), data);
    assert_eq!(f.head(), base);
}

#[test]
fn mismatched_target_cannot_publish_a_valid_recipe() {
    let f = Fixture::new();
    let base = f.commit_file("take.raw", b"ABCD");
    let mut edit = source(&f.repo, base);
    edit.patches
        .push(Patch { at: 2, remove: 1, data: vec![b'Q'] });
    let plan = Recipe::Edit(edit);
    let record = |expected| {
        f.repo
            .commit_expected(base, "other", plan.clone(), "proof", expected)
    };
    assert!(record(Hasher::hash(b"ABQS")).is_err());
    assert!(f.repo.find_revision("other").is_err());
    let (_, entry) = record(Hasher::hash(b"ABQD")).unwrap();
    check(&f.repo, &entry, b"ABQD");
    assert_eq!(f.head(), base);
    assert_eq!(f.read("take.raw"), b"ABCD");
}
