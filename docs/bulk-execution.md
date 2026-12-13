# Bulk execution for one-way sync

**Implemented for eligible fresh copies in both directions and dense PULL
updates, up to one directory level deep.**
The broader model below is a proposal, not a description of every transfer.
The [architecture contract](architecture.md) applies to both paths.

## Current implementation

### PULL capture

With automatic parallelism and adequate headroom on both peers, a sealed
plan with at least 512 file transfers can use `FETCH_PAGE`. Each journaled
leaf must create or update a regular file. Unchanged leaves omitted from
replay do not count toward the threshold. A single metadata-only leaf,
respelling or type replacement keeps the plan on the scalar path.

Scanned source files must be at most 16 KiB. Fresh copies require shared
private staging. Plans with updates also limit scanned basis files to
16 KiB and can use ordinary staging in each destination parent. Source paths
longer than 1,024 bytes disable pages. Plans with directory work still require
`DIRECTORY_PAGE`. Only shallow trees group sibling creates.
For nested updates the controller prepares directories in dependency order,
fetches file pages after all parents are ready, then finalizes directories
in postorder. Fresh nested copies keep the ordinary file window.

Extended preservation, hardlinks, backups,
deletion, compression, timeouts and rate limits keep their ordinary execution
paths. No protocol change is needed to fetch updates from a page-capable peer.

Discovery still uses individual wire entries. The native source walker
hands them to the agent in groups of at most 64, sending the first entry
immediately. The 256-entry budget includes the groups being filled and
drained. This is independent of the file transfer window.

For a fresh, unfiltered, shallow PULL, the client can collect up to 4,096
directory names (1 MiB of paths) during capture. A nonempty destination
scan or an over-budget set disables this optimization. One native worker
checks the predicted absences against the held root. Planning can reuse
the root write-access check for their children, but sealing still rechecks
every binding and discards the cache before execution.

Each of 64 controller slots owns one stream of up to 32 requests, including
empty files. A request record is at most 2,048 bytes plus a two-byte length.
The agent checks each source against its planned identity and size. It checks
metadata and byte reads against the parent identity and name recorded at open.
A different parent containing a hardlink to the same inode fails that check.
A single-pass read verifies and closes the input before encoding its bytes.
The reply binds the request digest to ordered records with metadata, literal
bytes and individual BLAKE3 digests.
The client verifies the entire reply before acknowledging the read. A bad or
missing record fails the run; the client does not retry the page as scalar work.

At most 2,048 records and 32 MiB of literal data can be in flight, plus bounded
descriptions, metadata and transport buffers. The agent charges one MiB per
active page against its existing scheduler. Up to four native readers capture
pages and release their slots before sending. The client uses up to eight native
writers for creates, or six if the plan includes updates. Each writer stages
one file at a time, applies the planned metadata, checks the staged digest
and publishes under normal admission. Creates require an absent name. Updates
use the planned destination identity at stage creation and publication, just
as scalar updates do. File pages open the prepared parent directly. A missing
or replaced parent fails the transfer; a leaf never creates ancestors.
The controller retains each slot through native completion and collects
per-file outcomes.
The ACK releases the agent, not the controller slot, and says nothing about
which files committed. Different pages can finish out of order.

On a native filesystem, consecutive siblings can reuse one private staging
directory in their destination parent, even when a page spans several parents.
The writer retires the previous directory when it switches parents and drains
the last one before releasing its slot, including on failure. Each file still
gets a new exclusive stage and its own identity and digest checks. Updating
files below the sync root does not require write access to the root itself.
The session still owns the shared pool for a fresh tree.

For fresh creates with shared staging on native Linux filesystems, the
first writer tests `O_TMPFILE` and
`linkat(AT_EMPTY_PATH)` by giving its file a name inside the shared private
staging directory. That file follows the ordinary named path. Once the test
succeeds, writers can keep new files unnamed until publication. They verify
that the held inode still has zero links, then link it directly into the
checked destination parent and verify the resulting single link. An abort
closes the descriptors without unlinking a name. Unsupported mounts and
kernels use named stages. A failed destination link is never retried.

