# Clean-slate rewrite

Status: **pre-release rewrite** on branch `rewrite/clean-slate`.
`main` keeps the 0.6.x engine until this branch is merged; this branch
rebuilds `sy` from the design in [architecture.md](architecture.md)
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
  updates happen in place when content is unchanged.
- Filters: ordered `--include`/`--exclude`, `--include-from`/`--exclude-from`,
  root `.syignore` per source with scoped rules for named mounts, first match
  wins, exclusion protection for `--delete`, and `--delete-excluded`.
- Safe deletion: `--delete`, recursive destination-only removal,
  `--delete-excluded`, `--max-delete` whole-tree zero-writes precheck before
  creating the destination or holding descriptors, and per-mutation budget
  checks.
- Backups: `-b`, `--backup-dir`, `--suffix` via rename for regular-file,
  symlink, and hardlink replacements and non-directory deletions; failed
  backups clean their staged files.
- Remote transfer: private framed protocol version 1 over external OpenSSH
  (`ssh -T [-l user] -- host sy __serve`), buffered I/O, BLAKE3 verification
  for whole files and remote delta reconstruction, bounded decompression, and
  validation of wire names/paths.
- Delta only for remote copies of 1–256 MiB files with a non-empty regular
  basis, with `--no-delta` opt-out. Local copies always use whole-file writes.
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

Run locally from the checkout:

```bash
cargo fmt --check
cargo clippy --offline --locked --all-targets -- -D warnings
cargo test --offline --locked
cargo run --locked --example man-gen
git diff --exit-code man/sy.1
```

At the last local run: 6 unit tests (CLI spec, engine confinement/rolling
hash/relative validation, wire name validation) and 67 integration tests pass
on macOS. The same integration suite passes inside a Debian Bookworm Linux
container with Rust 1.99.1 and `acl` installed (including ACL update/removal
and remote tests). Fresh desktop benchmark measurements for the current commit
are still outstanding before merge.

## Benchmarks

`scripts/clean-slate-bench.py` on an idle desktop with release builds, `-a`,
medians of six interleaved runs against rsync on the same fixture, produced
these early local results before the latest integrity checks and buffered wire
changes:

- nested-edit: sy 81 ms / 80 cpu vs rsync 143 / 127
- flat-edit: sy 77 / 76 vs rsync 131 / 100
- nested-fresh: sy 53 / 52 vs rsync 109 / 98
- nested-unchanged: sy 11 / 11 vs rsync 66 / 29
- deep tree (60 levels, warm copy, edit all): sy 8 ms vs rsync 55 ms
- remote PULL over a process-pipe shim, nested-edit: sy 129 / 133 vs local
  85 / 85 (still ahead of rsync-local 143 ms; not live SSH)

The old local delta benchmark's regression is addressed by making local copies
whole-file. Refresh these numbers on desktop with the current commit before
merging/releasing; the harness writes `/var/tmp/sy-clean-bench` by default and
verifies the destination outside timing.

## Deferred and known gaps

- Profiles/config files, nested `.syignore`, `--filter`, ignore templates,
  `--gitignore`, `--exclude-vcs`, `-L` follow links, `-j` parallelism, COW
  cloning, numbered/directory backups, directory type exchange, checksum mode,
  bandwidth/timeout flags, `--verify`, JSON, itemized output, and
  `--stats`/`--perf` are intentionally not carried over.
- No whole-tree preflight for ordinary sync and no remote overlap detection.
- No signal/cancellation handler or rollback; abrupt termination may leave
  `.sy-stage-*` files.
- `-A` only translates Linux `system.posix_acl_*` xattrs; other ACL stores are
  untouched.
- No CI run has been observed from this branch yet; the workflow triggers on
  `rewrite/clean-slate` once pushed.

## Parity gates

Behavioral semantics are the contract in [architecture.md](architecture.md),
including its "Changes to the user contract" table. The old test suite was
removed with the old engine; its cases are rewritten as black-box tests per
milestone (`tests/clean_slate_sync.rs`). A milestone is done when its tests
pass and the desktop pipe benchmarks show no regression category versus rsync.
