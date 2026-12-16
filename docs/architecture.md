# sy architecture

Build a fast one-way synchronizer for Linux and macOS. Familiar rsync behavior
matters more than wire compatibility. [README](../README.md) describes delivered
features and limitations, and [clean-slate status](clean-slate.md) lists what
this branch currently implements. This document defines the target design;
references to the "current engine", v5 paths, or shipped behavior describe the
0.6.x baseline. The [execution design](bulk-execution.md) records
the migration rationale from that baseline.

## Performance goals

Aim to match or beat current rsync on real local copies, SSH PUSH and SSH PULL.
Optimize elapsed time with ordinary defaults, including startup, unchanged runs
and previews. Spend CPU and memory where they buy speed within the available
resources. A larger reservation isn't necessarily higher resident memory; measure
both endpoints. Keep explicit user limits and constrained machines working.

Measure the whole command and isolate costs before optimizing a stage. Separate
discovery and planning, directory work, file transfer, publication and shutdown.
Compare interleaved release builds on the same host and verify results outside
timing. Record variation, not just the fastest run. Report slower cases and
their trade-offs alongside gains. See [benchmark procedure](../CONTRIBUTING.md#benchmarks).

## Decision: reconcile at the destination

Replace the synchronization core, not the whole tool. The destination
compares the source manifest with local observations and schedules work as
directories become ready. The initiator chooses policy and reports results.
Moving the planner must not change which files a command selects.

| Command | Source produces the manifest and bytes | Destination reconciles and publishes |
|---|---|---|
| Local | Local | Local, without wire encoding |
| PUSH | Client | Agent |
| PULL | Agent | Client |

Today the client plans both remote directions. On PUSH that sends
destination observations to the client and namespace questions back to
the agent. Instead, send the selection and preservation policy once and
keep name comparison, mount qualification, basis choice and mutation
decisions beside the filesystem they concern. The source alone evaluates
source ignore rules, authorizes reads and performs explicit source removal.
The destination must obtain source protection decisions for destination-only
names before treating them as deletable.

Keep the CLI and profiles, stable Rust, native filesystem and copy primitives,
BLAKE3, rolling delta, zstd and the external OpenSSH connector. Replace the
whole-tree coordinator, global destination seal, general transaction path
for ordinary files and per-operation RPC scheduling. Retain one implementation
of selection and comparison across directions. Do not build a second permanent
engine, persistent index, daemon or connector-specific policy.

## Changes to the user contract

These are intentional changes for the new engine. Until it ships, keep the
current behavior and its tests. Do not silently select different guarantees
by tree size, connection speed or peer version.

| Situation | Current engine | Replacement |
|---|---|---|
| A later subtree cannot be read or contains an unsupported entry | Discovery and preflight precede writes. | An ordinary copy may already have published independent work. Stop, report it and suppress destructive phases. |
| A name collides in a later directory | Whole-plan collision checks precede writes. | Reject before changing the conflicting names or descending through an ambiguous parent. Earlier independent directories may have changed. |
| A source directory changes after enumeration | Finalization recaptures required source metadata after descendants. | For timestamp-only preservation, apply the enumerated mtime in postorder. A later edit may need another run. Keep fresh checks for access-sensitive metadata and destructive operations. |
| A mirror exceeds its deletion limit | No writes. | Still no writes. Mirror plans must finish discovery, protection and limit checks first. |
| Preview | No destination mutations. | Still none. Run the same selection and feasibility checks to completion; never start writers. |

One question remains open: whether ordinary remote literals should verify
the incoming bytes instead of rereading the staged file. **Keep staged
verification until this is decided.** An incoming digest and successful
writes do not detect an incorrect stage. Test that difference explicitly;
retain staged verification for requested verification and reconstructed
deltas. A change to the default requires a documented user-visible decision.

## Ownership and lifetime

- **Directory:** native component and parent ID, observed identity or
  expected absence, destination rules and pending children. Hold a no-follow
  handle while active. A descriptor survives a move outside the target, so
  check the intended binding before mutation. Reopening must match the
  original observation; it cannot adopt a replacement.
- **Input file:** the source owns one opened version through byte and metadata
  capture. Check it at completion and close it before publication. No later
  stage reopens it implicitly.
- **Pending file:** the destination owns an exclusive stage, expected target,
  metadata and integrity result until publication or abort. Keep staging
  private through final permissions: a named 0600 file can become readable
  before rename when its final mode or ACL is applied.
- **Outcome:** record each confirmed effect independently of transport
  credit. Distinguish not started, failed before publication, published,
  published with later failure, and uncertain. A missing reply cannot
  authorize a retry, deletion or source removal.

Specialize the operations that need extra state. Shared destination inodes
can change link count and ctime when sy replaces another name, even without
`-H`. Track those changes where needed, not behind a lock spanning every
ordinary rename. Backups, group publication, exchange and uncertain network
effects retain their own prerequisites and cleanup. A byte-copy strategy
never decides to publish or delete.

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

For ordinary copies the admission unit is a directory, not the whole tree.
Receive its complete immediate name set, including protected slots. Merge it
with the local listing, qualify names and access, and resolve conflicts before
admitting child operations. Do not require a complete descendant listing to
copy a ready sibling. A failed or truncated listing cannot close a directory.

Use broader planning only for broader dependencies. Reserve overlapping
backup outputs before writes, resolve group membership and metadata before
publishing a hardlink group, and finish mirror planning before any mutation.
If the scope of a conflict cannot be bounded locally, plan the whole affected
set first. Reject unsupported options at setup; report errors discovered
later with exact partial progress.

Bound memory, descriptors and queued work. Spill large listings, deferred
decisions, signature indexes and completion records. Detect malformed or
truncated scratch data. Avoid a second full-tree representation when an
ordered merge suffices.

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
any required deletion. For ordinary timestamp-only work, use the manifest
mtime without a final source round trip. Revalidate the destination directory
before applying it. If policy retains destination metadata, restore that
instead. Recapture required permission, ACL, xattr and flag observations at
finalization and check the source binding. Apply copied-root times before
final restrictive permissions. Directory changes are not atomic subtree
transactions.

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

An acknowledgement of verified capture is not a publication receipt.
The destination admits each publication under the negotiated operation
and current cancellation state. A successful end-of-file record confirms
source closure, not permission to bypass destination checks. No extra
per-file authorization RPC is required for ordinary copies. Return outcomes
in batches without losing per-name status. Stop new admission on failure.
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
  Before switching defaults, document changed failure timing and directory
  timestamps in the README, help where applicable and release notes. Test
  partial progress after late discovery errors separately from no-write
  failures in globally gated plans.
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
