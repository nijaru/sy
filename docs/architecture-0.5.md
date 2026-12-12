# sy 0.5: a modern file synchronizer

This design started with the breaking 0.5 rewrite and still describes the sync
engine's target and safety contract. `README.md` owns delivered behavior.
Internal interfaces and the private wire protocol are not compatibility
requirements.

Build the file-sync equivalent of grep → ripgrep or find → fd: useful everyday
operations, efficient algorithms, good defaults, and predictable failures.
Keep familiar rsync behavior when it fits this scope: operand layout and
trailing slashes, explicit mirror deletion, dry-run previews, quick checks,
and archive-style preservation. Change defaults or semantics only for a clear
safety, performance, or usability benefit. Test those behaviors against
current rsync, and document intentional differences. The private protocol
and implementation do not need to match.

## Product and support boundary

0.5 targets one-way local copy and SSH PUSH/PULL on Linux and macOS: selected
files and directory trees, dry runs, comparison, filters, mirror deletion,
symlinks, preservation, backups, hardlinks, and optional source-file removal.
Capabilities and limitations must agree across help, implementation and tests;
an unimplemented flag is not a completed feature.

One binary is both CLI and private remote agent (`sy __serve`). OpenSSH is the
first connection provider, not part of reconciliation. Future Rex connections
or other useful integrations should reuse the engine and file operations.
0.5 is a one-shot command. Watch mode and command hooks are not part of the
release target; an external watcher or script can invoke `sy`. Filter files
cover reusable selection rules without a separate template subsystem. Rex,
object stores, bidirectional replication, a persistent sync database, automatic
remote installation, and Windows synchronization are outside this release.

For 0.5, refuse remote SOURCE following and removal, directory-over-leaf
replacement, and nonempty directory replacement. A leaf may replace an empty
directory in tree sync only where native exchange is supported. These are
release limits, not invitations to add a second executor or an unsafe fallback.

The contract is observational file synchronization:

- A scan is not a snapshot. Files that change can be retried on a later run;
  there is no whole-tree point-in-time view or rollback.
- Regular replacement files are privately prepared before publication. Atomic
  visibility, recoverability, and power-loss durability are separate properties.
- Successfully published work may remain after a later failure. Report that
  progress and the failed operation without implying rollback.
- Do not intentionally write SOURCE bytes or preservation metadata. Source
  removal is an explicit final operation, never a consequence of copying.
- Support normal concurrent-writer detection, not arbitrary hostile same-user
  manipulation of process-owned staging, scratch, mounts or namespace history.
  Do not claim atomic compare-and-swap from separate stat and rename syscalls.
- Reject obvious self-sync and overlapping operands when endpoint identities
  are comparable. For ordinary local copies, check roots at setup and validate
  the specific source and destination bindings used by each operation. At
  setup, protect the local source operand's lookup dependencies, including
  intermediate symlink hops inside the effective destination or backup root.
  Do not replay that lookup history, scan mounts, or perform a source-wide
  check to authorize each destination write. Do not claim to detect every
  overlapping view created by bind mounts or remote aliases. Different SSH
  names do not prove different filesystems.

## One engine, explicit I/O owners

```text
CLI / configuration
        │
        ▼
Run coordinator
  discovery → comparison / plan → bounded preparation → publication
        │                                             │
        └── successful discovery + main work ──> deletion
                                                      │
                                              directory finalization
                                                      │
                                            optional source removal
```

| Owner | Responsibilities |
|---|---|
| Run coordinator | Policy, operand mapping, discovery success, work admission, dependency ordering, cancellation/drain, deletion gates, results |
| Source session | Enumeration, opening selected inputs, handle-bound bytes/preservation, per-file change detection, explicit final removal |
| Destination session | Inspection, directory setup, private staging, expected-destination checks, publication, backups, deletion and cleanup |
| Byte strategy | Populate staging with whole/native/sparse/reflink/delta copying; no publication or deletion permission |
| Remote session | Encode the same source/destination operations, bounded multiplexing, capability negotiation and connection lifecycle |
| Connector | Establish an authenticated channel, report peer/exit failures, finish or abort the connection |

