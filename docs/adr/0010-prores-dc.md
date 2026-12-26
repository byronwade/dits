# ADR 0010 — A frame-addressable ProRes DC operation

**Maturity:** Experimental

- **Status:** Accepted
- **Date:** 2026-12-26

## Decision

Add piece 3 to [byte recipe assemblies](0005-verified-byte-recipes.md). Keep
the original MOV and reference its immutable sample table. Only this
explicit instruction invokes the bit parser. Ordinary photos, arbitrary
blobs or files starting with a video signature remain ordinary bytes.

This is an authored code-value effect on supported progressive 10-bit
ProRes 422. The stored output file is exact. The visual result can
differ substantially from adding the same integer to decoded pixels.
Saturation, quantization, inverse-transform rounding and constrained code
lengths all matter. Choosing a policy is mandatory. Dits does not assert
that a requested brightness was achieved on every pixel. No generic
compressor can guarantee a tiny update to an independent re-export.

## Grammar and compatibility

Piece tag 3 is followed by a policy byte (0 prefix, 1 plane, 2 frame,
3 nearest), signed little-endian i16 delta in −255…255 excluding zero,
then the following unsigned integers using shortest LEB128.

1. Source sample-data offset and input byte count.
2. Absolute position of the first big-endian u32 sample size in the
   **source** stsz array, or zero for uniform sizes.
3. Frame count, 1…1,048,576.
4. For nearest only, one output-minus-input byte count for each frame,
   zigzag coded as 2x for x ≥ 0 and −2x−1 otherwise. At most 196,605 bytes
   of growth or shrinkage per frame. All other modes have zero growth.

The size table must be fully in bounds. Uniform division must be exact.
Both input and output frames must be 128 bytes to 16 MiB inclusive. Verify
that all referenced data exists, input lengths sum to the indicated byte
count, actual output frame lengths agree, and total output fits in 16 TiB.
An assembly has at most one such piece and an ancestry path has at most one
DC stage. This bounds frame-buffer and nested random-read amplification.
Other pieces copy or replace MOV headers, including size entries in nearest
mode. The writer admits one contiguous, self-contained progressive track
with explicit quantizers. Resized samples require a variable stsz array
and one chunk. Refuse size overflows including a 32-bit mdat expansion that
would need a 64-bit header. Keep the old bytes available after every edit.

HTTP reader generation 7 adds this piece. Earlier generations fail closed.
No conversion of existing programs, files or commit identities is needed.
Upgrade all peers before writing. Export a verified flat revision using
dits cat with --output for readers without this instruction. That moves
the bytes alone. Replaying any recorded program is deterministic and uses
no external decoder, plugins, model files, floating point or subprocesses.

## Native effect

Use the ProRes bitstream syntax (SMPTE RDD 36). Each frame has a standard
progressive 422 header and one 8-byte picture header. Slices have the
6-byte header and cover one macroblock row in groups of up to 8 macroblocks,
halving at the right edge until a group fits. The writer and reader check
frame, picture, slice-table and plane boundaries. Decode the luma DC
differences and walk AC runs to identify the exact end of their bitstream.
Allow 0…7 final zero padding bits. Leave all chroma bytes and all luma bits
after the first DC through the last coded AC unchanged. Do not transcode
AC values. The parser checks structure and luma syntax. It cannot certify
an arbitrary movie as playable. Author only from trusted, valid footage.

For each slice, let d be the first signed quantized DC. Adding k to d adds k
to every reconstructed quantized DC in the slice. Later difference symbols
are unchanged because neither the initial codebook nor the sign state for
the second block depends on d. Let m be the first luma matrix value times
the slice quantizer (encoded q in 1…224 maps to q through 128, then
4(q−96)). Require m ≤ 32767, all input DC products within ±16384 and all
output DC products within ±24576. A 10-bit code value corresponds to 32
dequantized DC units. The ideal shift for requested offset D is 32D/m.
Group the signed candidate d+k by the code length of its zigzag u.
The first code is binary u+32 left-padded to 2×bit_length(u+32)−6 bits.
For prefix p in 0…10, zigzags from 32×2^p−32 to 64×2^p−33 occupy 6+2p
bits. Intersect the negative and nonnegative intervals with the allowed
DC range. In each nonempty interval choose the closest integer k to 32D/m,
rounding ties towards positive infinity. Repack the remaining payload after
the new prefix, zero pad to a byte boundary, and fix byte counts.

- **Prefix** preserves the code length. Only the leading DC bits can change.
- **Plane** preserves each luma plane byte count. Spare bits can absorb
  a longer prefix. Chroma and every slice offset stay fixed.
- **Frame** allows slice boundaries to move by at most eight bytes either
  way. The final length and every frame offset stay fixed.
- **Nearest** allows frame sizes to vary. It minimizes the chosen
  quantized DC error without a slice or frame length constraint.

Select the lexicographically smallest sum of two costs.

1. Number of luma blocks times (mk−32D)² per slice.
2. An upper estimate for touched bytes in that frame. Count the new luma
   byte length plus six if the incoming balance is nonzero or the code
   length changes. Otherwise count the new prefix rounded up to bytes
   when k is nonzero. Add chroma bytes for nonzero outgoing balance and
   two table bytes on a slice resize.

For frame mode, run dynamic programming in source order using the signed
cumulative byte difference as state, starting and ending at zero. Other
policies select independently with a zero incoming balance. Enumerate
incoming balances from −8 to +8, prefix lengths ascending and negative DC
before nonnegative at each length. Keep the first equal score. Time and
memory are linear in slice count for this fixed band. The model optimizes
DC error inside these constraints. It makes no global perceptual claim.

## Verification

The independent [Python oracle](../../benchmarks/media/prores.py) uses
bit strings and FFprobe packet locations. It decodes each target with
FFmpeg and measures luma error and chroma identity. Rust tests exercise
malformed/truncated samples, packed vectors, feasibility, seeks, frame
bounds and version rejection. Both peers verify complete reconstructed
file digests. See the generated study for nonzero errors and failures.
