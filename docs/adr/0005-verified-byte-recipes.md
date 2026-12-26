# ADR 0005 — Verified byte recipes

**Maturity:** Experimental

- **Status:** Accepted
- **Date:** 2026-12-25

## Context

A gain change can touch every sample. A pasted frame can shift every subsequent
byte. A small description sometimes exists even if the old and new files share
no whole chunks. The original must stay independently restorable. Requiring a
specific editor, codec, neural model, graphics driver or floating-point mode
would make the description fragile.

## Decision

Keep the manifest, commit and content identities from ADRs 0003 and 0004.
Add the explicit JSON storage value `RecipeV1` after the three legacy storage
strategies. Its sole chunk reference has offset zero, the **encoded** program
length and the ordinary chunk hash of those bytes. The entry records a regular
file with no link, MP4 metadata or Git object. Its file length and BLAKE3
digest describe the exact **output**. Executability is independent of the
recipe. Never infer this representation by sniffing an ordinary chunk.

An edit pins a source **manifest and path**. This breaks the dependency on the
mutable workspace and avoids a reference to the commit being created. Follow
those trees and all block references during reachability walks, including
stages, stashes and conflicts. The default authored edit uses full
replay and a second pass against the persisted representation. [ADR 0008](0008-local-verification-trees.md)
allows two authenticated range replays for an explicitly indexed local change. An inferred
edit must first reproduce a separately hashed input. A verified add still
has to pass the pre-commit check. Random reads validate object identities,
boundaries and lengths. A partial read by itself does not prove the output hash.

### Recipe v1 binary grammar

No implicit padding. Integers are unsigned little-endian unless marked signed
or variable. Hashes are the 32 raw BLAKE3 bytes. The prefix is the eight bytes
`44 49 54 53 52 43 50 01` followed by a one-byte kind.

| Kind | Payload in order |
| --- | --- |
| 1 | Run count (u32), then that many triples of chunk hash, unit length (u32), repetitions (u32) |
| 2 | Source tree hash, path byte count (u16), UTF-8 path, start (u64), length (u64), repetitions (u64), transform, correction count (u32), corrections |
| 3 | Source tree hash, path byte count (u16), UTF-8 path, source size (u64), piece count (u32), pieces |
| 4 | New source tree hash, path byte count (u16), UTF-8 path, file size (u64), operation chunk hash, operation chunk length (u32) |
| 5 | Predictor and directory of entropy-coded errors, specified in [ADR 0009](0009-conditional-residuals.md) |

Kind 1 concatenates the stated runs. Merge adjacent equal (hash, length) units.
Use nonzero lengths up to 16 MiB, nonzero counts and 1 to 1,048,576 runs.
The large-file writer uses 4 MiB units from 512 MiB through 4 TiB and 16 MiB
above that, with a short final unit as needed. These sizes are writer choices.
Smaller ordinary binary files retain the existing chunker. A decoder checks
the recorded unit length against the loaded chunk.

Kind 2 selects a nonempty interval within one recorded file and repeats it a
positive number of times. The source path must be a canonical repository path
outside metadata, with 1 to 4096 UTF-8 bytes. The transform starts at output
byte zero, after selection and repetition, before corrections.

| Transform byte | Payload and behavior |
| --- | --- |
| 0 | Identity |
| 1 | Signed i16 offset in −255…255 excluding zero, period (u64), active length (u64). Add to the first active bytes in each period and clamp to 0…255. Require 0 < active ≤ period. Use (1,1) for a uniform offset. |
| 2 | Lane count (u8, 1…4), then each lane's 256 bytes in input-value order. Choose lane by output byte position modulo lane count. |
| 3 | Signed i32 multiplier q in −1048576…1048576. Read signed little-endian 16-bit x, compute floor((xq + 32768) / 65536) in 64 bits, clamp to −32768…32767 and store little-endian. Source start and length must both be even. Odd seeks include and then discard neighboring bytes. |
| 4 | Signed i16 offset, begin, length, period, active (each u64 after the offset). As transform 1 within the proper nonempty subrange [begin, begin + length). Start the period at begin. Length is a multiple of period. Bytes outside the subrange are unchanged. |
| 5 | Bits (u8, 9…16), offset (signed i32, nonzero magnitude less than 2^bits), begin, length, period, active (each u64). Apply within the specified range to unsigned right-aligned little-endian words. Clamp to 0…2^bits−1. Use even byte counts and positions, a positive length divisible by period, 0 < active ≤ period and (2,2) for a uniform offset. |
| 6 | Mode (u8), field width and count (u32 each), one pattern, then shortest unsigned LEB128 gaps after the previous field, starting at zero. Mode 0 replaces each field with width pattern bytes (1…65,536). Mode 1 maps every field byte through a 256-byte pattern (width 1…16 MiB). Accept 1…1,048,576 disjoint in-bounds fields. |
| 7 | Sample type (u8), amount (signed i32), start and count (u64 each), stride and active byte count (u32 each). Apply to the first active bytes of each record. Require count > 0, 0 < active ≤ stride, whole active samples and the last active byte inside the prediction. |
| 8 | Layout (u8), width, height, rectangle left, top, width, height (u32 each), key count (u16), then each frame index (u64) and four signed i32 offsets. See the lighting rules below. |
| 9 | Offset (u64), row stride (u32), frame stride (u64), followed by the exact body of transform 8 without its tag. All three offsets are measured in bytes. |