Local and remote sessions implement the same semantic operations. Do not keep
LOCAL/PUSH/PULL planners or executor hierarchies that repeat policy. Local
optimizations may use actual descriptors; shared semantics do not require
sending local bytes through network framing.

Keep the endpoint contract about filesystem synchronization. Do not create a
universal provider abstraction for hypothetical object stores, terminals or
network filesystems.

## Inputs, paths and filtering

Classify operands once. Keep source name, destination name and logical comparison
key distinct, including a selected file copied under a different name. Selected
leaves must not enumerate, delete or modify their parent siblings. Trailing-slash
and basename behavior belongs to this mapping, not ad hoc transfer branches.

Use native paths locally and opaque native filename bytes on the Unix wire;
never round-trip through lossy UTF-8. Validate relative protocol paths, component
counts and lengths before filesystem access. Reject absolute paths, `..`, NULs,
and wrong operand/role requests. Resolve destination parents through held
no-follow directory handles rather than validating a string and later following
it. User-selected root links are classified once; unexpected descendant links
must not redirect destination writes.

A directory copied under its source basename has a separate, pathless
operation. It binds the derived slot without following a link and does not
require a selected child to exist. Contents-only copies do not preserve
metadata on the operator-selected root. `--existing` prevents creation of a
missing copied root; `--ignore-existing` skips metadata on a present one; permission preservation
still refuses to populate a root whose working access is too broad.
Requested xattrs, ACLs and BSD flags on a copied root are rejected before
writes; they are still supported on entries inside a contents-only copy.
With permission preservation, create the copied root owner-only and isolate
inherited ACLs before adding entries. Do not widen an existing directory for
work; remove access not permitted by the source mode before populating it,
or fail if that restriction cannot be enforced. After child work and staging
cleanup drain, set the copied root's mtime before applying its final mode,
then admit SOURCE retirement.

Preserve modification times by default so a repeated bare copy can use the
size-and-time quick check. Size-only and nonzero-window quick checks still
require explicit `-t` or archive mode to avoid stamping unverified matches
with the source time. Explicit `--no-times` wins over `-t` and archive mode;
it does not change the comparison policy or the contents-only root rule.

Preserve source symlinks by default. Explicit following is a source policy with
cycle/depth/error handling, not a relaxation of destination path handling.
Negotiate that policy with the source endpoint; a connector may restrict what
source following it permits. Do not advertise confinement while silently
following targets outside the allowed source scope.

Include ordinary hidden files by default. Enable Git/VCS filtering only when
requested, not through a search library's implicit defaults. One selection
policy drives source enumeration and destination deletion protection. Source
rules—not destination `.gitignore` files—decide which destination-only names
are protected. Pruned directories protect their descendants from mirror
removal without requiring a hostile-relocation census.

## Discovery, planning and bounded storage

Enumerate incrementally with bounded worker admission. Order native names using
bounded run buffers and external merge sorting when necessary; do not replace
an unbounded tree map with an unbounded wide-directory vector. Deep traversal
must also bound descriptors and resident continuation state.

Merge the bounded scan streams directly for ordinary local metadata-only
comparison. For qualified no-follow local trees, compare each source name to
its original observation through the active directory descriptor and reuse that
stat for selection and the emitted candidate. Revalidate rooted directory
bindings on resume and at directory exhaustion; neither a leaf observation nor
an ordered prefix of the scan authorizes mutation. Where completed discovery
is needed before comparison, capture in bounded buffers and spill only when they
fill. Keep whole-input preflight
before execution where needed for hardlink planning,
destination-name collisions, deletion limits, or to release network receive
capacity before comparison issues another RPC. These are specific dependencies,
not a requirement to materialize every scan or every action on disk. Capture
must observe producer completion, not just iterator EOF. A tree PUSH can overlap
its bounded SOURCE capture with read-only destination setup and discovery.
Keep both owners through completion or drain; neither scan authorizes writes.
Report phase, counts, and current activity without guessing totals. Pipelining
must preserve the same deletion and collision guarantees.

