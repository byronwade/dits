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
### Preparing the source

The Rust `prepare-hevc` command is an explicit, local conversion of a
trusted input. It uses FFmpeg and x265 to encode the first video stream
with transquant bypass, periodic IDRs, one active prediction input and
no temporal motion vector prediction. A closed GOP contains up to twelve
source pictures. Each source picture has even picture order count, points
back two counts when inter-predicted and has its output flag cleared. The
odd picture displays its immediate predecessor using a zero-motion skip
template. It is disposable. Future source pictures do not predict from the
graded pictures. Changing a control therefore cannot propagate a prediction
error into later source pictures under these assumptions.

The muxer writes one MP4 track at twice the display rate. The controls
live in coded picture headers. There are two coded samples for one visible
picture. The first displayed sample has a half-frame timestamp. Tools that
treat the coded sample count as a display count, ignore output flags, or
force constant-rate output can duplicate frames or show incorrect timing.
Use passthrough decoding for verification. Extra streams including audio,
metadata, edit lists and variable presentation timing are outside this
copy. Preserve the original independently. The retained sample identity
is for the encoder's planar progressive 8- or 10-bit 4:2:0 input, after
any requested conversion.

Publish to a new path only after matching a neutral MP4 decode with the
encoder input and matching a shifted elementary-stream decode with
independent pointwise sample arithmetic. Hash the concatenated raw frames
on both paths with SHA-256. The command also validates the prepared MP4
layout. A decoder mismatch, changed source stamp, unsupported x265 syntax
or a pre-existing destination stops publication. This process does not
establish universal conformance or hardware decoder compatibility.

### Balancing signed codes for independent color controls

The optional `--color` profile retains the same versioned column operation.
It uses a 16-byte control at offset nine of each display sample. Its
following two bytes are constant. The narrower luma profile retains its
original three-byte column. A color grade always sets absolute coefficients
relative to the hidden picture, with omitted components neutral. This is
sample arithmetic in the stored Y, Cb, Cr planes. It has no knowledge of
linear-light exposure, transfer functions or color management.

For depth D, each plane independently takes a gain g in [0,255] and signed
intercept b in [-128,127]. Its output at sample x is

```text
clip(0, 2^D - 1, floor((g*x + 64) / 128) + b*2^(D-8))
```

Gain 128 is unity. Centered contrast or saturation uses b = 128 − g,
which requires g ≥ 1. The ordinary table uses denominator seven and
weight delta g − 128. Compensate the HEVC chroma offset bias by coding
b + g − 128. This ranges from −256 through 254. The decoder subtracts
g − 128, so the resulting offset is exactly b. See ITU-T H.265, prediction
weight table syntax and semantics, reference picture list construction
and weighted sample prediction. Both entries of L0 name the same reference.
The controlled, all-skip template selects the first entry everywhere.
The second has a legal table entry whose coefficients can carry the
remaining length budget. A different template could invalidate this
assumption, hence the separate decoder checks.

For signed Exp-Golomb code length L(n), a signed byte requires an odd
number of bits from 1 through 17. Either compensated chroma offset
requires at most 19. In the first entry, let the six lengths in plane
order be Lᵢ. Use complementary lengths Cᵢ − Lᵢ for the second entry,
with C = (18,18,18,20,18,20). Each complement is a positive odd number
that fits the corresponding field. Choose 0 for length 1 and
−2^((k−3)/2) for odd length k ≥ 3. The two entries then use exactly
112 bits together. Add 14 prefix bits and two invariant zero bits from
the next syntax element. The result is always 128 bits. The decoded
first entry uniquely identifies the six byte parameters. This accounts
for all 2^48 settings without enumerating the whole product.

For an offset alone, omit the first chroma entry and choose a chroma
denominator of six. After 17 fixed bits, pair the signed luma offset with
a complementary first dummy coefficient to use 18 bits, then use dummy
lengths (17,17,21,17,19). The 21-bit field codes a legal chroma offset of
−512. Two fixed bits complete the field. Only bytes 2 through 4 can
change, counting from zero. The surrounding header ends the prefix with
0x5e and begins the suffix with 0x80. In these constructions no positive
signed code has over eight trailing zero bits, a negative balance code
ends in one, and the longest leading zero run is ten. Even across code
boundaries this stays below the 22 consecutive zeros necessary for an
emulation-prevention insertion.

This is a size and syntax argument. Validate sample semantics separately
using `benchmarks/media/affine_sweep.py` and
`benchmarks/media/lossless.py --color`. Independent known bytes, malformed
fields and a component-wise sweep are in `packages/dits-core/tests/color.rs`.
## Shared display samples

The optional `prepare-hevc --shared` variant uses one fixed display picture
per position of a closed GOP. For n source pictures, store n hidden samples
in order, followed by min(n, g) length-prefixed display samples of equal
width w. The GOP period g is 12 by default. `--intra` forces an IDR at
every source picture and sets g to one. In the sample table, picture i
has two chunks in decoding order, numbered from zero here.

- Chunk 2i points to the ith hidden sample.
- Chunk 2i+1 points to the display bank start plus w times (i modulo g).

The second address can repeat because the skip picture depends on the
*current preceding decoded reference*. Its byte sequence is independent
of the sample values in that reference. The hidden IDR restarts the picture
order count and each subsequent GOP uses the same order counts. Each output
picture is disposable. Changing one of the shared headers therefore affects
each use without changing any hidden predictor or propagating drift.

Require one self-contained video track, one sample per chunk, explicit
64-bit offsets, consistent sizes, the exact IDR cadence in stss, no gaps
and no other overlaps. Check the entire map including its last address.
The shared writer builds a fresh local file. It gets its sample description
from a single FFmpeg pair and emits new tables using the observed sizes.
Before publication, validate every source header and compare the neutral
decode and a separate challenge decode with independent filtered input hashes.
The multi-slice wavefront variant is an additional, brightness-only
research fixture with one display sample. It is generated and decoded by
`benchmarks/media/slices.py`. The CLI writer emits single slices.

A global change uses the existing identity edit with same-width literal
patches from [ADR 0005](0005-verified-byte-recipes.md). There is no new
persistent recipe or migration. Ordinary range verification from
[ADR 0008](0008-local-verification-trees.md) applies. Replayers require no
codec. As with interleaved samples, author only against a trusted preparation.
Later authoring checks placement and the display bank. It does not re-decode
hidden pictures. A valid file hash is not a certificate of playback.

The physical edit costs at most min(n, g) times the control width. The
sample table, decoding work and playback seeks have different costs.
Shared samples require backward reads, which can be very expensive over
HTTP. Treat support as player-specific. A forward-only pipe is unsuitable.
The constant parameter bank does not represent different independent
per-frame values. Use ordinary interleaved preparation for keyframes.
