# ADR 0011 — Reuse a recorded size table to address variable-length records

**Maturity:** Experimental
**Decision:** Accepted for the local Rust implementation and generation 8 peers

## Decision

Add one field assignment to the assembly format from [ADR 0005](0005-verified-byte-recipes.md).
An absolute change to a repeated field need only name the record area, the size
table already present in the same immutable source, the field, and its value.
This works even when every record has a different length. Any format adapter
must check its own semantics before authoring. Replay is an integer byte
operation with no external process, script or decoder.

### Representation

Assembly piece 4 has these nine canonical unsigned LEB128 fields in order.

| Field | Meaning |
| --- | --- |
| at, length | Start and length in bytes of the record area |
| table | Source offset of the first of `records` unsigned **big-endian** 32-bit sizes |
| records | 1 to 1,048,576 |
| stride | 1 to records |
| phase | 0 to stride − 1 |
| within | Byte offset in each selected record |
| width | 1 to 256 bytes, with within + width ≤ 2³² − 1 |
| keys | 0 for constant or 2 to 4,096 for an envelope |

A constant is exactly width literal bytes. For an envelope, store 256
successive literal values of that width followed by the indicated number
of pairs. Each pair is a canonical unsigned LEB128 **selected item** index
and one unsigned byte. Index zero refers to record phase. Require strictly
increasing in-range keys and at least two different key values. Clamp to
the first and last value outside the key interval. Between keys, evaluate
the exact linear interpolant of their unsigned byte values, rounding to
the nearest integer with ties to even. Use this integer as the index into
the literal table. The result is independent of read order and read sizes.

The assembly consists of the identity COPY before the area, one column,
and the identity COPY after the area, omitting empty copies. Require the
table and area to be disjoint and inside the same regular source file.
The table contains only positive sizes summing exactly to length. Replace
the selected bytes only where record ordinal modulo stride equals phase.
Reject an undersized selected record. No append, truncation, relocation,
or writes into the table are possible. The table may precede or follow
the record area. The output length equals the source length.

The existing 16 TiB logical and 48 MiB recipe limits apply. The largest
pattern table is 64 KiB. The input size table is at most 4 MiB. A reader
keeps one offset and one selector per selected record and uses binary
search to find the first overlap. At most two such stages can occur in
a resolved chain, allowing a fresh assignment to be verified over a
previous one. Assignments to identical layouts fully supersede each other.
The writer may rebind to the earlier base only after computing the requested
hash against the direct parent. The persisted replay must produce that
same hash before the ref changes. Commit history retains the parent.

### Compatibility

Generation 8 is required to receive this assembly piece over the native
HTTP transport. The server advertises the writer generation even for
older objects. Earlier readers reject the new generation. Generation 8
continues to read generations 1 through 7. Local readers without support
reject unknown piece tags. Existing objects do not change. To downgrade,
materialize and verify the result, then import the ordinary bytes into a
separate older repository. This can cost the entire file.

The vectors in `packages/dits-core/tests/column.rs` include a canonical
constant column, the prior generation's DC vector, malformed sizes and
fields, partial reads and interpolation. Non-minimal integers, extra
bytes, bad key counts, unknown tags, out-of-range source reads and
mismatched sizes are errors.

### First adapter

`dits relight` assigns a three-byte control in the display samples of a
specially prepared video-only HEVC MP4. Generation 8 implements the same
column operation regardless of codec. The adapter accepts only trusted,
validated material with the paired source/display convention in
`benchmarks/media/weighted.py`. It checks sample ownership, parameter sets,
cadence, headers, control words and the repeated display payload. It is
not a full HEVC validator. Entropy decoding and player compatibility must
be tested separately. An ordinary HEVC export must be preserved as a
separate source if preparing a new encode. There is no guarantee that
a new encode, an arbitrary player, or a hardware decoder will reproduce
the decoded identities of the controlled experiment.
