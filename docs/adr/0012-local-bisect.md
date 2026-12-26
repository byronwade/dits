# ADR 0012 — Bound history searches to the current checkout

**Maturity:** Experimental

- **Status:** Accepted
- **Date:** 2026-12-26

## Context

A user searching for a bad export may need just a few samples from a
large revision. Checkout has different costs and local effects from
reading an immutable range. The previous bisect state belonged to the
shared repository, stored a growing copy of the history, selected an
untested midpoint without discarding the excluded half and could select
the last failing test instead of the earliest failure. Restoring a
detached start could move HEAD without restoring the recorded files.

## Decision

Keep one `BISECT` file in the working tree's state directory. The local
writer serializes one compact UTF-8 JSON object, without a newline. In
order it contains `version` (2), `original` (start commit), `branch` (initial
name or null), `no_checkout` (boolean), `good` and `bad` (commit or null),
and `tested` (count of intermediate classifications). Hashes are arrays
of 32 unsigned bytes using the local commit convention. Reject unknown
fields and versions, non-regular files, malformed data, files over 1 MiB
and counts over 64. Serialize modifications under the repository lock
using atomic replacement. Never include this state in a transfer.

The initial record is durable before any checkout. Follow first parents
backward from bad until good is reached. Reject equality, a missing or
unrelated ancestor, or an interval exceeding 1,048,576 candidates. The
search assumes one transition from good to bad along this line. A merge
can be the first bad revision even if it imported the change from another
branch. Do not rank incomparable merge parents by timestamp.

For n potential first bad revisions, an intermediate classification leaves
at most ceil(n/2). With one remaining, report the bad bound. Recompute the
next candidate from the two endpoints. A normal search uses the same
preserving checkout as other commands, checks the candidate before
accepting a classification, and can reselect the saved candidate with
`resume`. If advancing the search fails, the previous state is still
available to resume or reset. Reset to the original revision, reattaching
the original branch only when it still names that revision and is free.
A moved branch remains untouched. A no-checkout session neither moves
HEAD nor changes the index or working files, including at reset.

Retain the search endpoints and initial commit in reachability. Do not
retire a linked worktree containing a session. A single repository-wide
session or an unprotected detached checkout would lose these properties.

## Compatibility and verification

This is disposable local operation state. It introduces no new object,
manifest, wire, repository or file identity. Finish a session before
changing client versions. Read the earlier unversioned state only to
retain its references and support explicit reset to its saved branch or
detached hash. Its recorded search order is unsuitable for continuation.
Previous sessions had no separate origin for linked worktrees. The legacy
file is handled at the main tree. Unreadable or oversized state stays
in place for review.

The storage tests in `apps/cli/tests/store/bisect.rs` exercise every
transition in a short history, the one-candidate case, reversed and
unrelated bounds, detached reset, dirty checkouts, independent worktrees,
the historical representation, malformed input and a direct range read
from the revision printed by `bisect current`.