The merge planner records compact actions and dependencies, not open descriptors
for every entry. Scratch may scale with entry count; RAM, descriptors and active
work must stay bounded. Prefer sequential records with bounded lengths and
owned cleanup. Use a disk index only for work that needs random lookup beyond
the memory budget. Do not retain cryptographic Merkle catalogues, authenticated
historical source indexes or scratch-repair protocols.

Check destination name collisions using the supported filesystem's case and
normalization behavior. Do not assume an OS-wide Unicode rule. Refuse ambiguous
collisions before modifying their affected namespace, and run the same planning
checks in dry-run mode without creating destination parents or staging there.
On APFS destinations (local sync, SSH pull or SSH push), keep the exact-name
streaming merge for local metadata scans; only original unmatched slots may be
reclassified, before the delete plan is sealed. Enumerate pruned SOURCE names
as protection-only records, without inspecting their contents or claiming an
output. A native alias lookup can protect an unmatched OLD slot without
superseding an exact pair or selected claimant. Where native lookup cannot
establish a relationship, still check retained names for ambiguous collisions.
Refuse a retained alias to an OLD directory rather than risk deleting its
descendants. For older SSH peers
without the required observations, refuse affected deletions under parents
that are not byte-exact.

Rename only observed single-link regular leaves under exact parents. A held
parent and native literal-name lookup must prove the alias before a single
no-replace rename. For pull, revalidate the scanned SOURCE with a read-only
metadata capture before local mutation admission. For push, the client
revalidates the scanned local SOURCE before requesting the rename, and the
agent re-proves the alias and destination identity under the sealed namespace.
Neither check snapshots SOURCE. If a dispatched rename loses its result, report
that it may have committed and stop before deletion. Do not infer identity from
a Unicode key or fall back to a two-hop rename.

Plan all destructive candidates and enforce requested deletion limits before
performing destructive work. Filters and incomplete/unreadable source scope
must never become evidence that the destination should be empty.

Choose process admission before runtime startup. A detected small Linux cgroup
v2 limit or small Unix descriptor limit narrows the file window, async workers,
stat prefetch, and transport queues without changing the synchronization
contract. Constrained sorts limit merge fan-in so concurrent scans can both
open scratch runs; constrained nested copies use constant-descriptor traversal
rather than pinning both ancestor chains. Explicit worker limits are ceilings,
not requests to widen the SSH pipeline. Internal reservations do
not account for every allocator or kernel charge; they are not a process RAM
quota. Verify the real client and agent under separate caps, including failure
after partial publication.

## Per-file custody and publication

The main interface is an owned phase transition, not a set of booleans:

```text
prepare(action, bounded working capacity)
    → PreparedFile / PreparedLink / DirectoryAction

publish(prepared operation, expected destination)
    → Published / PublishedButFinalizationFailed / FailedOrUncertain
```

A prepared file owns its private stage, captured metadata and integrity result.
It retains no active SOURCE reader or bulk producer. Publication cannot reopen
SOURCE reads implicitly. Preparation failure aborts that operation's private
stage and leaves the old regular destination intact.

The receiver can bound joined native commit work separately from transfer
credit. Only an admitted file stream with a prepared stage and explicit
publish request can wait for a commit slot. A slot grants no mutation authority:
the native owner still takes late admission and proves the same bindings.
On disconnect, join cleanup for waiting stages and keep ownership of already
admitted commits. A commit slot need not be held while sending the receipt.

Open the actual source read handle and capture its current version before bytes
and requested preservation are read; verify it afterward. Use that handle for
both bytes and metadata. Discovery supplies a candidate, not an immutable
whole-run version. Detect a changed/replaced planned input where observed;
reconcile or report a source-change failure rather than attaching old metadata
to newly opened bytes. A per-file check is not snapshot isolation, and default
size/time comparison does not discover all edits with restored timestamps.
Edits after verified capture may not appear until another run; publication does
not reopen SOURCE to prove that a captured version is still the latest. A
qualified local native copy carries the opening candidate check into its held
read window; it does not need separate name-only checks before and after that
window.

