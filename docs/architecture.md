# sy architecture

This is the contract for the destination-driven rewrite. The [README](../README.md)
describes the CLI. [Implementation notes and measurements](clean-slate.md)
record what has been tested. The [original proposal](bulk-execution.md) and
[0.6.x experiments](benchmarks.md) explain earlier choices; they do not set
requirements for this engine. The [release gates](#release-gates) are checks,
not a claim that a particular build passed.

## Performance goals

Aim to match or beat current rsync with ordinary defaults. Measure elapsed time
for the whole command, including startup, previews and unchanged runs. Spend
CPU or memory where it saves time within the available resources. Measure both
endpoints; virtual reservations and resident memory are different costs.

Interleave release builds on the same host, verify equivalent results outside
timing and report variation and slower cases alongside gains. Isolate the cost
before changing an algorithm or adding a tuning knob. Follow the
[benchmark procedure](../CONTRIBUTING.md#benchmarks).

## Decision: reconcile at the destination

The initiator parses operands and options and reports the result. The source
supplies observations, ignore rules, link targets and file bytes. The destination
compares listings, selects work, owns staging and decides when it is safe to
publish or delete. This keeps the destination filesystem checks next to the
operations they govern, without a remote round trip for each decision.

| Command | Source | Destination |
|---|---|---|
| Local | Local filesystem | Local engine, no wire encoding |
| PUSH | Client | Remote `sy __serve` |
| PULL | Remote `sy __serve` | Client |

`src/main.rs` maps operands to these placements. `src/engine.rs` implements
selection and mutation once over `SourceAccess`. A local, composite or remote
source changes how the engine gets data, not what the command means.
`src/wire.rs` implements the remote source and serves its requests. The source
performs explicit source removal only after the destination requests it.

## Scope and failure model

A run is a one-way copy, not a snapshot, transaction or crash-recovery system.
An error stops further work but does not undo successful changes. A lost reply
can leave the initiator unable to say which changes took effect. Never infer
success or replay a mutation solely because a reply is missing.

Check ordinary concurrent changes using file identity, type, size and mtime
where applicable. A check followed by rename or unlink is not an atomic
compare-and-swap. Metadata comparisons can miss edits with restored timestamps.
Do not assume protection against hostile manipulation of staging names, scratch
files, directory bindings or mount aliases. Staging and rename do not guarantee
power-loss durability.

Reject detected local overlaps among sources, destination and backup directory
before writing. Remote paths cannot generally be compared with local paths.
Different host names do not prove that the filesystems are distinct.

## Names and selection

- Map a trailing-slash directory to its contents and a named directory to a
  child of the destination. Keep selected leaf names separate from destination
  names: copying one file must not mirror its siblings. Multiple local sources
  form a union; merge directories and reject conflicting non-directory names.
- Preserve Unix filename bytes. Validate wire paths and resolve descendant
  components relative to held directories without following symlinks. Copy
  links as links. Refuse unsupported type changes rather than deleting a
  directory to make room for a file. A symlink can replace a regular file;
  a regular file cannot replace a symlink.
- Apply ordered CLI filters and source-root `.syignore` rules to selection and
  deletion protection. Excluded entries stay protected unless the user combines
  `--delete` with `--delete-excluded`. Do not infer rules from the destination.
- The ordinary regular-file quick check compares size and modification time.
  Preservation is separate: `-t` requests times, `-p` requests permissions and
  `-a` requests both. A quick match may still need metadata or hardlink work.
  A skipped name must not supply bytes to another hardlink group member.

## Planning and admission

Reconcile sorted immediate listings in raw name order. Ordinary copies can
publish a ready child before discovering a problem in a later subtree. Do not
interpret a failed or truncated listing as an empty or complete directory.
Raw-name ordering is not proof that a filesystem distinguishes two spellings.
Check the expected destination at mutation time; do not promise whole-tree
collision detection or automatic case-only renames.

`--delete` defers removal, not all copying. `--delete --max-delete N` adds a
whole-tree count before destination writes. Refuse an excessive count before
creating the destination and keep enforcing the limit while planning actual
removals. A dry run performs selection without modifying either tree; it cannot
prove later writes will succeed.

`src/engine/listing.rs` sorts wide directories in runs and merges bounded
windows. `src/engine/deferred.rs` stores ordered work in memory and spills to
anonymous temporary files. Validate page order and contents on replay, including
when reusing a precheck listing. Bound retained descriptors as well as bytes.
Temporary storage can run out. Composite listings, deep wide ancestors and
hardlink tracking still have workload-dependent costs; do not extrapolate a
single constrained test to arbitrary input sizes.

## Capture and publication

1. Check a selected regular file against its source observation. Check the
   opened version again at completion. A detected source change fails the copy;
   a later change may require another run.
2. Create an exclusive `.sy-stage-*` file in the destination directory. Local
   copies read the whole input. Remote transfers can send the whole file or
   reconstruct it from literal data and ranges of the destination basis. Bound
   each range by both the basis and the remaining output. A zero marker stands
   for exactly one full chunk; a trailing hole must extend the logical file.
3. Check logical length and propagate write errors. For remote transfers compare
   the sender's BLAKE3 digest with the digest of the received or reconstructed
   bytes, including zeros and bytes read from the basis. An incomplete stream,
   invalid range or digest mismatch must not publish a file.
4. Apply requested metadata, check cancellation and recheck the expected
   destination before publication. Rename the prepared file into place. If a
   backup is requested, move the old entry to its backup first and recheck
   absence. These are separate renames: a later failure can leave the old entry
   at the backup name. Clean up the stage on an ordinary failure.

**Verification boundary.** The digest checks transfer and reconstruction, not
storage. Ordinary whole-file and delta copies do not reread the stage. A second
read would add a full pass and could still come from cache. It would check a
different failure mode: stored bytes differing from successful writes. Do not
claim that guarantee. Source removal has a stronger, separate check because it
can discard the original.

For metadata-only changes, a singly linked destination can be updated in place.
Isolate a shared destination inode by staging its existing bytes before changing
metadata; a size-only match does not authorize replacing them with source bytes.
Hardlink publication is per name, not atomic across the group. Backups must be
on the same filesystem as the entries being moved.

## Directory and destructive dependencies

Prepare parents before children. Permission preservation can require temporary
owner access to an existing destination directory. Record the original mode and
attempt to restore working access changes in postorder on failure. Report cleanup
failure alongside the original error. Never change source permissions to read it.

Finalize directories after their children, deferring those affected by pending
deletions. Recheck directory identity and apply requested metadata from the scan,
including the selected root where applicable. Do not use directory mtime as an
identity check: modifying children changes it.

`Engine::finish` orders the remaining work:

1. Validate deferred plans before destructive work. Discovery, copy, cancellation
   or preparation errors prevent the deletion phase.
2. Replay planned deletions children first. Recheck the expected entries. Do not
   recursively erase unobserved arrivals to make a directory removal succeed.
3. Finish deferred directory metadata or restore temporary access on failure.
4. Only after successful destination work, process `--remove-source-files` for
   eligible files and symlinks. Recheck the published destination and source
   versions and compare digests of reread contents or link targets before
   unlinking. Keep skipped entries and directories. A failed check stops later
   removals; it cannot restore earlier ones or close the check/unlink race.

## Transport and work ownership

The client launches external SSH and runs the same binary's `__serve` entry
point on the peer. Require a compatible private protocol version before sync
work. Reject malformed paths, unexpected messages, oversized frames, truncated
streams and invalid completion records. Bound decompression, listing pages,
file requests and delta state. Batching changes scheduling, not eligibility or
publication checks. See [implementation limits](clean-slate.md#delivered-scope).

PUSH needs the destination outcome. If the peer stops reading mid-file, an
explicit remote failure can explain a broken pipe; a write failure cannot turn
into success. PULL needs a clean close exchange. Close pipes before waiting for
SSH. A nonzero connector exit fails the command even after publication.

Cancellation is cooperative at work and chunk boundaries. Stop admitting work,
check before regular-file publication and clean up pending stages. Abrupt exit
can leave temporary names. A connection failure or cancellation does not undo
operations already completed on either host.

## Release gates

Check the candidate against the behavior above, the [CLI](../README.md) and
[release notes](../CHANGELOG.md). Distinguish untested behavior from failures.

- Exercise local, PUSH and PULL semantics on Linux and macOS. Test partial
  progress after late errors separately from dry runs and deletion-limit refusals.
- Check interruption, disk exhaustion, metadata failures, type transitions,
  backup failures and errors after publication. Failed preparation preserves
  the old file. Discovery and copy failures suppress deletion; late arrivals
  survive. Source removal requires successful destination work and strong equality.
- Cover changed sources and destinations, multiply linked metadata, symlinks,
  raw names, case collisions, selected leaves and overlapping scopes. State any
  filesystem-specific limits rather than inferring support from another host.
- Use real `__serve` pipes for cancellation, saturation, peer loss, malformed
  or truncated data and nonzero SSH exits. Check for deadlocks and false success.
- Exercise wide and deep trees, delta state, corrupted scratch pages and bounded
  queues. Run the [resource and disk-full checks](../CONTRIBUTING.md#linux-resource-check)
  on the actual Linux binaries. Report memory and descriptor limits.
- Run [repository verification](../CONTRIBUTING.md#verification), including
  default and all-feature tests, strict Clippy, formatting, dependency checks,
  generated artifacts and static linking checks. Do not equate cross-compilation
  with runtime qualification.
- Compare current rsync on small and unchanged trees, large and sparse files,
  changed blocks, constrained links and latency. Record the candidate, host,
  filesystem, flags, elapsed time, CPU, memory and transferred bytes. Separate
  simulated links from live SSH. Report material trade-offs and remaining gaps.
