# ADR 0006 — Bounded working file updates

**Maturity:** Experimental

- **Status:** Accepted
- **Date:** 2026-12-25

## Decision and context

On Unix, a small replacement in a large working file can avoid a second full
file. Automatic updates apply only to clean, tracked, writable single-link
regular files of equal length and executable mode without special mode bits.
A strict, explicitly destructive `restore --in-place` accepts one named file.
Require an exclusive advisory file lock in addition to the repository lock.
Verify the target and compute the old file digest before publication. Compare
bytes directly. The changes must fit in 65,536 nonadjacent runs, 8 MiB of
different bytes and one quarter of file length. Beyond the limits, regular
checkout can use verified temporary-file replacement. Strict restore refuses.

Publish the undo file using private permissions and a non-replacing rename,
sync the file and directory before the first write, check the file identity
again, and write only unequal bytes. Sync the updated file and check its whole
digest before removing the undo file. A failed operation attempts immediate
rollback. With a pending journal, block new Dits writers using the repository
lock in this working tree until `dits recover` finishes. Other applications
must close or cooperate with file locks. An uncoordinated reader could observe
intermediate writes. This protocol does not make a multi-file operation atomic.

## Local recovery format

A working tree's private `updates/<lowercase BLAKE3>.undo` lives inside its
state directory. This file never transfers. Use the BLAKE3 of the following
bytes, in order, with unsigned little-endian integers and no padding.

1. `44 49 54 53 55 4e 44 01`, u16 UTF-8 path length and 1…4096 bytes of
   canonical repository path outside metadata.
2. u64 device number, inode number and file size, then 32-byte prior and
   32-byte intended content hashes.
3. u32 run count, then each u64 byte offset, u32 nonzero length, old bytes and
   equally many new bytes. Every pair must differ. Ranges are sorted, in bounds,
   nonoverlapping and nonadjacent. File size is limited to 18 MiB for the journal.

Reject unknown versions, bad checksums, trailing bytes and invalid bounds.
Recovery requires the original inode, device, size, no hard links, and each
covered byte still equal to one of the two recorded values. Reconstruct and
check both hypothetical file digests before restoring the old ranges, then
verify the rollback. Preserve the journal and report any ambiguity. Running
recovery twice is safe. Complete recovery with this version before switching
clients, moving the repository across devices or downgrading. Older clients
ignore journals. No changes to the immutable graph or normal index are needed.

## Consequences and alternatives

This trades additional reads for fewer writes and preserves file identity.
Disk allocation, filesystem copy-on-write, journaling and metadata can amplify
device writes. Dits counts application bytes written to media separately.
Blind overwrites would lose work on failure. Atomic sibling replacement remains
the fallback for ordinary checkout, including on platforms lacking support.
Use streaming or read-only views for dense edits when free space is limited.

[Recovery tests](../../apps/cli/src/store/inplace.rs) exercise truncation,
version rejection, torn writes, changed inodes and outside edits. [Transition
tests](../../apps/cli/tests/store/worktree.rs) check the strict limits and
verify inode and write counts across a read-window boundary.
