//! Explicit collaboration on a single recorded file. Keep both parents and
//! reuse the original operation body, including its literal bytes. No refs
//! or working files change on a conflict or during comparison.

use std::collections::BTreeSet;

use anyhow::{ensure, Context, Result};
use dits_core::{
    combine::{Aligned, Comparison, Reapply, Window},
    range_index::{Plan, WIDTH},
    recipe::{Edit, Recipe, Transform},
};
use serde::Serialize;

use super::{range_index::Proof, validate_new_ref_name, Repository, VerifyOnly};
use crate::{
    core::{FileMode, FileType, Hash, Hasher, ManifestEntry},
    util::{metadata_component, validate_repo_relative_path},
    Author, Commit,
};

pub struct Combine<'a> {
    pub path:    &'a str,
    pub left:    Hash,
    pub right:   Hash,
    /// None requests a read-only compatibility report.
    pub branch:  Option<&'a str>,
    pub message: &'a str,
    pub indexed: bool,
    pub commute: bool,
    pub unit:    Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct Combined {
    pub base:         String,
    pub left:         String,
    pub right:        String,
    pub size:         u64,
    pub unit:         usize,
    pub indexed:      bool,
    pub commute:      bool,
    pub comparison:   Comparison,
    pub accepted:     bool,
    pub commit:       Option<String>,
    pub blake3:       Option<String>,
    pub recipe_bytes: u64,
}

fn direct(
    repo: &Repository,
    entry: &ManifestEntry,
    source: &ManifestEntry,
    tree: Hash,
) -> Result<Edit> {
    let Some(Recipe::Edit(edit)) = repo.recipe(entry)? else {
        anyhow::bail!("expected a direct edit to the shared source on each branch")
    };
    ensure!(
        edit.path == source.path
            && edit.manifest == tree
            && entry.mode == source.mode
            && entry.size == source.size,
        "edits must share the original path, mode and size"
    );
    Aligned::new(&edit, source.size).map_err(anyhow::Error::msg)?;
    Ok(edit)
}

