# sy architecture

Build a fast one-way synchronizer for Linux and macOS. Familiar rsync behavior
matters more than wire compatibility. [README](../README.md) describes delivered
features and limitations. This document defines the behavior a replacement
implementation must preserve, not a fixed sequence of tasks or messages.

## Performance goals

Aim to match or beat current rsync on real local copies, SSH PUSH and SSH PULL.
Optimize elapsed time with ordinary defaults, including startup, unchanged runs
and previews. Spend CPU and memory where they buy speed within the available
resources. A larger reservation isn't necessarily higher resident memory; measure
both endpoints. Keep explicit user limits and constrained machines working.

Measure the whole command and isolate costs before optimizing a stage. Separate
discovery and planning, directory work, file transfer, publication and shutdown.
Compare interleaved release builds on the same host and verify results outside
timing. Record variation, not just the fastest run. See [benchmarks](benchmarks.md).

## One engine

| Owner | Responsibilities |
|---|---|
| Run coordinator | Policy, operand mapping, discovery success, work admission, dependency ordering, cancellation/drain, deletion gates, results |
| Source session | Enumeration, opening selected inputs, handle-bound bytes/preservation, per-file change detection, explicit final removal |
| Destination session | Inspection, directory setup, private staging, expected-destination checks, publication, backups, deletion and cleanup |
| Byte strategy | Populate staging with whole/native/sparse/reflink/delta copying; no publication or deletion permission |
| Remote session | Encode the same source/destination operations, bounded multiplexing, capability negotiation and connection lifecycle |
| Connector | Establish an authenticated channel, report peer/exit failures, finish or abort the connection |

Policy belongs in one place for local copies, PUSH and PULL. Today
`src/sync/policy.rs` translates options, `src/engine/controller.rs` coordinates
the plan and `src/engine/executor.rs` executes actions. The CLI and private
agent (`sy __serve`) are the same binary. The connector owns OpenSSH invocation,
configuration, authentication and exit status, never reconciliation.

A file is a unit of correctness and reporting. It need not be a separate task,
request or network round trip. Group independent work and overlap stages when
the dependencies below permit it. Change internal interfaces, scheduling,
storage, byte algorithms and the private protocol as measurements warrant.
Retire superseded paths rather than maintaining competing engines.
[Bulk execution](bulk-execution.md) describes shallow-tree PULL capture and
PUSH publication pages and distinguishes them from proposed extensions.

## Scope and failure model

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

This is a one-shot copy, not continuous replication or crash recovery.
Refuse unsupported operations before effects where knowable. In particular,
remote source following and removal, directory-over-leaf replacement and
discarding a nonempty directory to install a leaf are unsupported. Replacing
an empty directory with a leaf requires native exchange.

## Names and selection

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

A contents-only copy leaves the selected root's metadata alone. A copied
basename root is its own destination slot even for an empty tree. Bind it
without following a link. Apply existing/ignore-existing and working-access
rules there too. Reject unsupported root preservation before writes.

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

Preserve modification times by default so a repeated bare copy can use the
size-and-time quick check. Size-only and nonzero-window quick checks still
require explicit `-t` or archive mode to avoid stamping unverified matches
with the source time. Explicit `--no-times` wins over `-t` and archive mode;
it does not change the comparison policy or the contents-only root rule.

## Planning and admission

Enumerate and reconcile with bounded memory, descriptors and queued work.
Use spill storage for large ordered scans, plans, signature indexes and
completion records. Detect malformed or truncated scratch data. Avoid a
second full-tree representation when an ordered merge suffices.

Resolve destination case, normalization and mount behavior per parent.
Reject ambiguous collisions before modifying the affected namespace. Preserve
exact matches and excluded names, including aliases and pruned descendants.
If a retained directory alias makes deletion ambiguous, refuse it. A comparison
key alone cannot prove two names address the same object.

A spelling-only rename requires an observed single-link regular file, exact
parents, native alias and identity checks, a revalidated source and a single
no-replace rename. Report a lost result as uncertain; never replay blindly.