Directory pages carry up to 32 independent siblings. The agent checks each
directory's identity and returns basic metadata in request order. Preparation
uses the result only to validate the source, then records each created
destination identity in journal order. After file publication and staging
cleanup, finalization **requests fresh observations** and applies the planned
metadata against those destination identities. Sibling creates already
serialize on the parent lock, so preparation uses one native writer while
keeping the source requests in flight. Finalization retains parallel workers.
Neither the early response nor the scan supplies the final timestamps.
Nested PULL updates prepare directories individually. During finalization,
consecutive siblings with the same parent can share a page. The controller
waits for unfinished descendants of every member before requesting metadata.
Separate pages under the same parent can run concurrently. A lone directory
uses the ordinary metadata request.

### PUSH publication

`PUBLISH_PAGE` covers fresh tree copies to an existing, empty destination.
The sealed plan must contain at least 512 file creates and no other work
except top-level directory creates. The client checks the source shape during
capture: regular files up to 16 KiB, paths up to 1,024 bytes and at most one
directory level. Both peers need automatic headroom. As with PULL, extended
preservation, hardlinks, backups, deletion, compression, timeouts and rate
limits keep the scalar path. So do source removal, pending or copied roots
and older peers. Directory setup and finalization retain their own windows.

The client closes every source before dispatch and admits each publish order
against both the run and connection. A page contains up to 32 ordered creates,
each with an ordinal, a bounded `WireFileBegin` (at most 2,048 bytes), a BLAKE3
digest and the exact literal. One checksum covers the complete request. This
pipelines the decision like scalar PUSH: the agent need not hold a prepared
file while waiting for another round trip. It checks the whole request before
staging, then checks absence, metadata, staged bytes and publication admission
for each name. A leaf order never authorizes creating a missing parent.

At most 64 pages carry 32 MiB of literals in total, plus headers, allocation
slack and transport buffers. Four client readers and eight agent writers work
independently of that limit. Each writer owns one private staging pool for its
page and opens one stage at a time. It drains the pool before replying.

The checksummed receipt binds the request digest and every ordinal. Within a
page, a writer confirms a prefix, reports the first failure (refused, uncertain
or committed with a finalization error), and marks the tail not started. A
cleanup failure after all commits still fails the run. Pages can complete out
of order, so a prefix says nothing about any other page. A missing or invalid
receipt leaves the dispatched names unconfirmed. Never retry them as scalar
work.

### Small-file PUSH updates

A nonempty destination still uses individual file streams. For simple
shallow trees with files no larger than 16 KiB on either side, automatic
PUSH can start with at most eight leaf workers when the namespace setup
reply takes less than 2 ms. This uses the same adaptive window as PULL:
if a sample of 128 transfers takes more than 20 ms, restore the normal
ceiling. Explicit parallelism, slower sessions and large bases keep their
usual windows. This changes neither the wire protocol nor publication order
within a file.

The agent can publish independent replacements without holding the shared
hardlink retirement lock through the rename and cleanup. This requires a
sealed destination namespace, a clean retirement history, and single-link
regular files at both the original and staged names. After admission the
agent rechecks the parent, original identity and link count, and the staged
file. Shared originals, groups and type changes still use the full checks.

Destination-state validation for these replacements runs when the private
stage is created, under its held parent, and again at commit entry and
publication. A whole-file replacement with no opened delta basis does not
repeat the root-relative walk at readiness; creates, COPY transfers and
PULL reconstruction keep their readiness check.

### PUSH directories

On peers that negotiate new-parent batching, the client can issue up to
16 independent requests at once, subject to the router limit. This applies
both to missing-parent predictions and to deferred uniform-profile and
write-access checks. Each request covers at most 64 paths. Older peers and
sessions with explicit idle timeouts keep serial checks. The client must
finish qualification and seal the plan before creating directories.

