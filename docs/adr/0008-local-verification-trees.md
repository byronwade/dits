# ADR 0008 — Local verification trees

**Maturity:** Experimental

- **Status:** Accepted
- **Date:** 2026-12-25

## Context

An ordinary one-byte correction to a 1 TB version should not require reading
the entire recorded source again just to compute its new file ID. A file may
also have changed outside Dits. We have to distinguish an edit authored on a
pinned source from a claim about arbitrary bytes in the working directory.

## Decision

Retain the standard, unkeyed, whole-file BLAKE3 output and the representation
from [ADR 0005](0005-verified-byte-recipes.md). Offer an explicit, disposable
local verification index. Use the official BLAKE3 library for every hash,
offset, subtree merge and final root. This decision does not change any wire
objects or stored media and needs no repository migration.

1. Run `dits cat FILE -s BASE --verify-only --build-index`. Replay the
   whole source and check the normal file digest. Independently aggregate
   aligned subtrees from that stream and require their root to match the
   same recorded digest before installing the local cache.
2. `dits edit --indexed` accepts only a complete single copy of the original
   file with position-preserving corrections or a bounded brightness region.
   There is no change outside the union of these ranges. Derive the complete
   affected block list from the program, never from a caller-supplied hint.
3. Load and validate the program dependencies. Read and hash each affected
   source block from recorded objects at its actual logical offset. Obtain
   unaffected sibling values from the table. Rebuild the old root and check
   against the pinned source file ID. Retain that exact frontier in memory.
4. Evaluate the new program over all affected blocks. Compute the new root
   with the retained siblings. Write and re-open the immutable program, repeat
   the computation and require an exact match before publication. Save only
   changed tree nodes in the new local cache.

The normal edit path still hashes the full stream twice. This optimization is
not available for offset-shifting operations, global grades, external
working-file detection or new unverified bytes. A proof authenticates the
content identity. It cannot discover later damage to a stored block that it
never reads. A normal `dits cat FILE -s REV --verify-only` or full
integrity check reads the complete version without trusting any cache.

## Derived format

Under `.dits/verification-v1/` use the lowercase 64-digit hex content
digest as the name. All integers are unsigned little-endian. Reject missing
files, links, malformed sizes, out-of-order or repeated slots, unknown
versions and overlay cycles. Require file sizes over 4 MiB and up to 16 TiB.
Allow up to 4096 affected 4 MiB verification subtrees and twelve overlays.

The last leaf may be shorter. For n leaves, n greater than one, split after
the largest power of two strictly less than n. Number nodes from zero in
preorder. Left and right children of slot s are at s+1 and s+2k respectively,
where k is the number of leaves on the left. The root (slot zero) is the
ordinary file ID already stored in the manifest.

| Magic bytes in hex | Contents |
| --- | --- |
| `44 54 53 42 33 49 58 01` | Logical length (u64), then 2n−2 non-root values of 32 bytes in slot order |
| `44 54 53 42 33 44 4c 01` | Logical length (u64), parent content ID (32 bytes), count (u32), then count pairs of slot (u32) and value (32 bytes) in increasing order |

A lookup consults the newest replacement for a slot, then older overlays,
then the fixed-position full table. Reject counts outside 1…98,304. Existing
tables are never replaced by an overlay, including after a revert. A full
rebuild may atomically replace a table. The table can be removed at any time
while Dits is idle. Rebuild any required base locally. Peers, history, clones,
garbage-collection roots and archives do not depend on these caches.

## Consequences

Preparing the index costs a complete read and two independent digest
computations. The full table costs 16 + 64(n−1) bytes. The affected frontier
can then be read by offset. A program that changes all bytes still needs a
full digest computation. Content IDs and normal readers remain compatible.
The cost of opening manifests, checking object availability and storing
revision metadata is separate from the cost of hashing changed blocks.
