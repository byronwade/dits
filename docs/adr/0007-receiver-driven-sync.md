# ADR 0007 — Receiver-driven branch transfer, v1

**Maturity:** Experimental

- **Status:** Accepted
- **Date:** 2026-12-25

## Context and decision

Two studios that already have a master need only exchange missing immutable
dependencies and the new history. A peer must never control a receiver-side
path. Copying the entire object directory would also copy a Git database's
hooks and configuration, include private staging objects and miss frozen
payloads. A public write service would require a separate trust model.

Use a **read-only source**, a single named branch and one receiver. Local
paths and HTTP(S) use the same graph traversal. `sync` and `pull` receive a
branch. `push` works for one local path by reversing the two roles.
`fetch-objects` takes the source HEAD graph only and never changes a ref.
Local clone includes all branch and tag tips and detached HEAD. No forced
updates, remote writes, automatic merges, pruning or remote-tracking refs.

## HTTP framing and compatibility

The [generation 10 reader](0014-record-reversal.md) accepts generations
1 through 10. A sender advertises its own generation for every branch.
An older receiving implementation can therefore refuse even a branch
with only old operations. Upgrade both peers before transfer. No automatic
migration takes place.

Below `/repos/<repository>` these requests require HTTP status 200,
Content-Length and one complete body. No redirects, cookies, credentials,
CORS or remote-provided command lines. All paths and query components are
encoded as URL components. Repository names have one normal component.

- `GET v1/branch?name=<branch>` selects an immutable tip. The reserved
  `HEAD` requests the attached or detached HEAD. The JSON response contains
  exactly the integer fields `protocol` (1) and `recipe` (the sender’s
  capability generation), and string
  `head`, 64 lowercase hexadecimal digits. Reject unknown fields, wrong
  versions, bad names and responses above 4096 bytes. JSON member order is
  irrelevant. This control message is outside the content graph.
- `GET v1/<kind>/<id>` requests one immutable object. The binary response
  is the complete uncompressed body. Use the new receiver on both sides.
  A server without the v1 branch response cannot be used. There is no fallback
  that imports arbitrary path lists. `HEAD` requests can determine an
  otherwise unknown object length while planning.

| Kind | Body | Verification | Ceiling |
| --- | --- | --- | --- |
| `commits` | recorded UTF-8 JSON | embedded ID and recomputed commit ID per ADR 0004 | 16 MiB |
| `manifests` | exact original UTF-8 JSON | BLAKE3 of the body, path and tree validation | 256 MiB |
| `chunks` | ordinary bytes or tagged recipe program | BLAKE3 and recorded length | 64 MiB |
| `blobs` | container structure | BLAKE3 | 64 MiB |
| `text` | uncompressed Git blob content | Git blob OID and entry length, then file BLAKE3 | 32 MiB |

IDs are 64 lowercase hexadecimal digits for Dits or 40 for embedded Git text.
Only the typed ID selects local storage. Reject noncanonical IDs, symlinked
object paths, truncated or oversize bodies and embedded metadata paths.
Existing readable objects keep their identity. The ref lookup is the only
HTTP body normally needed when everything is present. Prior path-based
inventory endpoints are legacy read-only interfaces and do not drive imports.

## Order and recovery

1. Snapshot the receiver ref. Walk all parents from the selected source tip,
   validating existing commits locally. Reject a divergent tip before writing
   any objects. Limit pending missing commit bodies to 128 MiB. Cap commits
   and manifests at 1,048,576 each and unique objects at 4,194,304.
2. Follow manifests, MP4 structure, Git blobs and recipe dependencies. Count
   each typed ID once. Reuse present data after verification. Never replace
   an existing corrupt receiver object silently. A byte budget limits new
   object bodies, excluding control messages and headers. A dry run can fetch
   missing graph descriptions, including recipe literals. It estimates media
   lengths and does not certify the sender's payloads or predict file conflicts.
3. Install verified immutable objects atomically and flush them. A failed
   transfer can leave unreferenced objects for a later attempt. Before changing
   a ref or after fetching missing content, verify distinct versions with the
   regular materializer. This can read more logical bytes than were sent.
4. Lock the receiver, recheck the previous ref, and reject an update to a
   branch held by another working tree. For the active branch apply the normal
   conflict checks, checkout and index update first. Advance the branch last.
   Choosing an unused destination branch avoids checkout. An interrupted
   checkout can require recovery as in ADR 0006.

This protocol checks correctness relative to a selected tip, **not** authority
over that tip. The alpha server has no authentication and exposes repository
data, including retrievable objects outside the selected branch. Use only
loopback or an isolated trusted network. For large histories the local
verification cost and a request per missing object remain tradeoffs. No
claim about public hosting, hostile servers or concurrent external writes
is implied.

## Enforcement

[End-to-end tests](../../apps/cli/tests/sync_graph.rs) exercise actual HTTP,
Git text, fresh and repeated receivers, object caps, divergence, retries,
corruption and wrong versions. [Transfer tests](../../apps/cli/src/store/sync.rs)
check typed addressing, symlink refusal and incompatibility with path lists.
