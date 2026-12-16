# Clean-slate rewrite

Status: **unreleased rewrite**. This version rebuilds `sy` from the design in
[architecture.md](architecture.md)
("Decision: reconcile at the destination") and
[bulk-execution.md](bulk-execution.md), without carrying the old planner,
controller, namespace catalogue, or wire protocol forward. Nothing here is
released; there is no wire or CLI compatibility with 0.6.x.

## Principles

- The destination reconciles one directory at a time. The directory is the
  admission unit; there is no whole-tree discovery barrier or global namespace
  seal on the ordinary path.
- Failures report exact partial progress: independent work already published
  stays published; destructive phases (deletion, source removal) stay gated on
  their checks.
- Never follow symlinks implicitly, never mutate a destination entry whose
  identity changed, never replace an entry whose type does not match, and
  publish files by rename from a staging file in the destination directory.
- Verify before publish: source identity/size/mtime stability across the read,
  destination identity before mutation, and BLAKE3 completion on wire streams.
- Prefer eliminating work and choosing the fast default path over carrying
  tuning knobs: local copies are always whole-file, remote transfers use delta
  only when a basis exists, and concurrency is not exposed as a flag.

## Layout

- `src/engine.rs` — destination-driven reconciler over a `SourceAccess` trait
  (local filesystem, remote wire, or a composite/multi-source view), listing,
  staged publication, hardlinks, metadata/xattr/ACL sync, backups, deletion,
  and remote delta request handling.
- `src/wire.rs` — one framed postcard channel over buffered stdio/SSH carrying
  listings, root metadata, ignore files, file/delta streams, symlink targets,
  source removal, and the final outcome; `sy __serve` is the remote agent.
- `src/cli.rs` — usage-rs 6.12 derive facade; generated help, KDL spec, shell
  completions, and the manpage (`examples/man-gen.rs`, `man/sy.1`). Filter
  ordering (first match wins across `--include`/`--exclude` and pattern files)
  is re-derived from argv in `main`.

## Delivered scope

- Local contents/directory copies and local multiple-source union (named
  directories, merged subdirectories, file/symlink leaves; non-directory
  collisions fail before replacing entries).
- Local and remote PUSH/PULL regular files, directories, and symlinks; single
  file operands and named remote directories; trailing-slash destination
  directory semantics.
- Archive metadata: `-p` modes (source modes for new entries masked by umask
  without `-p`, existing destination modes retained without `-p`, temporary
  owner access for read-only entries), `-t` mtimes including symlink times and
  directory-root metadata over the wire, `-H` hardlink groups and topology
  repair, `-X` exact non-ACL xattrs, `-A` Linux POSIX ACL xattrs. Metadata-only
  updates happen in place for singly linked files. Shared destination inodes
  are isolated by staging a copy of the destination bytes.
- Filters: ordered `--include`/`--exclude`, `--include-from`/`--exclude-from`,
  root `.syignore` per source with scoped rules for named mounts, first match
  wins, exclusion protection for `--delete`, and `--delete-excluded`.
- Safe deletion: `--delete`, recursive destination-only removal,
  `--delete-excluded`, `--max-delete` whole-tree zero-writes precheck before
  creating the destination, and a second budget check while queuing deletes.
  A failed copy pass suppresses mirror deletion. Affected directories receive
  final metadata after deletion. Source removal runs last and requires a
  matching source stamp and equal BLAKE3 digests on both sides.
- Backups: `-b`, `--backup-dir`, `--suffix` via rename for regular-file,
  symlink, and hardlink replacements and non-directory deletions; failed
  backups clean their staged files.
