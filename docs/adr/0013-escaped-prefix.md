# ADR 0013 — Preserve an entropy-coded suffix when a prefix changes

**Maturity:** Experimental
**Decision:** Accepted for Rust readers and generation 9 peers

## Problem

An edit can change the length of one Huffman code. Every following byte
may then differ even when the underlying bits are identical. A byte copy
cannot express the bit offset or account for inserted escape bytes.
Embedding a JPEG decoder in the repository reader would expand its
responsibilities and make ordinary sync parse external media.

## Decision

Extend the kind 3 assembly from [ADR 0005](0005-verified-byte-recipes.md).
Keep the v1 envelope and the existing source binding, logical size,
instruction and literal budgets. Add instruction tag 5 followed by

1. Absolute source byte offset, input byte length and output byte length
   as three shortest-form unsigned base-128 integers in low-group-first
   order.
2. Three single bytes giving the number of leading bits to drop (1–32),
   trailing one bits to drop (0–7), and width of the replacement (1–32).
3. The replacement as a shortest-form unsigned base-128 integer smaller
   than two to the power of the width.

Lengths include escape bytes. Require a positive, in-bounds source range.
The sum of the input lengths is at most 64 MiB. The same bound applies
separately to the sum of the output lengths. Require an ordinary source
copy in each assembly as before. Do not combine this tag with a ProRes
or column table in the same assembly. Resolve at most one assembly
containing this tag on any source path. Each run is fully checked and
materialized in memory on open, unlike a plain source copy. Readers
should start further repacked edits from the original or a fresh
materialization. Local byte patches on top of a repack still work.

Read MSB first, replacing each FF 00 byte pair by FF. Reject every other
occurrence of FF, including at the end. Remove the declared prefix and
the declared trailing ones. Check that they exist, do not overlap and
that each removed pad bit is one. Emit the replacement MSB first,
followed by all retained bits and the minimum number of trailing ones
for whole bytes. After every FF byte emit 00. Reject any mismatch with
the declared output length. Never use a system codec in this operation.

For example, the instruction `05 01 02 03 02 01 03 07` reads two bytes
at byte 1. With input `7f fb`, dropping two leading bits and one low one
bit, then inserting `111`, gives `ff fd` before escaping and
`ff 00 fd` on disk. The conformance tests in
[`entropy.rs`](../../packages/dits-core/tests/entropy.rs) include the
whole envelope, a pre-extension vector, malformed escapes, truncation,
non-minimal integers, limits and independent bit-by-bit comparisons.
The repository tests check range reads, reopens, a false expected
digest, an incorrect declared size and nested rejection.

## JPEG application

Only explicit authoring parses a trusted, complete, single-scan, 8-bit
baseline grayscale or ordered YCbCr image with explicit tables. Require
at most 64 MiB per image, a 1 MiB header, 268,435,456 pixels and 32,760
restart intervals. Check every coding unit, DC predictor, AC run and
restart number. The limits apply to this experimental subset. They are
not a JPEG conformance test.

For a requested change d and luma DC quantizer q, choose
k = round(8d/q), ties away from zero. Reject zero steps or shifts that
would put any quantized Y DC outside [−1024, 1023]. The optional exact
mode requires 8d divisible by q. Change only the first Y differential of
each independent interval by k. Every later Y block reconstructs its
old DC plus k because summing the unchanged differences preserves the
offset. Leave every AC and chroma value alone. In exact real arithmetic
the DC shift contributes kq/8 per sample before rounding and clipping.
This is an encoded-luma adjustment. It does not model linear-light
exposure or guarantee identical RGB rounding across decoders.

If a missing category is needed, add a spare leaf at or beyond the
longest code, preserving all existing canonical codes. Reject a full
table. Store the necessary changed table fragment literally. If all
prefix widths and escape counts stay fixed and no table changes, store
ordinary equal-size patches instead of this instruction. Explicit
`--fixed` rejects every other layout. The planner reparses the complete
output and supplies its hash. The commit path checks this hash against
the proposed program, then replays the stored program before publication.

### Optional preparation

A separate output can be prepared once with the original coefficients.
Remove restart markers and re-difference each channel continuously. Use
a DC code of length 13 − s for each magnitude category s in 0 through
11. The Kraft sum is 1/2 − 1/8192. Canonical assignment starts every
code with zero. Its code and s amplitude bits occupy exactly 13 bits.
If the first AC code starts with 111, swap its symbol with a symbol
outside that subtree. Among possible swaps choose the smallest increase
in total unescaped bits over the scan, breaking ties in table order.
A code shorter than three bits must include a zero because the all-ones
code is reserved. Both of the first two bytes now contain a zero for
every representable first DC value. Neither can require FF escaping.
The remaining bits keep the same positions. Only one or two bytes can
differ on a subsequent nonzero uniform shift. That bound is independent
of image dimensions. It excludes repository metadata and applies to
this specially prepared scan.

Preparing can change the entire compressed stream, grow the file, remove
restart-based recovery and invalidate signatures over the original.
Preserve the original. Reparse and compare the ordered channel, absolute
DC and AC tokens before writing the new copy. The independent
[`libjpeg checker`](../../benchmarks/media/jpeg_check.c) checks every
visible block, quantizer, AC and chroma coefficient in the simulation.

## Compatibility

Reader generations 1–8 do not implement the new instruction and reject
generation 9 advertisements before object transfer. Generation 9
accepts earlier supported generations. Existing recipes and file IDs
are unchanged. Opening an old repository never migrates it. Use an
explicit verified materialization and record ordinary bytes separately
for a client that lacks this reader. Do not lower a peer's advertised
generation or mistake an older client's rejection for a damaged file.
