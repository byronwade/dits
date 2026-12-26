# ADR 0014 — Read reversed fixed-width samples without a copy table

**Maturity:** Experimental
**Decision:** Accepted for Rust readers and generation 10 peers

## Problem

A horizontal mirror moves nearly every pixel. Reversing time changes the
order of audio instants while the channel order within each instant stays
the same. A table of individual source copies would scale with the number
of samples. Reversing individual bytes can corrupt multibyte data.

## Decision

Extend the v1, kind 3 assembly in [ADR 0005](0005-verified-byte-recipes.md).
Instruction tag 6 takes five shortest-form unsigned base-128 integers,
low group first. In order these are the absolute start, bytes per item,
items per group, padding bytes after each group and group count. The byte
order inside one item and every padding byte are preserved.

Let U be the item size, K the items per group and P the padding.
The stride S is UK + P. For group-relative byte i below UK read
U(K − 1 − floor(i / U)) + (i mod U) within the same group. For all
remaining bytes read i itself. The mapping is its own inverse. No header
parser or third-party decoder participates in replay. The same definition
can represent rows of packed pixels, PCM sample instants, full frames or
a channel swap.

A reversal must have positive item size and group count, at least two
items per group and lie inside the one immutable source. Check all
arithmetic and enforce the 16 TiB logical length limit. Exactly one
reversal is allowed in such an assembly. Any nonempty prefix or suffix
is exactly one COPY at its original position. No other pieces are legal.
The resulting length equals the original length. At most two reversal
layers are permitted on a source chain to bound fragmentation under
nested seeks. Earlier limits on the entire chain also apply.

Read complete groups together, with at most two partial groups at the
edges. A partial item needs only its corresponding subrange. A single
reversal stage requests the same total number of logical input bytes as
output bytes. Chunk retrieval, verification and underlying disk reads can
be larger.

## Compatibility and alternatives

Older recipes and ordinary byte objects keep their identity and encoding.
Generation 10 peers accept generations 1–10. Earlier peers reject the new
advertisement before transfer and earlier parsers reject the new tag.
No automatic repository rewrite occurs. Upgrade both sides before use.
To return to an older implementation, stream the chosen bytes with a new
reader into a fresh ordinary import. Existing refs and histories require
a capable reader.

The existing literal and copy operations remain available for arbitrary
reorders. Header hints and inferred multiples of the byte length may miss
a transformation. A guessed permutation must reproduce the entire input
before publication. A miss uses ordinary exact ingestion. Authored raw
operations require the operator to supply correct item boundaries. An
incorrect grouping can be valid bytes with the wrong media semantics.

## Enforcement

`packages/dits-core/tests/reverse.rs` covers a fixed wire vector, rejected
lengths and encodings, arbitrary partial requests and inversion. Existing
assembly vectors retain their original bytes. CLI tests cover authoring,
reading, staging, unsupported layouts, padding and stereo channels.
`benchmarks/media/reversals.py` provides independent targets and the sync
harness checks byte equality before and after transfer.