Dry runs apply the same selection, collision, feasibility and deletion checks
without creating destination parents or stages. Read-only checks may overlap;
apply results in plan order. Failed or incomplete checks cannot authorize
execution. Enforce deletion limits on the entire candidate set before writes.

## Capture and publication

1. Open the selected input and check it against the planned observation.
   Capture bytes and requested metadata from the same version. Check the
   handle again before closing. Reconcile or fail a detected change; never
   combine newly opened bytes with old metadata. Quick checks can miss edits
   with restored timestamps.
2. Populate an exclusive private stage on the destination filesystem. Prefer
   native copy, reflinks or sparse extents where appropriate. Choose whole
   transfer, delta or compression by expected total cost. Bound reconstruction,
   validate basis observations and verify the result before publication.
3. Close the source producer and finish required preparation. A prepared file
   owns its stage, integrity result and metadata. Do not reopen the source
   implicitly. Later source edits may require another run.
4. Check the held parent, name and expected destination at publication.
   Preserve the old regular file on preparation failure. Never remove the
   last old copy as a shortcut to a type transition. Distinguish failure before
   publication, committed work with failed finalization, and uncertain results.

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

Only clean up run-owned objects. On mounts with deferred unlink, do not delete
driver-created hidden names. When later work requires a surviving identity,
verify a surviving link before retirement. Report cleanup failures even after
a successful publication. See the [mount checks](../CONTRIBUTING.md#linux-fuse-retirement-check).

A backup is an ordinary destination operation with the same staging, resource,
collision and failure rules. If its publication must precede main preparation,
finish that phase first. Do not interleave backup publication through a callback
inside an active source transfer.

## Directory and destructive dependencies

Prepare a parent before admitting its children. Create directories with
owner-writable working access. When preserving permissions, isolate inherited
ACLs and create owner-only; narrow excessive existing access before child
work or refuse if it cannot be bounded. Never widen existing directories.
A failure can leave prepared directories as partial progress.

Mirror deletion starts only after both discovery producers and required main
work succeed and workers drain. Replay exact destination-only candidates in
depth-safe order. Recheck expected entries, do not remove newly arrived names,
and let an unexpected nonempty directory fail rather than recursively erasing
unknown children. Report required cleanup/finalization failures distinctly.

Finalize directory metadata after affected descendants, staging cleanup and
deletion. Capture required source metadata at finalization, not from a stale
scan or early preparation. Apply copied-root times before final restrictive
permissions. Directory changes are not atomic subtree transactions.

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

## Transport and work ownership

Negotiate compatible versions, path encoding, roles, operand intent and
capabilities before operand access. Reject unsupported combinations, invalid
flags, lengths, trailing data, unexpected phases and truncated frames. Bound
collections, nesting, decompression and total outstanding bytes before
allocation. Session handles are not global filesystem identities.

Balance network flight separately from native work, memory and descriptor
limits. Honor the narrower peer and explicit worker ceilings. Adapt to detected
process limits before creating workers. A failed or stalled stream must not
prevent control messages needed to drain it. Reserve receive capacity and
release scan credit continuously; a larger queue alone cannot prevent cycles.

An acknowledgement of verified capture is not a publication receipt. PUSH
requires explicit publication for each file. For fresh creates the client can
send that decision with the verified literal after closing the source. PULL
closes the source producer before local publication. A batch must identify
confirmed effects and stop on error.
Do not infer success or retry an uncertain mutation after lost contact.

Cancellation closes new work/publication admission promptly. A running native
worker still owns its descriptors and cleanup; cancelling an await does not
stop it. Ordinary shutdown joins admitted work and reports operation plus
cleanup/transport failures. Do not block an async executor thread in Drop or
silently detach fallible work.

Known connection failure stops new destructive admission. Final protocol
shutdown and connector exit determine overall success. A later nonzero exit
does not undo confirmed effects. Preserve both operation and cleanup errors.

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

Keep real SSH results separate from process pipes, native filesystems separate
from virtualized ones, and cloning separate from physical copy throughput.