Prepare required xattrs, mode/time, ACLs and compatible flags on private staging
before publication. Metadata that inherently conflicts with rename has an
explicit post-publication finalization result. Inaccessible required metadata
is an error; never temporarily chmod SOURCE to make a read succeed.

Do not accidentally mutate SOURCE through an existing destination hardlink.
For metadata-only regular-file changes, isolate a multiply-linked or otherwise
unqualified destination into a fresh stage before setters. A supported known
single-link file may use an explicitly non-atomic in-place metadata operation.
Hardlink reconstruction uses a fresh destination inode, never a SOURCE inode as
its writable anchor. Satisfied metadata should avoid setters.

Only selected, policy-eligible regular-file names participate in a hardlink group;
skipped or unselected aliases are untouched. Leave an already matching group
unchanged when its comparison and requested metadata are satisfied. Rebuilding a
group uses the new-file metadata policy once, not conflicting OLD-member defaults.
Incompatible explicit inode-level metadata demands fail planning. Publish members
atomically per name, not as an atomic group; report each confirmed publication
and any partial group failure. A failed group prevents source removal.

Keep stages on the destination filesystem, in an owned private namespace by
default. Refuse a write scope that cannot establish private owner-only staging,
including in preview. For local copies, SSH push, and SSH pull,
`--assume-exclusive-destination` asserts that the operator controls all access
to the mount for the full run. That assertion permits staging on
permissionless mounts with compatible preservation options. Only qualified
FSKit FAT stages may advance across driver-assigned inode changes. If exFAT
has neither no-replace rename nor hardlinks, the assertion also permits
absence-check plus rename. Read-only source use is independent of this policy.
Mounted filesystems that cannot prove OLD-preserving exchange never use it.

Use exclusive file creation and actual descriptors. Apply ordinary binding
and expected-destination checks at publication. On Linux, when an own link
survives private-name retirement, verify a no-follow observation pin on that
link against the existing seal before closing the private data descriptors.
FUSE, NFS and SMB can delay unlink while a private data handle stays open.
The pin change does not advance the seal or authorize any different inode.
After a successful private hardlink unlink in an isolated regular-file stage,
Linux FUSE may still be processing retirement. Retry removal of the original
stage directory for a bounded time only if it is now empty or contains just the
matching deferred link. Never unlink that hidden name. Preserve the first
verified link-count transition as the seal and report committed cleanup
failure if the directory cannot be removed.
For user-file retirement on those mounts, a pin on the retiring name can
become unobservable. When later work needs the post-unlink inode state, acquire a
separately verified surviving link before mutation. Limit witness lookup to
the declared root and affected mount, with bounded work and queue memory.
Refuse before the operation if no witness can be established. Source replay
closes its data reader before unlink and records a terminal unlink without
inventing an inode state when no later candidate uses it. On NFS and SMB,
require staged file writeback before publication. An ambiguous rename, link,
or unlink error stops destructive admission and retains the remaining names
for inspection. SMB and NFS configurations with unqualified server
permissions require the exclusive-destination assertion.

Staging privacy assumes no hostile same-user interference; do not invent
creator proofs that the OS did not supply.

Directory creation and existing-directory metadata are not atomic subtree
transactions. Create new directories with owner-writable working permissions,
then finalize their metadata after descendant work and deletion. With
permission preservation, create new directories owner-only and isolate
inherited ACLs before admitting children. For existing directories, check the
held name and advance its identity receipt after narrowing excess group/other
mode bits in preorder, before publishing any child. Refuse if comparison policy
requires retaining excess access or the working access cannot be bounded (for
example, a Darwin extended ACL can override mode bits). Never add working
access to existing read-only directories; report permission errors instead. SOURCE is never chmodded. On failure, newly
created directories may remain with working permissions as partial progress;
existing directories do not need a hidden permission-rollback mechanism.
For type transitions, never remove the last old copy before a replacement is
prepared. Use native atomic exchange where supported; a multi-step fallback
must retain the old value and have explicit recoverable-failure semantics.
Refuse an unsupported transition instead of silently using remove-then-create.
A directory conversion may expose incremental child progress; do not promise
whole-subtree atomicity. Nonempty directory discard requires explicit deletion
policy and known deletion candidates.