On a fresh PUSH eligible for file pages, peers with `PUSH_DIRECTORY_PAGE`
can also group up to 16 distinct top-level directories per mutation. This
requires timestamp preservation without permission copying. Sibling creates
share a parent lock, so fast connections admit at most four directory pages
at once. When both namespace setup and the empty scan take at least 20 ms,
the client retains the full negotiated window to cover the round trip.
Neither setting limits file pages. Deep trees use a separate direct-descent
chain format.

The agent decodes all names before starting work, then admits each mkdir
separately. Its ordered receipt returns the identities of the confirmed
prefix. After file publication and staging cleanup, the client recaptures
source timestamps and pairs each with its destination identity. The agent
applies them in request order, checking each binding and admission again.
Both phases stop the page on the first error and use the chain protocol's
prefix receipts. No receipt means no inferred success or automatic retry.

## Decision

Let the receiver request work well ahead of the writer. Bound that distance
by **bytes and records**, not by the number of open files. A session can have
thousands of small reads authorized, a few active source readers and one or a
few destination writers. No file needs a round trip to release a disk worker.

The planner still decides *what* may change. The source decides *how* to read
an authorized input. The destination decides *whether* a prepared change can
commit. The wire carries work and outcomes; it does not own those decisions.

### Why change the unit of work?

At `3db9217`, `src/engine/file.rs` opens the destination stage before calling
`ConnectedSource::capture_into`. `src/remote/serve.rs` holds a scheduler permit
through `serve_decoded_file_fetch`, which waits for an ACK. For ordinary PULL,
`PreparedFileOperation::publish` sends that ACK **after** local publication.
It closes the read transaction, not a remote publication. A lost ACK can leave
a committed local file. This couples source capacity to destination latency.

Even without disk cost, 2,800 independent files behind 256 slots require at
least 11 reply waves if each slot needs a reply before reuse. At 30 ms per
wave that's 330 ms before setup or directory work. The router already
coalesces writes. Packing the three parts of one response into one frame is a
useful CPU experiment, but it cannot remove that dependency. Widening the
same window opened too many descriptors on a nonempty destination in testing.

