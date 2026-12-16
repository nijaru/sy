# Destination-driven execution

**Historical proposal, not the current contract.** “Current implementation”
below refers to the 0.6.x client-side planner and v5 wire protocol. The
rewrite adopted destination-side reconciliation, not every proposed
mechanism or migration criterion. For example, ordinary mirrors defer
deletion but do not preflight the whole tree, and remote transfers verify
the reconstructed stream rather than rereading the stage. Use the
[architecture](architecture.md) for the contract and [implementation notes](clean-slate.md)
for current limits and evidence.

## Why replace the core?

On [nested PULL edits](benchmarks.md#batch-nested-pull-directory-finalization),
moving 700 directories under seven more ancestors changed the zero-delay
median from 138 to 190 ms for sy and 127 to 128 ms for rsync. Both sy
cases already use file pages. Changing the page threshold cannot fix that
difference. At +30 ms, sy took 532 ms versus 354 ms for rsync. These are
process pipes with delayed peer output, not live SSH.

Two separate problems matter:

- **Time before useful work.** In a [nested profile](benchmarks.md#descriptor-growth-and-nested-pull-costs),
  discovery and planning took 93 ms, including 8 ms in the seal. Removing
  the seal alone cannot recover the whole gap. Let independent work start
  before the last subtree is known. On PUSH, compare at the destination
  instead of shipping its listing out and sending questions back.
- **Work that grows with depth.** Represent shared ancestors once. Avoid
  reopening a source directory solely to get a later timestamp. Today
  seven sequential ancestor requests could expose seven reply delays;
  measure the actual critical path rather than subtracting seven delays
  from a benchmark. Destination postorder still matters.

The [512-transfer boundary](benchmarks.md#dense-pull-updates) illustrates
another cost of the existing design: one change in plan shape can switch
the entire executor. Do not carry that rule into the new engine. Small files
are ordinary records; large files add chunks, not a different scheduler.

## One algorithm, three placements

The initiator supplies typed operand intent, comparison, selection, limits,
preservation and preview policy. Validate support before opening operands.
The source advertises only selected entries and protection information.
The destination runs the same reconciliation code locally, on the PUSH
agent or on the PULL client. Return decisions and progress to the initiator
for preview, itemization and JSON. Do not transfer a second copy of the
destination tree to recreate the plan there.

1. **List a directory.** Emit its ID, parent ID, native component, source
   observation and ordered immediate entries, then an explicit successful
   end marker. List children separately. A selected leaf uses a single
   mapped slot, never a listing of its siblings. A contents-only root is
   not a copied directory.
2. **Compare locally.** Merge the source entries with the destination
   listing. Check kept, excluded, selected and predicted names together
   under the containing directory's rules. Use a separate bounded sort
   for folded keys when native byte order isn't enough. An end marker
   closes the name set, not the subtree or session.
3. **Release ready work.** Once the directory is qualified and working
   access is ready, enqueue independent child operations. Request only
   payloads or extra observations that comparison needs. Skip satisfied
   files without opening stages. A metadata-only item or a large basis
   does not disable small records elsewhere.
4. **Capture and publish.** Match requests to source-owned observations.
   Read one opened version, verify completion and signal success only after
   closing it. Bytes may stream into private staging earlier. The destination
   verifies preparation, admits the mutation, checks the expected binding
   and publishes each name. A failed input aborts its stage.
5. **Close a subtree.** Track outstanding child work and staging cleanup
   against the parent ID. Finalize a directory only when its listing is
   complete and its children, cleanup and required deletions have succeeded.
   Apply ordinary manifest mtimes locally, children first. Propagate completion
   to the parent. A failed child never releases a parent for normal success.
6. **Finish the run.** Require successful end-of-manifest, all requested
   outcomes, joined workers and required finalization before optional source
   removal. Recheck both endpoints while the connection is still live;
   a remote receipt cannot directly unlink a source. Require clean protocol
   shutdown and connector exit for overall success. Report confirmed work
   even if a later step fails.

### Directory records and bounds

Use session-local IDs and a bounded store of native component bytes. Each
directory record points to its parent. Each entry refers to its directory
and carries kind, size, timestamps, identity and requested comparison facts.
Keep destination observations local. Reconstruct paths for diagnostics and
native lookup as needed. An ID never substitutes for a binding check.

Validate ID ownership, parent references, component bounds, uniqueness,
ordering and completion. Reject cycles, duplicate endings and entries after
close. Keep a spillable source lookup for outstanding manifest entries;
release it when the receiver has explicitly closed requests for that
scope and no later operation needs the observation. A mirror may defer
requests until the whole scan completes. Spill those observations rather
than waiting for retirement to let discovery advance. On scratch exhaustion,
fail and drain instead of waiting for a request that cannot yet arrive.
Do not retain one descriptor per
directory or one full pathname per queued descendant. Spill wide listings
and deep continuations, including deferred parent completion state.

Aim for one ordered merge linear in the two listing sizes after sorting,
and one dependency update per child completion. Count actual path components
visited separately: reacquiring an evicted directory still costs a walk.
Limit resident bytes, open handles, pending records and scratch independently.
A directory larger than the receive window must make progress by consuming
records into bounded storage before its end marker arrives.

### When streaming must wait

| Operation | Required scope |
|---|---|
| Ordinary tree | Complete immediate names and required checks in the parent. No wait for unrelated descendant listings. |
| Preview | Run comparison and checks to completion without any writer or destination creation. Report a failed preview as incomplete. |
| Mirror | Finish both scans, source-ignore queries and the complete deletion-limit check before writes. Defer exact candidate deletion until main work and cleanup succeed. |
| Backup or hardlink preservation | Reserve all potentially conflicting outputs or finish group planning before affected effects. Use a spillable whole-run plan if scope cannot be isolated. |
| Source removal | Retain strong equality and completion observations through destination success. Recheck both endpoints before each source unlink. |
| Permission-sensitive directories | Establish working access before children. Keep late source checks and destination binding checks for required final metadata. |

These are dependencies in one engine, not permission to fall back to a
different comparison policy. For example, a mirror with 70 changed files
and too many deletions must still write **nothing**. In an ordinary copy,
a later unreadable subtree may leave those 70 files published.

## Native execution

Use long-lived, joined blocking workers for filesystem operations. Keep
Tokio for asynchronous transport, coordination and cancellation. Workers
take ready work; do not reserve half the pool for idle directory tasks.
Local copies use direct native copying, sparse extents or reflinks where
qualified, without encoding a loopback manifest on the wire.

The common path needs a directory, an input and a pending file. Create an
exclusive stage in an owned private namespace or use a qualified unnamed
inode. Reuse private directories when ownership, mount, access and cleanup
permit it. Apply metadata and verify content before publication. For creates
use native no-replace where available. For replacements compare the expected
file immediately before rename. Report errors after the effect separately.
Keep exchange, linked inodes, backups and uncertain network effects out of
the ordinary single-link path. See [capture and publication](architecture.md#capture-and-publication)
for the checks the rewrite actually uses.

## Remote streams

Use a small number of logical flows on one framed connection. They are not
one socket per flow or one stream per file. The same binary still runs as
`sy __serve`. The connector starts and closes the channel; it does not
implement synchronization.

| Flow | Carries |
|---|---|
| Manifest | Source directory and entry records, protected slots, directory ends and terminal discovery status |
| Requests | Destination-selected IDs, requested observations, basis signatures and transfer strategy |
| Data | Small literals or bounded chunks, delta instructions, metadata, digest and capture completion or failure |
| Results | Preview decisions, per-name effects, errors, cleanup status and final counts |
| Control | Negotiation, credits, cancellation, drain and terminal status |

Validate requests against the source's authorized set, not arbitrary paths
supplied by the receiver. Bind each result to a session and operation.
For PUSH, the agent publishes under the requested policy after successful
capture, not after a second client command. For PULL, publication is local.
Neither data acceptance nor released credit means a name has committed.

**Progress rules:**

- Reserve capacity for encoded and decoded bytes and record counts. Empty
  files consume records. Respect both peers' budgets and explicit user
  ceilings. Never equate network flight with native worker or handle count.
- Drain manifest, request, data and result traffic concurrently. Reserve
  independent capacity for control and failure messages. Release input
  credit after consumption or bounded spooling, not after a later phase
  that depends on the same channel. Flush short tails without waiting for
  another request. Release native workers before waiting for a receipt.
- Keep a bounded outcome window. Retire a prefix only when gap-free;
  separately account for out-of-order commits. On failure close admission,
  drain admitted work, abort owned stages and preserve cleanup errors.
  If file 38 publishes before file 37 fails, report 38. If its receipt is
  lost, the remote caller reports uncertainty, never a blind retry.

## Migration and rejection criteria

1. **Build a representative vertical slice.** Exercise ordinary regular-file
   creates, replacements, skips, timestamp preservation and preview on local,
   PUSH and PULL. Include the real CLI, both processes, bounded discovery,
   late binding checks, staged verification, cancellation and partial results.
   Use an isolated development entry path, not a new public speed flag.
   Refuse unsupported combinations before effects. No synthetic manifest,
   known fixture layout or unbounded in-memory index.
2. **Prove or reject the architecture before porting advanced operations.**
   Compare interleaved release builds against current sy and rsync on flat,
   shallow, nested and deep trees. Test fresh, unchanged, sparse and dense
   edits, mixed sizes, low descriptor limits and two CPUs. Include zero and
   delayed pipes, then real SSH. Record first publication, last publication,
   discovery end, critical reply waves, component visits, elapsed time,
   CPU, bytes, memory and descriptors on both endpoints. Verify results
   outside timing. Separate gains from changed semantics by testing the old
   discovery barrier and late timestamp capture independently in the slice.
3. **Exercise failure boundaries.** Inject an error in a later subtree,
   a same-parent collision, a moved parent, a late target, source edits,
   cancellation, a lost receipt and a nonzero connector exit. Test a listing
   larger than credit, a blocked result consumer and corrupt spill data.
   Check partial results, retained old files, no foreign cleanup and no
   destructive work after failure. Keep the current suite for the old path;
   replace only assertions tied to deliberately changed behavior.
4. **Migrate and retire.** Bring over large-file strategies, filters,
   preservation, backups, groups, mirroring and removal with their contract
   tests. Version the private protocol and reject incompatible peers before
   operand access. Never switch engines after dispatch. Update public docs
   and release notes before switching defaults. Retire the old coordinator,
   global seal, page/chain protocol variants and shape-specific scheduling
   rules once coverage transfers. No durable sync database needs migration.

The main risk is that native filesystem work still dominates once the
replacement does equivalent work. If the slice cannot beat rsync on ordinary
nested trees or regresses existing strengths, isolate the remaining cost
before expanding it. Do not count skipped checks, missing outcomes or
unbounded buffering as wins. A simpler plan reader alone would preserve
the startup barrier and the PUSH planning round trips; rewriting the CLI,
codecs or native copy primitives would not address either.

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

## Current implementation

The rest of this document describes the existing v5 engine, not the target.
The client builds a sealed plan before execution in both remote directions.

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