- Remote transfer: private framed protocol version 9 over external OpenSSH
  (`ssh -T [-l user] -- host sy __serve`), buffered I/O, BLAKE3 verification
  for whole files and remote delta reconstruction, bounded decompression, and
  validation of wire names/paths. Whole-file and delta streams can represent
  a 64 KiB block of zeros with one marker. For a directory tree, the source sends
  root metadata and ignore data without waiting for separate requests.
  PUSH and PULL skip unchanged files and batch files smaller than 1 MiB.
  A batch holds at most 4,096 files, 4 MiB of payload and 1 MiB of relative
  paths before adding any named source prefix. On unfiltered walks without
  a deletion-count precheck, each directory page holds at most 1,024
  listings and ends after the listing that reaches 1 MiB or a streamed
  listing. Streamed listings use chunks of at most 1,024 entries. The
  receiver checks raw name order, the final count and both end markers
  before admitting any work in that directory.
  A file request can span sibling leaves on that page. The receiver verifies
  and publishes each file in order. PULL requires a close acknowledgement;
  PUSH requires the destination outcome. Both require a successful SSH exit.
- Delta only for remote copies of 1–256 MiB files with a non-empty regular
  basis up to 256 MiB, with `--no-delta` opt-out. The sender retains a
  256 KiB scan buffer plus up to one block of overlap, a 128 KiB prefilter
  and a signature index. It combines adjacent copy ranges and checks source
  metadata again before sending the terminal digest. The receiver bounds
  each operation by the remaining output size. Local copies are whole-file.
  `-z` uses zstd on streamed remote chunks; delta streams are uncompressed.
- Held-FD confinement on both sides: source and destination listings, opens,
  link reads, removes, staging, publication, deletion, backup moves, and
  metadata application use root-relative descriptors with `O_NOFOLLOW`; wire
  relative paths are validated against escaping the root. Plain path
  operations remain only at root creation/fallback boundaries.
- Local overlap checks for source, destination, and backup directory before
  writing; destination identity checks before backup, publish, metadata
  update, directory finalization, and deletion.
- CLI/manpage/completions generated from usage-rs; tests in
  `tests/clean_slate_sync.rs` plus unit tests in `src/engine.rs` and
  `src/wire.rs`.

## Verification