A backup is an ordinary destination operation with the same staging, resource,
collision and failure rules. If its publication must precede main preparation,
finish that phase first. Do not interleave backup publication through a callback
inside an active source transfer.

## Deletion and optional source removal

Mirror deletion starts only after both discovery producers and required main
work succeed and workers drain. Replay exact destination-only candidates in
depth-safe order. Recheck expected entries, do not remove newly arrived names,
and let an unexpected nonempty directory fail rather than recursively erasing
unknown children. Report required cleanup/finalization failures distinctly.

`--remove-source-files` is a separate final phase after successful destination
publication, deletion and required finalization. Quick equality alone is not
eligibility: require strong content equality and successful requested
preservation, then recheck both the destination binding/version against its
completion observation and the copied source binding/version immediately before
unlink. A changed or uncertain destination retains SOURCE. These ordinary checks
leave a check/unlink race; they are not a cross-host atomic operation.
For a selected followed file link, remove the link, not its referent. Directory
copies refuse link following combined with source removal: earlier unlinks
could invalidate later followed inputs. Retain source directories. Confirmed
unlinks may leave partial progress if a later one fails.

Retain practical completion records, bounded/spilled when necessary, not a
distributed proof ledger. Normal own SOURCE-unlink bookkeeping can be handled
within that drained removal phase. Unexplained source changes or uncertain
completion retain SOURCE. Do not run live-reader rebasing, DATA/ACCOUNTING epochs
or cross-host mutation grants to make ordinary destination retirement possible.

## Work and failure ownership

The coordinator bounds queued tasks before spawning them. Separately budget
filesystem work, resident buffers/signatures, CPU work and network streams.
Do not rely on Tokio's large default blocking queue as a resource policy.
Only the active working set retains stages and descriptors. Directory replay
looks ahead within separate entry and path-byte limits, without increasing
the number of active tasks. Independent branches may run concurrently, but
related actions and receipts keep journal order. Spilled finalization records
replay through a bounded read window that still validates each record.

Cancellation closes new work/publication admission promptly. A running native
worker still owns its descriptors and cleanup; cancelling an await does not
stop it. Ordinary shutdown joins admitted work and reports operation plus
cleanup/transport failures. Do not block an async executor thread in Drop or
silently detach fallible work.

Successful protocol work and no currently known connection failure permit final
deletion/source-removal admission. Final protocol shutdown and connector exit
happen afterward and determine overall run success: a later nonzero SSH exit
can leave confirmed deletions/unlinks as partial progress. Do not require a clean
final SSH exit before performing operations through that same connection.
Stop new destructive admission as soon as a connection failure becomes known. Cleanup
handles only run-owned artifacts, survives ordinary cancellation, and retains
artifacts when ownership is unclear. No automatic destructive crash recovery,
whole-run resume or power-loss durability is promised in 0.5.

## Byte strategies and libraries

- **Local:** prefer kernel/native whole copy into staging. Use reflink and sparse
  extents where supported. Local delta patching must beat whole copy including
  basis reads, not merely transfer fewer bytes.
- **Remote:** use incremental rolling-block delta for plausible large similar
  files; bound signature indexes and literal buffers. New/small/high-change
  files use whole transfer. An admitted corrupt or failed delta is an error,
  not a hidden whole-copy retry.
- **Integrity:** keep BLAKE3 inline on transmitted and reconstructed logical
  bytes. Verify remote reconstruction before publication. Local native copying
  does not require an extra full read by default; explicit verification and
  source-removal eligibility can require stronger checks.