The [rsync pipeline](https://rsync.samba.org/how-rsync-works.html) passes file
indices from generator to sender and streams results to a receiver. Borrow
that separation. Unlike [Syncthing](https://docs.syncthing.net/specs/bep-v1.html),
sy has no replicated index or version reconciliation. Unlike [restic packs](https://restic.readthedocs.io/en/stable/100_references.html),
a transfer page needs no durable content address or repository lifecycle.
Don't prehash unchanged trees to build a deduplication index.

## Execution model

1. **Discover and reconcile.** Keep the ordered, spillable scans, namespace
   checks and sealed plan. Reconcile once, with the same selection, collision,
   comparison and deletion policy for all directions. An unchanged run creates
   no payload pipeline. A preview never opens a writer.
2. **Schedule ready work.** A bounded cursor reads the plan. It can send a
   run of independent ordinary creates ahead of native admission. Stop at
   dependency boundaries, including backup work, respelling, replacements
   and hardlink groups. Drain before switching to an exclusive operation.
   Never reserve future work across a barrier that needs the same capacity.
3. **Capture.** The source validates the selected path, identity and kind,
   checks the opened version, reads bytes and requested metadata, then checks
   the handle again. For small files one worker can do this for several
   records sequentially. Close the reader before handing off a complete record.
   A failed capture never emits a successful record for that item.
4. **Receive and apply.** Match each record to an outstanding authorized item,
   check its length and digest, then open a stage only when a native worker is
   ready. Apply the actual captured metadata and reuse the existing destination
   preparation, expectation, admission and publication operations. Report each
   result, not the size of the batch. A worker may process many files; a file
   owns its stage until commit or abort.
5. **Drain.** Join every admitted worker. Only successful completion, including
   required receipts and cleanup, permits the next destructive phase. Preserve
   deletion, directory finalization and source removal dependencies. Connector
   exit remains part of overall success.

**Local:** lower the same decisions to native work. Keep direct copying,
reflinks and sparse extents. No loopback protocol or mandatory digest pass.

**PULL:** the client owns the plan and issues read requests. The agent returns
captures. Only the client can admit local publication. A capture record is
not permission to mutate its destination.

**PUSH:** the client still owns the plan and captures the source. The agent
validates each destination binding and prepares the stage. Require an explicit
publish decision for each ID and report individual outcomes. Fresh creates can
carry the decision with the literal. Work that requires a later decision must
bound prepared stages independently of queued bytes.
A full prepared queue must still accept publish and abort decisions. Do not
reuse a PULL receipt as a PUSH commit, or promise the same latency for both.

## Proposed transport and resource ownership

Use one negotiated bulk operation on the existing framed transport. Keep
control and error traffic independently drainable. Start with a single ordered
producer per direction; don't introduce a general task graph or per-file
router entries. Keep large files, signatures and deltas on the existing
streaming path. Flush a short page on a boundary or when no additional ready
work is available; a partial page must never wait for its own reply.

| Message | Meaning |
|---|---|
| Request page | Session-local ordinal range and bounded list of native relative paths, expected identities, sizes and capture intent. Reserve reply capacity first. |
| Capture records | Exact requested ordinal, observed metadata, payload and digest, or explicit failure. Records can cross request-page boundaries in the response stream. |
| Retirement | Contiguous prefix of consumed records, not a commit count. The next request can carry released capacity. |
| Finish / abort | Confirm the final count and drain or cancel outstanding work. Missing records, extra data or premature EOF fail the operation. |

Use ordinals only within the current operation. Start with paths and expected
observations rather than an unbounded agent-side path table. Consider scan
indices only if lookup storage and cleanup beat resending names. Reject wrong
roles, ordinals, duplicates, size mismatches and oversized fields before
allocation or mutation. Version the schema explicitly. Select the old path
before dispatch when the capability is absent; never fall back after an
uncertain effect.

### Three independent limits

- **Flight:** the receiver reserves a slot and the maximum decoded record
  bytes, including metadata, before issuing a request. Count empty files.
  Bound encoded requests and outstanding descriptions too. The sender may
  not exceed the grant. Charge compression by decoded size. Reject records
  too large for the lane before dispatch; send them through ordinary streaming.
- **Native work:** use bounded, joined readers and writers. Charge descriptors,
  scratch and stages separately. Explicit worker limits and constrained peers
  remain ceilings. A read request does not reserve a destination handle.
- **Outcomes:** keep a bounded ring keyed by ordinal. Release payload bytes
  only when their last owner drops them. Release the outcome slot only after
  the result is recorded. If a slow item blocks ordered retirement, stop
  issuing work rather than growing the ring. A cumulative receipt is valid
  only for a gap-free prefix; it cannot encode noncontiguous commits.

Refill while work is draining, not after an entire window finishes. Initially
use fixed bounded grants. Later size flight from observed useful throughput
and reply delay, clamped to the two endpoints' limits. A scan duration alone
is not a network measurement. If the plan ends, flush remaining work without
waiting for another grant. Never hold inbound router permits while waiting
for native work or for a control message queued behind that same permit.

### Failure example

Files 37 and 38 are ready. Writer 38 publishes first. Writer 37 encounters a
late arrival. Stop new publication admission, preserve the arrival, join
already admitted workers, abort owned unused stages and report 38 as committed.
Neither the highest ordinal seen nor the last contiguous success describes
this result. If PUSH loses a receipt, report dispatched but unconfirmed names
as uncertain. Don't replay, mirror-delete or remove sources. Keep cleanup
and transport errors alongside the primary failure.

## Directory and setup costs

Treat observations, not mutations, as the first directory batching unit.
At preparation, request bounded groups of independent source directory checks.
Use the same ordered dependency window for working access and parent creation.
At finalization, **recapture** required source metadata after affected children,
staging cleanup and deletion. Return per-name errors; don't replace late
validation with scan metadata. A deep single chain and many siblings have
different dependency shapes. Never require collecting the entire tree in RAM.

Keep the existing phase barriers. Measure handshake,
scan, namespace qualification, plan sealing and shutdown separately. Combine
independent reads or messages before relaxing any barrier. Only then consider
admitting leaves under prepared parents while other branches prepare. Let idle
workers take ready work; a permanent directory/file split wastes capacity and
has regressed delayed copies in prior trials.

## Evidence and limits

A disposable feasibility test on Gentoo Linux 6.18, Btrfs, i9-13900KF, Rust
1.99.1 and rsync 3.5.2 used the [pipe relay](benchmarks.md) with 2,800 × 1 KiB
files. Six rotated samples per cell, median elapsed milliseconds. Delay applies
to peer stdout only. The comparison used `-a --no-perms` for sy and rsync.
Names, contents and descendant mtimes were checked after
each run, including the source. This is not an SSH measurement.

| Fresh PULL | sy `3db9217` | rsync | Probe: 256 ahead | Probe: 4,096 ahead |
|---|---:|---:|---:|---:|
| Flat, +0 ms | 358 | 86 | 61 | 61 |
| Flat, +30 ms | 822 | 307 | 434 | 138 |
| 700 directories, +0 ms | 674 | 94 | 77 | 71 |
| 700 directories, +30 ms | 1,260 | 346 | 632 | 222 |

The controlled comparison is **between the two probe columns**. Both used
32-record requests, one sequential reader, one writer, a manifest, separate
early and late directory reads, BLAKE3, staging and no-replace hardlink
publication. The larger flight could request the entire fixture before the
first file arrived. It did not open more destination files. At +30 ms the
wide ranges were 630–634 versus 214–230 ms. At +0 ms the flat sy samples
ranged from 140 to 549 ms; don't infer a stable baseline from that median.

The probe knew the fixture shape, kept its manifest in memory and omitted sy's
full planning, path confinement, negotiation, cancellation, cleanup and error
semantics. It used a single terminal acknowledgement. **It is not a faster sy
build.** The result supports decoupling read flight from open files. It does
not establish production parity, the right credit size, or the cost of a
fully checked receiver.

## Migration and rejection criteria

1. **Flat PULL.** Keep the [production comparison](benchmarks.md#flat-pull-pages)
   separate from the feasibility probe. Recheck elapsed time, CPU, stage
   counts, wait time and wire bytes when changing either window.
2. **Wide PULL.** Measure [both observation phases](benchmarks.md#shallow-pull-pages)
   separately from discovery and sealing. Test mixed sizes, slow consumers,
   empty files, nonempty destinations, deep chains and a narrow peer.
   Prove bounded memory and descriptor use on
   trees much larger than flight. Exercise corrupt and missing records, partial
   publication, late arrivals, cancellation and pipe saturation.
3. **PUSH and consolidation.** Reuse record encoding and flow control, not
   mutation authority. Test missing publish receipts and cleanup on peer loss.
   Once the bulk path wins with equivalent behavior, remove redundant small-file
   scheduling thresholds and per-file machinery for that workload. Keep scalar
   operations where they serve a different contract.

Compare against current sy and rsync on identical inputs, including unchanged,
sparse-edit and large-file controls, constrained links and real SSH. Reject a
new default that depends on unbounded lookahead, weakens the contract or cannot
beat the simpler implementation reliably on its intended workloads. If the
full receiver dominates, optimize its native work before adding protocol modes.
