# ADR 0009 — Independently addressable prediction errors

**Maturity:** Experimental

- **Status:** Accepted
- **Date:** 2026-12-26

## Context

Random dither across an entire image defeats unchanged-chunk reuse. Even
when each error takes only two possible values, runs of literal corrections
can be larger than the original. The receiver already has the complete
source on a subsequent sync. We want to use this information while retaining
ordinary byte identities, bounded reads and exact reconstruction.

## Decision

Add kind 5 to the [byte recipe](0005-verified-byte-recipes.md) grammar.
A predictor derives a same-size stream P from the old version. Store only
nonzero blocks of (target − P) modulo 256. Replay adds each error byte with
wrapping addition. Predictors and entropy blocks use integer arithmetic.
A conventional add can always fall back to ordinary storage.

### Directory

After the existing eight-byte magic and kind 5, store a u32 byte count
followed by one complete encoded kind 2 recipe (at most 65,536 bytes). Check
the inner tag before decoding. Require start zero, one repetition, no
corrections and length equal to the entire pinned file. Then a u32 count
and 1…1,048,576 strictly increasing entries, each consisting of a zero-based
block index (u32), encoded object length (u32), and 32-byte chunk hash.
Integers are little-endian. No padding or trailing bytes. Retain the 48 MiB
outer bound and [recipe graph limits](0005-verified-byte-recipes.md).

Block size is 4 MiB through 4 TiB and 16 MiB above that through 16 TiB.
The final block may be shorter. Reject a block starting past or at EOF.
An absent block means zero error everywhere. A present block is an ordinary
content-addressed chunk with 14…13+n bytes, where n is the exact extent
implied by the directory. Repeated references to one object cost one payload
on an initially empty receiver. They must agree on both lengths.

### Error object

Use ASCII `DITSERR` followed by version byte 1, one method byte and n (u32).
Method 0 carries n literal errors. Other methods require a body strictly
shorter than n bytes. Subtract 1 from the method byte to obtain a lag from
{0, 1, 2, 3, 4, 6, 8, 12, 16, 24, 32} strictly less than n. Lag 0 codes
the errors directly. Otherwise code the first lag errors directly, followed
by each error minus the error one lag earlier modulo 256. Reverse with a
forward running sum at that lag. Reject an all-zero decoded block.

For the entropy body, store the number of occupied symbols minus one (u8),
then each symbol (u8) and its frequency minus one (u16) in strictly increasing
symbol order. Frequencies sum to M = 65,536. Reserve one per observed symbol.
Distribute the remaining units proportionally to actual counts, rounding
down, then awarding one each in decreasing remainder order, ties by smaller
symbol. The decoder checks this table against the decoded counts.

Use byte-normalized [range asymmetric numeral systems](https://arxiv.org/abs/1311.2540)
with L = 2²³. For frequency f and cumulative start c, encode symbols in
reverse, starting at x = L. Emit low bytes, shifting x right eight each
time, while x ≥ 32768 f. Set x = floor(x/f) M + (x mod f) + c.
Store x as a u32 followed by the emitted bytes in reverse order.

To decode, require L ≤ x < 256 L. The slot x mod M selects the unique
symbol whose interval [c, c+f) contains it. Set x = f floor(x/M) + slot − c.
Read bytes into the low end of x after shifting left eight until x ≥ L.
After n symbols require x = L and exhaustion of the body. Every operation
fits in unsigned 32 bits except count normalization, which uses 64 bits.
Reject missing input, excess bytes, other methods and unknown versions.
Choice of lag, literal versus entropy coding, and choice of predictor are
encoder decisions. Different encodings have different object hashes.

### Publication, compatibility and verification

The receiver handshake adds recipe generation 4. Peers at that level accept
generations 1 through 4. See [ADR 0005](0005-verified-byte-recipes.md)
for later additions. Earlier clients reject generation 4. Upgrade every participant
before use. Existing entries retain their identities without migration.
Export via `dits cat FILE -s REV -o NEW` to transfer a flattened version to
an older reader. Keep independent backups.

Include the pinned tree and every referenced error object in sync,
reachability, garbage collection and storage accounting. Verify the
block hash and declared lengths on reads. Reconstruct the complete version
and require the original independently computed BLAKE3 hash before staging
or publishing. This kind takes the full verification path. A partial read
cannot certify an entire version. Indexed range publication remains limited
to its supported operations.

## Consequences, alternatives and tests

A block can be decoded independently using only that block and its source
range. A single seek can pay for decoding an entire block. At most one
decoded residual block per layer is cached. The writer scores unique objects
before publication, holds up to 16 MiB of possible payload, and regenerates
the remaining winning blocks against recorded hashes. High-entropy exports
can still need all their bytes. The estimator is a heuristic and can miss
smaller representations.

Literal runs remain useful for isolated changes. General compressors can
outperform a zero-order model on long-range patterns. The selected model
has a bounded integer decoder shared by the native and portable engine.
Its independent encoder vectors, malformed cases and randomized round trips
are in [core tests](../../packages/dits-core/tests/residual.rs). Network
publication, repeat, repair and corruption checks are in
[peer tests](../../apps/cli/tests/sync_graph.rs).