Transform 7 type 0 adds −255…255 to unsigned bytes with saturation. Types
1…6 are signed 16, 24, 32-bit PCM, each little then big endian. Apply the
transform 3 rounding rule at that width. Types 7 and 8 are little and big
endian IEEE binary32. Multiply the exact finite input by amount / 1,000,000,
round once to nearest with ties to even, preserving subnormals. Use the XOR
of the two signs for zeros and signed infinity on overflow. Existing
infinities and NaNs retain their bits. Gains and scales have maximum
magnitude 16. Reject neutral amounts. A seek into a partial word reads up
to three additional bytes at each end, computes whole samples, then crops.
Container recognition and gain estimation are optional writer heuristics.

#### Lighting rules

The layout byte indexes this zero-based sequence in order.

1. Codes 0…5 are `gray8`, `rgb24`, `rgba`, `yuv420p`, `yuv422p`, `yuv444p`.
2. Codes 6…8 are `gray16le`, `rgb48le`, `rgba64le`.
3. Codes 9…17 are planar YUV in groups of three (420, 422, 444) for
   10, 12, then 16 bits, all right-aligned little-endian words.

For transform 8 require tightly packed complete frames. Each dimension must be 1…65,535.
Round chroma plane dimensions up at odd sizes. For words, use the alignment
rules for transform 5. Affect gray, RGB or the Y plane. Preserve alpha
and chroma. A rectangle has positive size and is entirely within the
frame. Require 1…4096 strictly increasing, in-bounds zero-based keys.
Offsets are sample units in top-left, top-right, bottom-left, bottom-right
order. Magnitudes must be less than 2^bits. At least one must be nonzero.
Corners on a singleton axis must agree along that axis.

A single key changes exactly that frame. Outside the rectangle or before
the first or after the last key, retain the input. Inside, interpolate
offsets linearly between neighboring frames and bilinearly between corner
pixel centers. Use exact rational weights (zero on the right or bottom
along a singleton axis). For the combined offset z, add floor(z + 1/2)
to each active sample and saturate to the unsigned range of its bit
depth. A rounded offset of zero is an identity. No color-space or gamma
conversion occurs. All products fit in signed 128-bit integers.

Transform 9 maps a tightly packed lighting calculation onto a rectangular
field within another byte stream. The first byte of row y in frame t is
offset + t × frame stride + y × row stride. Each row contains width pixels,
including any interleaved alpha. Apply the transform 8 arithmetic to
the corresponding packed coordinates. The row stride must cover one active
row, the frame stride must cover all active rows through the last pixel,
and the last keyed frame must fit. Both strides are positive and at most
16 TiB. Check all products and sums. The implied packed positions must
also fit in 16 TiB. Preserve all bytes outside these fields including
headers, markers, padding and planar chroma. Input words can start at
odd positions. Round reads out to complete affected samples, then crop.
Plans cannot fuse unaligned words across verification boundaries.
The emitting application can parse a container or use explicit offsets.
Readers never trust or parse the file type to decide replay semantics.
Bottom-up bitmap writers reflect the rectangle and swap the top and bottom
corners before encoding the program.

For repeating sources, a cache may reuse one transformed cycle only when
the effect in every frame of the new cycle is proven identical. Within
one segment, interpolated offsets lie inside the convex hull of the eight
corner values at the two temporal endpoints. If all eight map to one
rounding interval, every intermediate pixel maps to that interval too.
The full digest still consumes every logical byte.

#### Literal corrections

Each correction encodes the gap after the previous removal (initial position
zero), removal length and inserted length as shortest unsigned LEB128 values,
then the literal bytes. Coordinates refer to the predicted stream. Reject
zero-length no-ops, adjacent runs, overlaps and out-of-range coordinates. If
the lengths differ the correction must be the only one. There can be at most
262,144 corrections and 8 MiB total literals per program. A program fits in
48 MiB. All offsets, variable integers, periods, source ends, predicted and
output lengths are bounded by 16 TiB. Reject arithmetic overflow, unknown
versions, malformed dimensions, invalid UTF-8, extra bytes, inconsistent
entries and paths requiring more than 12 replay layers. An uninterrupted run
of position-preserving edits with verification plans (ADR 0008) may share
one layer. Limit a path to 1,024 links. Additional fused operations have a
64 MiB encoded budget and a combined limit of 1,048,576 affected leaf
references, sites and corrections. Start a new layer when a fusion limit
is reached. The reader applies overlapping edits oldest first. No code or
subprocess is supplied by a repository.

