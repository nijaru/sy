# Clean-slate rewrite

Status: **pre-release rewrite** on branch `rewrite/clean-slate`.
`main` keeps the 0.6.x engine; this branch rebuilds `sy` from the design in
[architecture.md](architecture.md) ("Decision: reconcile at the
destination") and [bulk-execution.md](bulk-execution.md), without carrying
the old planner, controller, namespace catalogue, or wire protocol forward.
Nothing here is released; there is no wire or CLI compatibility with 0.6.x
until a milestone explicitly adds it.

## Principles

- The destination reconciles one directory at a time and publishes ready work
  before later siblings are discovered. The directory is the admission unit;
  there is no whole-tree discovery barrier or global namespace seal on the
  ordinary path.
- Failures report exact partial progress: independent work already published
  stays published; destructive phases (deletion, source removal) stay gated
  on their checks.
- Never follow symlinks implicitly, never replace a destination entry whose
  type does not match, publish files by rename from a staging file in the
  destination directory.
- Verify before publish: source identity/size/mtime stability across the read,
  and BLAKE3 completion on wire streams.
- Prefer eliminating work (round trips, rereads, rescans) over caching or
  concurrency tweaks.

## Layout

- `src/engine.rs` — destination-driven reconciler over a `SourceAccess`
  trait (local filesystem or remote wire), including listing, staging,
  hardlinks, metadata, backups, deletion, and delta transfer.
- `src/wire.rs` — one framed postcard channel over stdio/SSH carrying
  listings, file/delta streams, symlink targets, source removal, and the final
  outcome; `sy __serve` is the remote agent.
- `src/cli.rs` — usage-rs 6.12 derive facade; generated help, KDL spec, shell
  completions, and the manpage (`examples/man-gen.rs`, `man/sy.1`).
  Filter ordering (first match wins across `--include`/`--exclude`) is
  re-derived from argv in `main`.

## Milestones

- **M0:** local contents and directory copy of regular files and directories,
  `-a/-t/-p/-n/-v`, atomic staged publication, late errors with partial
  progress, directory metadata postorder.
- **M1:** filters (`--include`/`--exclude`, first match wins), symlinks copied
  as symlinks, skip rules (`--ignore-existing`, `--existing-only`,
  `-u`, `--size-only`, `-I`, `--modify-window`), file operands, multiple
  local sources, and the usage-rs CLI facade.
- **M2:** `SourceAccess` split; PULL and PUSH over one framed wire connection
  with whole-file streaming and BLAKE3 verification; delta transfer for files
  >= 1 MiB and <= 256 MiB against an existing destination file, locally and
  remotely; `--no-delta`; zstd chunk compression (`-z`) for streamed remote
  files.
- **M3:** mirror deletion (`--delete`, `--delete-excluded`, zero-writes
  `--max-delete` precheck), hardlink groups (`-H`), xattrs (`-X`), backups
  (`-b`, `--backup-dir`, `--suffix`), `--remove-source-files`, and POSIX ACLs
  (`-A`, via the `system.posix_acl_access`/`system.posix_acl_default`
  pseudo-xattrs; verified on Linux). Source-side held-FD confinement covers
  listings, opens, link reads, source removals, and the wire agent (root-
  relative openat/fstatat/unlinkat/readlinkat with `O_NOFOLLOW`; wire rels
  validated against escaping the root). Destination writes are FD-relative
  too: the engine holds the destination root FD and creates stages,
  directories, symlinks, and hardlinks with openat/mkdirat/symlinkat/linkat,
  publishes and deletes with renameat/unlinkat, moves backups with renameat
  between held directory FDs, and applies directory metadata with
  fchmod/futimens/fsetxattr on the opened directory. Plain path operations
  remain only where no held FD exists yet (creating the destination/backup
  roots themselves, and as fallbacks when the root FD could not be opened,
  e.g. dry-run against a missing destination).
- **M4 (early local evidence):** `scripts/clean-slate-bench.py` on an idle
  desktop, `-a`, medians of six interleaved runs: nested-edit sy 81 ms/80 cpu
  vs rsync 143/127; flat-edit 77/76 vs 131/100; nested-fresh 53/52 vs
  109/98; nested-unchanged 11/11 vs 66/29. Remote PULL over a pipe shim
  (nested-edit, interleaved with local): 129 ms/133 cpu vs 85/85 local —
  still ahead of the rsync-local 143 ms reference and the old engine's
  ~190 ms remote nested-edit. Deep-tree gate (60 levels, warm copy, edit all):
  sy 8 ms vs rsync 55 ms. Large-file local delta (64 MiB, 100 scattered
  edits): sy ~100 ms vs rsync ~80 ms — the one measured local regression;
  signature building and the extra destination pass cost more than the bytes
  saved on local disk (whole-file copy is 17 ms). Delta still pays over slow
  media and remotely.

### Reproduction

On an idle Linux desktop with `rsync` and the fixture filesystem verified:

```bash
cargo build --locked --release
python3 scripts/clean-slate-bench.py
```

`scripts/clean-slate-bench.py` writes fixtures under `/var/tmp/sy-clean-bench`
by default, verifies the destination tree outside timing, and prints median
elapsed and CPU milliseconds. The remote PULL evidence used a temporary
process-pipe shim around `sy __serve`; it is not a live SSH measurement and
is not part of the script.

## Verified checks

At the time of writing, on macOS and desktop Linux:

```bash
cargo fmt --check
cargo clippy --offline --locked --all-targets -- -D warnings
cargo test --offline --locked
```

yield 33 integration tests in `tests/clean_slate_sync.rs` and four unit tests
(three in `src/engine.rs` and one CLI spec test), plus a man page drift check
(`cargo run --locked --example man-gen` followed by `git diff --exit-code
man/sy.1`).

## Deferred and known gaps

- Profiles/config files, `.syignore`/filter files/templates, `-L` follow
  links, `-j` parallelism, COW cloning, numbered/directory backups, directory
  type exchange, checksum mode, bandwidth/timeout flags, `--verify`, JSON,
  itemized output, and `--stats`/`--perf` are not carried over.
- Destination delta opens are `O_NOFOLLOW` but still path-addressed by the
  caller; full FD-relative basis opens remain future work.
- `--delete-excluded` covers destination-only matches; an excluded source
  directory that also exists at the destination is left untouched.
- No CI run has been observed from this branch yet; the workflow triggers on
  `rewrite/clean-slate` once pushed.

## Parity gates

Behavioral semantics are the contract in [architecture.md](architecture.md),
including its "Changes to the user contract" table. The old test suite was
removed with the old engine; its cases are rewritten as black-box tests per
milestone (`tests/clean_slate_sync.rs`). A milestone is done when its tests
pass and, from M2 on, the desktop pipe benchmarks show no regression category
versus rsync.