- **Compression:** raw or adaptive low-level zstd, using reusable contexts and
  bounded decompression output. Send raw when compression does not help and
  reconsider incompressible streams periodically. LZ4 remains a benchmark
  challenger, not a second production codec without measured value.
- **Runtime and filesystem:** Tokio for I/O/process lifecycle; admission-limited
  blocking work; rustix for available typed Unix descriptor/syscall APIs.
  Retain small platform-specific wrappers for missing native operations.
- **Selection:** reuse `ignore`/`globset` with explicitly configured sync
  semantics. Do not add jwalk or a capability framework merely to be modern.
- **Delta:** retain the tested bounded streaming matcher unless a library
  demonstrably fits better. CDC/chunk stores are not the default for one-shot
  synchronization without a persistent reusable content index.
- **CLI:** retain the usage-rs facade and generated help/manpage/completions.
  Remove obsolete options and dependencies rather than preserving dead flags.

Thresholds, concurrency and compression profiles are measured policy constants,
not architectural truths or unverified performance claims.

## Protocol and future connectors

Use one exact **v5.0** schema. The package and private wire version are
independent. Send `ClientHello` and `SessionOpen` in one flush, followed by
`ServerHello` and `SessionReady` in one server flush. The separately decodable
hello carries the version and native path encoding. Validate the version,
encoding, operand role, intent, and field bounds before operand access.

Use one bounded length-prefixed frame format over generic asynchronous byte
I/O, compact typed Postcard/Serde control messages, and raw byte chunks for bulk
payloads. Keep the small fixed-header decoder: it checks length, kind, flags
and reserved bits before allocating a payload, and distinguishes a clean EOF
from a truncated frame. Do not add a second framing layer.
Bound fields, collections, nesting, decompressed bytes and aggregate in-flight
work before allocation; frame length alone is insufficient. Reject trailing,
unknown-invalid, wrong-role and wrong-phase messages.

Negotiate operand roles, preservation and following intent, and actual capabilities.
PUSH also carries the destination exclusivity assertion and permission intent.
Parent qualification reports the complete mount profile. Preflight uses it for
name, size, symlink, exchange, and timestamp rules and asks the agent to check
actual parent write access. With a compatible peer, a push to an existing
non-uniform tree can carry original directory profiles in its bounded scan
trailer. Peers with the batch capability can use up to four existing profile
frames, in scan order; other peers still accept at most one. The client accepts
a complete trailer or no trailer, never a partial profile set. Older peers
and scans too large for the trailer can batch verification of observed parents
against their original bindings.
After an empty destination scan, compatible peers can batch predictions for
new parents, rejecting existing names along each predicted path. A uniform
run may opt into these batches separately from OLD profile batches, and uses
individually verified predictions ahead of its default uniform hint. When
every prefix below the held root is proved absent, those predicted parents
share one root write-access check. Other parents qualify on demand. When
both peers support it, a single final write batch can ride with Seal: every
write check must pass before the native seal rechecks the recorded absences
and profiles. An explicit idle deadline keeps the checks separate.
Paths are protocol data, never SSH shell arguments. A SOURCE session rejects
ordinary destination mutations; optional source removal needs explicit intent
and its terminal phase. Single-directory creates under observed parent chains
can overlap on independent native parents. A per-parent lock serializes sibling
creation, and compound creation or work under pending ancestors still excludes
all overlapping directory creation in that catalogue. For delayed pushes to
an existing empty tree, compatible peers can run up to 16 related creates in
one request. The client groups contiguous direct descendants from its sealed
plan; the agent validates the exact chain before taking per-directory native
admission. Independent chains can overlap. A receipt confirms an ordered
prefix and records where execution stopped. Without a trusted receipt, the
chain is unconfirmed and is not replayed. Preparation still drains before
file work. After the file, staging and deletion barriers, a separately
negotiated timestamp-only chain can finalize up to 16 directories in
child-to-parent order. The controller waits for other descendants of the
shallowest member and captures each SOURCE timestamp before sending the
chain. Each receiver operation proves its own observed destination identity
and obtains native admission; receipts confirm only the completed prefix.
Shallow plans, constrained peers, older peers and stronger preservation
keep individual requests. On delayed automatic pushes, a negotiated wider
file window admits 256 concurrent PUSH files (both routers raise their
active-stream cap to 512); a file retires only after both its ready and
acknowledgement frames arrive.