Kind 3 (assembly) uses the same path and graph rules as kind 2. Validate
the declared nonzero source length against the pinned manifest. Concatenate
1…65,536 pieces. All piece offsets and lengths are shortest unsigned LEB128
integers bounded by 16 TiB. Each length is positive. Limit the output to
16 TiB and total literals to 8 MiB. Require at least one source copy.

| Piece byte | Payload and meaning |
| --- | --- |
| 0 | Offset, length. Copy this range of the original source. Never refer to output. |
| 1 | Length and that many literal bytes. |
| 2 | Value (u8), length. Repeat that byte. |
| 3 | [A frame-addressable ProRes DC operation](0010-prores-dc.md). |

Reject adjacent literal pieces, adjacent identical fills, contiguous copies
which could be one range, and out-of-bounds references. The bounded inference
search uses dense anchors for sources up to 64 MiB and samples more sparsely
on larger inputs. It compares actual bytes for each proposed copy. Explicit
range lists and streaming replay do not depend on finding anchors.

Kind 4 reuses an operation from a sibling revision. Resolve and verify the
named operation chunk by length (1…48 MiB) and hash. It must be kind 2 for
the same path with zero source offset, exactly the indicated file size,
one repetition and only equal-length corrections. Rebind the edit to the
indicated new source tree and verify its output. Never recursively rebind
another kind 4. Keep the operation chunk live along with the new source.
The two original parent commits retain both histories. Reuse never grants
permission to combine conflicting edits automatically.

The binary grammar gives one encoding for each accepted program, not a
unique program for each possible output. Selection heuristics can change
without changing byte identity. A flat media digest still costs a linear
pass even when a period is reused.

## Compatibility and migration

Existing supported entries keep their tags and their original object IDs.
The old reader rejects the new storage value. Do not mix writers on the same
repository. Use the updated CLI on every peer before writing these entries.
The fetch handshake advertises a reader generation. Generation 1 reads the
original kinds 1…3 and transforms through 6. Generation 2 adds kind 4,
generation 3 adds transform 7, generation 4 adds kind 5, generation 5
adds transform 8, generation 6 adds transform 9 and generation 7 adds assembly piece 3. A newer reader accepts older senders. An older
reader rejects an unsupported generation, even on a branch without edits. Unsupported
versions fail before publication. Export a prior or new version via `dits cat
FILE --source REV --output NEW_FILE` or a verified archive to move bytes to
an older tool. This is a byte export and does not migrate history. Existing
objects above the new read ceilings (64 MiB chunks and structural blobs,
256 MiB manifests, 16 MiB commits) require export with a compatible reader
before upgrading. Keep an independent backup.

## Consequences and alternatives

Exact integer replay makes a grade portable and seekable. Storage can fall to
a short program plus revision metadata, while rendering a new flat file still
requires writing every differing byte. Independent lossy exports may need
almost their entire contents. Arbitrary shell filters, approximate recovery,
perceptual matching as identity and silently rewriting masters are excluded.
The cost is bounded indirection and possible extra reads. If an inferred
model misses the budget, ingest takes the ordinary exact path. An explicit
edit with invalid parameters or excessive depth fails and leaves HEAD alone.

## Enforcement

The binary vectors, truncations, cross-version rejections, arithmetic checks
and independent correction replay live in
[`packages/dits-core/tests/recipes.rs`](../../packages/dits-core/tests/recipes.rs).
[Store tests](../../apps/cli/tests/store/recipe.rs) cover real graphs, corrupt
inputs, arbitrary read order, physical block dependencies, clean switching and
the distinction between ordinary bytes and tagged programs.
## Input sequences

An editor can call `capture --sequence FILE` to supply variable-size blocks
once in slot order. This JSON argument is transient. It contains only
`lengths` (unsigned bytes per slot) and `order` (zero-based slot numbers).
Reject unknown fields, an argument larger than 24 MiB, zero lengths,
blocks larger than 16 MiB, unreferenced or missing slots, over 1,048,576
logical blocks, and output lengths inconsistent with `--bytes` or above
16 TiB. Read exactly the sum of slot lengths on standard input and require
EOF. Combine consecutive equal content IDs and lengths into canonical runs.
Only the existing block-list representation persists. An expected whole-file
BLAKE3 digest is required. Replay from stored objects and check the original
digest before publishing any reference, including when building a verification
index in the same pass. An interrupted or failed import may leave unreachable
objects. It never points a branch at an unverified sequence.