Follow [the verification procedure](../CONTRIBUTING.md#verification) and
[release gates](architecture.md#release-gates). The shared black-box suite in
`tests/clean_slate_sync.rs` checks local, PUSH and PULL behavior. Linux also
tests ACL masks under a restrictive umask.

## Benchmarks

Desktop Linux, Btrfs, Core i9-13900KF, release build vs rsync 3.5.2.
Medians of six interleaved runs per tool, in milliseconds (wall / CPU).
The harness verifies names, types, modes, contents and whole-second file
mtimes after each timed run.

| Case | sy | rsync |
| --- | ---: | ---: |
| nested-edit | 81.8 / 81 | 128.6 / 109 |
| flat-edit | 73.4 / 73 | 121.2 / 89 |
| nested-fresh | 54.6 / 54 | 103.0 / 91 |
| nested-unchanged | 11.2 / 11 | 56.8 / 18 |
| wide-delete | 24.9 / 24.7 | 79.2 / 42.8 |

Run `python3 scripts/clean-slate-bench.py` for the four 2,800-file cases.
Pass `wide-delete` for 20,000 matching names and one extra destination
file with `-a --delete --max-delete=1`. For the three-way comparison we
ran each ordering of sy, the previous build and rsync once. At `6b3e1e8`,
preflight searched the source list from the start for each destination name.
That build took 379.1 ms (377.7–381.8); the sorted merge took 24.9 ms
(24.0–28.7). rsync took 79.2 ms (77.8–86.6).

### Rate-limited pipes and sparse allocation

Protocol 9, x86-64 GNU release vs rsync 3.5.2, four alternating pairs on
the desktop above. Each direction was capped independently at 8 MiB/s,
with 30 ms delay on peer output only. These are process pipes, not SSH.
Medians are wall milliseconds (sy / rsync), including relay startup.

| Case | PUSH | PULL |
|---|---:|---:|
| 70 edits in a 2,800-file tree | 177 / 326 | 170 / 327 |
| Fresh 8 MiB random file | 1,142 / 1,231 | 1,144 / 1,226 |
| Fresh 8 MiB file with holes | 160 / 1,223 | 185 / 1,237 |
| 64 KiB edit to 8 MiB | 181 / 245 | 200 / 268 |

The sparse source had two 4 KiB writes and a trailing hole. Before the
zero marker, both tools sent and allocated about 8 MiB. With the marker,
sy transferred about 129 KiB including replies and allocated 128 KiB.
This compares ordinary `-a`, not rsync's optional `--sparse` or compression.
The elapsed-time advantage does not imply less traffic in general: PUSH
edits used 181,424 bytes vs 128,839, and PUSH delta used 103,414 vs 95,760,
counting both directions. The harness checks contents and metadata outside
timing. To reproduce in a fresh [benchmark directory](../CONTRIBUTING.md#benchmarks):

```sh
TMPDIR="$work" python3 scripts/benchmark_pipe.py --iterations 4 --delay-ms 30 \
  --bytes-per-second 8388608 --output "$work/rate.json" \
  --case push-edit --case pull-edit --case push-large --case pull-large \
  --case push-holes --case pull-holes --case push-delta --case pull-delta
```

### Small-file comparison over process pipes

Run on Linux 7.3.9, Btrfs, i9-13900KF, with rsync 3.5.2 and the release
build of sy using protocol 7. Each cell shows **sy / rsync** median elapsed
milliseconds over four alternating pairs. Both tools used `-a`. The shim
executes the peer directly at zero delay. At 30 ms it delays output from
the remote process to the client, not traffic in both directions. Timings
include shim startup but not fixture resets or verification.

| 2,800 × 1 KiB | PUSH 0 ms | PULL 0 ms | PUSH 30 ms | PULL 30 ms |
| --- | ---: | ---: | ---: | ---: |
| Fresh | 62.1 / 111.8 | 68.4 / 110.9 | 185.6 / 334.3 | 237.0 / 352.8 |
| Fresh, flat | 70.7 / 112.0 | 76.3 / 94.3 | 197.7 / 274.1 | 237.8 / 300.3 |
| Unchanged | 37.8 / 79.4 | 32.9 / 84.5 | 132.7 / 311.1 | 145.0 / 309.8 |
| 70 edits | 29.1 / 86.1 | 35.9 / 71.6 | 184.6 / 343.5 | 190.4 / 348.0 |

All but the flat fixture use 700 sibling directories. On flat copies sy
used more child CPU despite finishing sooner: at 30 ms, 87.9 vs 84.8 ms
for PUSH and 137.0 vs 125.3 ms for PULL.

The runner checks names, contents, modes, mtimes, source integrity and
sy's summary against the fixture. Unchanged runs also check file identities
and rsync itemization.
These are local pipes, not measurements of live SSH or bandwidth limits.

```sh
export TMPDIR=/var/tmp
findmnt -T "$TMPDIR"
cargo build --locked --release --bin sy
python3 scripts/benchmark_pipe.py --iterations 4 --delay-ms 0 30 --output pipe.json \
  --case push-fresh --case pull-fresh --case push-unchanged --case pull-unchanged \
  --case push-edit --case pull-edit --case push-flat --case pull-flat
```

### Earlier small-file requests over process pipes

Fresh `-a` copies of random 4 KiB files, six alternating runs per build.
The same desktop ran both peers. A Python shim delayed each framed
destination-to-source message by 2 ms and counted file requests. Replies
went directly through a pipe. The no-delay runs used a shell shim that
executed the agent directly. Output verification ran outside timing.

| Fixture | File requests before → after | PULL ms before → after | PUSH ms before → after |
| --- | ---: | ---: | ---: |
| 256 flat, 2 ms delay | 256 → 4 | 671.2 → 66.4 | 680.6 → 80.6 |
| 16 × 16, 2 ms delay | 256 → 16 | 688.6 → 138.6 | 694.3 → 141.2 |
| 4,096 flat, no delay | — | 130.2 → 83.6 | 137.0 → 92.2 |
| 64 × 64, no delay | — | 130.3 → 82.5 | 131.3 → 87.9 |

Times are medians against `9899ef4`, not live SSH measurements. The delayed
runs include interpreter startup and scheduler overhead. An earlier run
of the flat delayed case took 590.4 → 42.1 ms PULL and 600.9 → 43.9 ms
PUSH. Request counts were identical across runs.

### Streaming delta over process pipes

On the same desktop, a local `ssh` shim ran the matching binary's `__serve`
over pipes. For each direction we restored a 128 MiB random basis before
each `-a -I` run and verified the result with `cmp` afterward. The shifted
source prepended five bytes to the basis. The unrelated source contained
128 MiB of independent random bytes. Each ordering of the three builds or
modes ran once. Median wall times in milliseconds:

| Source | Direction | Buffered (`c9aa55d`) | Streaming | `--no-delta` |
| --- | --- | ---: | ---: | ---: |
| Shifted | PULL | 300.4 | 194.3 | 186.9 |
| Shifted | PUSH | 279.4 | 185.1 | 146.1 |
| Unrelated | PULL | 411.0 | 364.5 | 154.3 |
| Unrelated | PUSH | 394.7 | 365.2 | 142.8 |

Median peak RSS reported by Linux `wait4` fell from 131.7–132.1 MiB to
16.6 MiB (also 16.6 MiB for whole-file). This is a high-water mark, not
the sum of both peers' memory. Whole-file transfer won on these local
pipes; they do not model SSH latency or bandwidth limits.

### Earlier measurements

Evidence preserved from the earlier commit: deep tree (60 levels, warm copy,
edit all) sy 8 ms vs rsync 55 ms; remote PULL over a process-pipe shim,
nested-edit sy 129 / 133 vs local 85 / 85 (not live SSH).

The old local delta benchmark's regression is addressed by making local copies
whole-file. The harness writes `/var/tmp/sy-clean-bench` by default and
verifies the destination outside timing.

## Deferred and known gaps

- **Release blocker:** remote whole-file and delta transfers hash incoming
  or reconstructed bytes, not the staged file. This does not detect incorrect
  bytes stored in the stage. The [verification contract](architecture.md#changes-to-the-user-contract)
  requires a staged reread for deltas and keeps it for whole files pending
  an explicit decision. Source removal checks the published file separately.

- Profiles/config files, nested `.syignore`, `--filter`, ignore templates,
  `--gitignore`, `--exclude-vcs`, `-L` follow links, `-j` parallelism, COW
  cloning, numbered/directory backups, directory type exchange, checksum mode,
  bandwidth/timeout flags, `--verify`, JSON, itemized output, and
  `--stats`/`--perf` are intentionally not carried over.
- No whole-tree preflight for ordinary sync and no remote overlap detection.
- First SIGINT/SIGTERM stops gracefully at the next entry/chunk boundary
  (staging files are cleaned up); a second signal exits 130 immediately.
  SIGKILL or abrupt termination may still leave `.sy-stage-*` files, and
  there is no rollback.
- `-A` only translates Linux `system.posix_acl_*` xattrs; other ACL stores are
  untouched. When ACLs are synced, the group triad is taken from the source
  so the final chmod does not clobber `ACL_MASK`.
- `--max-delete` retains precheck listings up to an estimated 8 MiB and
  re-lists uncached directories. It skips caching with `-A` or `-X`.
  Rewound spill files count as 2 MiB each against that budget, limiting
  the cache to four open files. Replay checks each page again.
  Ordinary local scans and destination listings sort runs at 32,768 entries
  or an estimated 4 MiB, then merge using anonymous files. Replay windows
  hold up to 1,024 entries. Nested wide directories retain resources per
  active ancestor. Composite operands can still materialize a complete
  listing. Deletions, directory finalizers and source removals each use
  a 1 MiB page and spill
  to anonymous files. Oversized records use a separate page (64 MiB limit).
  Disk space grows with the plan; page checksums cover order and contents.