Copied-root controls are pathless and role-checked:
PULL reads metadata from its held SOURCE, and PUSH prepares and finalizes its
copied destination at drained barriers. A PUSH peer cannot use an ordinary
first-child acquisition to bypass copied-root preparation. Session-scoped operation IDs are handles, not global
filesystem identities or cryptographic source references.

File capture and publication are separate events. PUSH acknowledges verified
private capture before a separate Publish. An ordinary absent create checks
for arrivals on its original held parent when entering native publication;
the native commit still validates the sealed ancestry before the effect. PULL
closes its source producer before local publication. A capture acknowledgment
does not mean destination success. Normal file completion carries the actual
required result; no second SOURCE proof exchange is added afterward.

Multiplex independent files with bounded fairness. A constrained agent declares
a one-file window in ServerHello, which the client applies before opening
requests. An agent with headroom can advertise a 128-operation PUSH window.
The client considers it only for automatic scheduling of a large, basic fresh
copy. Both sides need descriptor and process headroom, and the shorter of the
completed Namespace Begin and empty OLD scan requests must show delay. This
changes scheduling and its byte budget, not namespace or staging authority.

For automatic PULL, a wide router and process headroom on both sides allow
128 small whole-file fetches with a 32 MiB client working budget. The first
SOURCE entry must take at least 20 ms after the scan request (including
enumeration, not SSH startup), and all scanned regular files must be planned
creates, at least 512 files of at most 16 KiB each. Explicit worker limits,
timeouts, rate limits, compression, deletion, backups, hardlinks and extended
preservation keep the ordinary budget. The SOURCE keeps its 64 MiB byte
ceiling and holds each fetch permit through capture acknowledgement. Older
wide routers may queue requests behind a 64-fetch scheduler.

When the first entry arrives in under 2 ms, the same automatic small-file
profile starts with eight concurrent leaves only if every planned operation
is a regular-file create. This reduces worker contention on short links.
If a sample of 128 completed transfers takes longer than 20 ms, restore the
ordinary window for the rest of the run. This changes only new admissions;
it never cancels a transfer or changes the byte budget.

Reserve/advertise receive capacity before producers send; metadata/control
operations must not wait for buffers held by the work they resolve. Discovery capture releases network
permits continuously. A PULL source reports special files in scan order so the
client can apply exclusions and protect excluded slots before planning writes.

Each signature batch carries up to 512 packed 20-byte records (a little-endian
32-bit rolling checksum and a BLAKE3-128 digest). Request geometry and stream
order supply lengths and indices. A session-wide PULL upload window reserves
both bytes and frames, leaves independent control capacity, and returns credit
after consumption. A separate limit bounds basis builders. An 8 MiB basis uses
8 KiB blocks and sends 1,024 signatures in two batches with 20 KiB of payload.
Prepared work resolves on its existing admitted operation/stream rather than
acquiring another saturated stream slot. Test actual pipes, not just in-memory
streams; completed protocol frames must flush.

A connector establishes an authenticated session channel and owns lifecycle.
The protocol and coordinator know nothing about SSH argv, host-config parsing
or subprocesses. OpenSSH owns its configuration, agent, jump hosts and identity
selection. A future Rex connector may provide a channel to the same agent, or
an adapter for the same source/destination operations. Exercise the boundary with
OpenSSH and process-pipe tests now. Do not add unused Rex-specific hooks, QUIC,
or another SSH stack in this release.

## Implementation cut