impl Repository {
    /// Both branches must be direct children of the same commit, editing
    /// only this one path. In particular, never silently discard other work
    /// or treat an arbitrary inferred program as permission to merge.
    pub fn combine(&self, request: Combine<'_>) -> Result<Combined> {
        let Combine { path, left, right, branch, message, indexed, commute, unit } = request;
        validate_repo_relative_path(path).map_err(anyhow::Error::msg)?;
        ensure!(metadata_component(path).is_none(), "invalid media path");
        let check_branch = || -> Result<()> {
            if let Some(name) = branch {
                validate_new_ref_name(name)?;
                ensure!(!message.trim().is_empty(), "a merge needs a commit message");
                ensure!(
                    !self.branch_exists(name)? && self.branch_user(name)?.is_none(),
                    "destination branch already exists or is checked out"
                );
            }
            Ok(())
        };
        check_branch()?;
        let a = self.load_commit(&left)?;
        let b = self.load_commit(&right)?;
        let base = a.parent.context("left has no parent")?;
        ensure!(
            left != right && !a.is_merge() && !b.is_merge() && b.parent == Some(base),
            "combine requires two distinct direct children of the same revision"
        );
        let origin = self.load_commit(&base)?.manifest;
        let mut tree = self.load_manifest(&origin)?;
        let source = tree.remove(path).context("missing original")?;
        ensure!(
            source.file_type == FileType::Regular
                && source.mode != FileMode::Symlink
                && source.path == path,
            "combine needs a regular file"
        );
        let other = tree.hash();
        let mut sides = [None, None];
        for (slot, id) in sides.iter_mut().zip([a.manifest, b.manifest]) {
            let mut revision = self.load_manifest(&id)?;
            *slot = revision.remove(path);
            ensure!(
                revision.hash() == other,
                "additional changes on a branch. No files were merged"
            );
        }
        let [le, re] = sides;
        let le = le.context("missing file on the left")?;
        let re = re.context("missing file on the right")?;
        let l = direct(self, &le, &source, origin)?;
        let r = direct(self, &re, &source, origin)?;
        let mut atomic = 1;
        for operation in [&l.transform, &r.transform] {
            if let Transform::Samples(samples) = operation {
                ensure!(
                    samples.field.aligned(WIDTH),
                    "combining these unaligned samples would split sample boundaries"
                );
                atomic = atomic.max(samples.field.format.width() as usize);
            } else if let Transform::Strided(s) = operation {
                ensure!(s.aligned(), "combining these pixel rows would split sample boundaries");
                if s.light().frame().bits() > 8 {
                    atomic = atomic.max(2);
                }
            } else if operation.needs_pairs() {
                atomic = atomic.max(2);
            }
        }
        let unit = unit.unwrap_or(atomic);
        ensure!(
            matches!(unit, 1 | 2 | 4 | 8 | 16)
                && unit >= atomic
                && source.size.is_multiple_of(unit as u64),
            "choose a complete comparison unit of 1, 2, 4, 8 or 16 bytes, at least as large as \
             the sample"
        );
        let mut report = Combined {
            base: base.to_hex(),
            left: left.to_hex(),
            right: right.to_hex(),
            size: source.size,
            unit,
            indexed,
            commute,
            comparison: Comparison::default(),
            accepted: false,
            commit: None,
            blake3: None,
            recipe_bytes: 0,
        };
        self.check_restorable(&source)?;
        let mut leaves = BTreeSet::new();
        if indexed {
            for (effect, entry) in [(&l, &le), (&r, &re)] {
                let plan = Plan::new(source.size, effect).map_err(anyhow::Error::msg)?;
                leaves.extend(plan.indices().iter().copied());
                let proof = Proof::open(self, &source, effect)?;
                let actual = proof.compute(self, &self.content_map(entry)?)?;
                ensure!(actual.hash == entry.content_hash, "indexed input digest mismatch");
            }
        }
        let offsets: Box<dyn Iterator<Item = u64>> = if indexed {
            Box::new(leaves.into_iter().map(|n| u64::from(n) * WIDTH))
        } else {
            Box::new((0..source.size).step_by(WIDTH as usize))
        };
        let l_op = Aligned::new(&l, source.size).map_err(anyhow::Error::msg)?;
        let r_op = Aligned::new(&r, source.size).map_err(anyhow::Error::msg)?;
        let map = self.content_map(&source)?;
        let mut hashes = std::array::from_fn::<_, 4, _>(|_| Hasher::new());
        let mut parts = Vec::new();
        let mut input = vec![0; WIDTH.min(source.size) as usize];
        let mut buffers = std::array::from_fn::<_, 4, _>(|_| vec![0; input.len()]);
        for offset in offsets {
            let n = (source.size - offset).min(WIDTH) as usize;
            let raw = &mut input[..n];
            ensure!(map.read_at(self.objects(), offset, raw)? == n, "short combination input");
            let [one, two, lr, rl] = buffers.each_mut().map(|v| &mut v[..n]);
            one.copy_from_slice(raw);
            two.copy_from_slice(raw);
            l_op.apply(offset, one).map_err(anyhow::Error::msg)?;
            r_op.apply(offset, two).map_err(anyhow::Error::msg)?;
            lr.copy_from_slice(one);
            rl.copy_from_slice(two);
            r_op.apply(offset, lr).map_err(anyhow::Error::msg)?;
            l_op.apply(offset, rl).map_err(anyhow::Error::msg)?;
            report
                .comparison
                .observe(
                    offset,
                    unit,
                    Window {
                        base:            raw,
                        left:            one,
                        right:           two,
                        left_then_right: lr,
                        right_then_left: rl,
                    },
                )
                .map_err(anyhow::Error::msg)?;
            if indexed {
                parts.push((offset, n, Hasher::hash(lr)));
            } else {
                for (h, bytes) in hashes.iter_mut().zip([&*raw, &*one, &*two, &*lr]) {
                    h.update(bytes);
                }
            }
        }
        let [original, first, second, combined] = hashes.map(|h| h.finalize());
        if !indexed {
            ensure!(
                original == source.content_hash
                    && first == le.content_hash
                    && second == re.content_hash,
                "combination input digest mismatch"
            );
        }
        let identical = le.content_hash == re.content_hash;
        // Identical final files are idempotent. Never apply the same change
        // twice just because two people independently made it.
        report.accepted = identical
            || if commute {
                report.comparison.order_conflicts == 0
            } else {
                report.comparison.three_way_conflicts == 0
            };
        let Some(name) = branch.filter(|_| report.accepted) else {
            return Ok(report);
        };
        let entry = if identical {
            le
        } else {
            let operation = &re.chunks[0];
            let action = Reapply {
                manifest:     a.manifest,
                path:         path.into(),
                size:         source.size,
                operation:    operation.hash,
                encoded_size: operation.size.try_into()?,
            };
            let recipe = Recipe::Reapply(action);
            let mut rebound = r;
            rebound.manifest = a.manifest;
            let proof = if indexed {
                Some(Proof::open(self, &le, &rebound)?)
            } else {
                None
            };
            let target = if let Some(proof) = &proof {
                let output = self.resolve_recipe(recipe.clone())?;
                for (at, n, expected) in parts {
                    let window = &mut input[..n];
                    ensure!(
                        output.read_at(self.objects(), at, window)? == n
                            && Hasher::hash(window) == expected,
                        "combined range differs from comparison"
                    );
                }
                proof.compute(self, &output)?.hash
            } else {
                combined
            };
            let (mut entry, _) = self.publish_recipe(&recipe, path, target)?;
            entry.mode = source.mode;
            report.recipe_bytes = entry.chunks[0].size;
            if let Some(proof) = proof {
                proof.verify_and_cache(self, &entry)?;
            } else {
                self.materialize(&entry, &mut VerifyOnly)?;
            }
            entry
        };
        report.blake3 = Some(entry.content_hash.to_hex());
        tree.add(entry);
        let _guard = self.lock()?;
        check_branch()?;
        let manifest = self.objects().store_manifest(&tree)?;
        let commit = Commit::new_merge(left, vec![right], manifest, message, Author::from_env());
        self.objects().store_commit(&commit)?;
        self.create_branch_at(name, &commit.hash)?;
        report.commit = Some(commit.hash.to_hex());
        Ok(report)
    }
}