LOCAL, PUSH and PULL share the controller, plan journals and executor.
`src/sync/policy.rs` translates comparison and preservation settings, selects
transfer candidates and decides which destination names need a SOURCE ignore
check. LOCAL and PUSH evaluate that check against the held native source.
PULL asks the agent that owns the source scan. Excluded directory boundaries
must still protect the corresponding destination names, even when the two
entries have different types.

The controller prepares directories before admitting leaf work. Independent
directory branches can run concurrently; a child waits for its parent.
Ordinary local sibling files can use a bounded OS worker pool. On PUSH,
`push_schedule` chooses the file and byte budgets and whether to chain
directory creates. It combines negotiated capabilities and local headroom
with the sealed plan and observed request delay. A directory chain does not
require a large file count. Neither optimization overrides explicit parallel
limits or idle deadlines.

## Performance and qualification

Measure remote preflight separately from transfer. After capturing both scans,
PULL can pipeline SOURCE ignore checks and checksum comparisons for consecutive
destination-only names and exact regular-file matches. The window is at most
16 entries, capped by the router and the effective file limit. A serial peer
or a single worker keeps the original one-at-a-time path.

Within a window, finish all required ignore checks before starting hashes.
Only selected pairs that the planner marks for content comparison are hashed.
Consume replies in merge order, regardless of completion order. Spelling
changes and directory replacements stay on the sequential path. Drain admitted
reads on failure or cancellation; a failed window cannot authorize execution
or deletion.

Qualify the exact candidate against the gates below. Keep real OpenSSH
results separate from process-pipe tests, and virtualized Linux results
separate from native Btrfs results. [README benchmarks](../README.md#benchmarks)
describe the measured builds and workloads.

## Release gates

A candidate is ready only when the delivered CLI, capability assertions,
documentation and implementation agree, and:

- Local, PUSH and PULL exercise the same contract suite on Linux and macOS.
- Interrupted/failing copy preserves OLD before regular-file publication;
  metadata failures, type transitions and post-publication errors are explicit.
- Discovery/filter/worker errors suppress deletion; late arrivals survive;
  source removal requires completed destination work and strong equality.
- Ordinary source edits, aliasing/multiply-linked metadata, symlinks, raw names,
  case collisions, selected leaves and overlapping scopes have regressions.
- Cancellation, peer loss, nonzero SSH exit and real `__serve` pipe saturation
  finish without detached workers, deadlocks or false success.
- Wide/deep trees, signature indexes, queues and prepared working sets respect
  measured memory/descriptor limits; corrupt/truncated protocol/spool data fail.
  Run the [Linux resource check](../CONTRIBUTING.md#linux-resource-check) on the
  exact candidate binary with default concurrency.
- Repository format, warning-free Clippy, default/all-feature tests, dependency
  security/license checks, generated artifacts and static-musl checks pass.
- Comparable release benchmarks against current rsync cover small/unchanged
  trees, large/sparse files, changed blocks, constrained links and latency.
  Verify results outside timing; record hardware, filesystem, binary/features,
  elapsed time, CPU, memory and transferred bytes. Benchmark on desktop.
- No performance, durability, crash-recovery or platform claim exceeds the
  actual evidence. Windows compilation is not Windows sync qualification.

Advance the package version once during release preparation, not per change.
Tagging, publishing and deployment are separate from local preparation.

## Library references

Choices above use existing code fit and primary API documentation, not crate
popularity as a proxy for performance:

- [Tokio blocking-work lifecycle](https://docs.rs/tokio/latest/tokio/task/fn.spawn_blocking.html)
- [rustix filesystem APIs](https://docs.rs/rustix/latest/rustix/fs/index.html)
- [Postcard format and APIs](https://docs.rs/postcard/latest/postcard/)
- [BLAKE3 incremental hashing](https://docs.rs/blake3/latest/blake3/struct.Hasher.html)
- [zstd bounded bulk decompression](https://docs.rs/zstd/latest/zstd/bulk/struct.Decompressor.html)
- [ignore configuration](https://docs.rs/ignore/latest/ignore/struct.WalkBuilder.html)
- [Rolling-block matching](https://rsync.samba.org/tech_report/node2.html)
