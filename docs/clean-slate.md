# Clean-slate rewrite

Status: **milestone 0 (skeleton)** on branch `rewrite/clean-slate`.
The `main` branch keeps the 0.6.x engine; this branch rebuilds `sy`
from the design in [architecture.md](architecture.md) ("Decision:
reconcile at the destination") and [bulk-execution.md](bulk-execution.md),
without carrying the old planner, controller, namespace catalogue, or
wire protocol forward. Nothing here is released; there is no wire or
CLI compatibility with 0.6.x until a milestone explicitly adds it.

## Principles

- The destination reconciles one directory at a time and publishes
  ready work before later siblings are discovered. Directory is the
  admission unit; there is no whole-tree discovery barrier or global
  namespace seal on the ordinary path.
- Failures are reported with exact partial progress: independent work
  already published stays published; destructive phases (deletion,
  source removal) stay gated on complete discovery.
- Never follow symlinks implicitly, never replace a destination entry
  whose type does not match, publish files by rename from a staging
  file in the destination directory.
- Verify before publish: source identity/size/mtime stability across
  the read, content digest on the wire milestones.
- Prefer eliminating work (round trips, rereads, rescans) over caching
  or concurrency tweaks; parallelism is for large directories only.

## Target layout

- `src/engine.rs` — destination-driven reconciler (local source first,
  then the same core over remote streams).
- `src/wire.rs` (M2) — continuous credit-controlled streams
  (listings, requests, data, results) over one framed connection;
  `sy __serve` is the remote agent. No per-operation RPC lifecycle.
- `src/cli.rs` — usage-rs derive facade; generated help, KDL spec,
  shell completions, and the manpage (`examples/man-gen.rs`, needs
  the `usage` CLI on PATH). Filter ordering is re-derived from argv
  in `main` to keep first-match-wins across include/exclude.

## Milestones

- **M0 (this commit):** local contents/directory copy of regular files
  and directories, `-a/-t/-p/-n/-v`, atomic staged publication,
  late errors with partial progress, directory metadata postorder.
- **M1 (in progress):** filters (`--include`/`--exclude`, first match
  wins), symlinks copied as symlinks, and skip rules
  (`--ignore-existing`, `--existing-only`, `-u`, `--size-only`,
  `-I`, `--modify-window`), file operands, multiple sources, and
  the usage-rs CLI facade are in. M1 remaining: profile/config
  parity from the old CLI (deferred; clean-slate has none).
- **M2 (in progress):** the engine now runs over a `SourceAccess`
  trait; PULL and PUSH work over one framed wire connection
  (`sy __serve` agent, external OpenSSH connector) with whole-file
  streaming and digest verification. Delta transfer for files
  >= 1 MiB (rolling weak checksum + BLAKE3 block signatures against
  the old destination file) works locally and remotely — the
  receiver sends block signatures, the sender scans and streams
  literal/copy ops — behind `--no-delta`. Compression remains.
- **M3 (in progress):** mirror deletion (`--delete`,
  `--delete-excluded`, `--max-delete` zero-writes gate), hardlink
  groups (`-H`), xattrs (`-X`), backups (`-b`, `--backup-dir`,
  `--suffix`), `--remove-source-files`, and ACLs (`-A`, via the
  `system.posix_acl_*` pseudo-xattrs; verified on Linux) are in.
  Source-side held-FD confinement is in: listings, opens, link
  reads, source removals, and the wire agent all resolve paths
  with openat/fstatat/unlinkat/readlinkat from a held root FD
  with `O_NOFOLLOW`, and wire-supplied relative paths are
  validated against escaping the root. Destination writes are
  FD-relative too: the engine holds the destination root FD and
  creates stages, directories, symlinks, and hardlinks with
  openat/mkdirat/symlinkat/linkat, publishes and deletes with
  renameat/unlinkat, moves backups with renameat between held
  directory FDs, and applies directory metadata with
  fchmod/futimens/fsetxattr on the opened directory. Plain path
  operations remain only where no held FD exists yet (creating
  the destination/backup roots themselves, and as fallbacks
  when the root FD could not be opened, e.g. dry-run against a
  missing destination).
- **M4 (early local evidence):** `scripts/clean-slate-bench.py` on an
  idle desktop, `-a`, medians of six interleaved runs: nested-edit
  sy 81 ms/80 cpu vs rsync 143/127; flat-edit 77/76 vs 131/100;
  nested-fresh 53/52 vs 109/98; nested-unchanged 11/11 vs 66/29.
  Remote PULL over a pipe shim (nested-edit, interleaved with local):
  129 ms/133 cpu vs 85/85 local — still ahead of the rsync-local
  143 ms reference and the old engine's ~190 ms remote nested-edit.
  Deep-tree gate (60 levels, warm copy, edit all): sy 8 ms vs
  rsync 55 ms. Large-file local delta (64 MiB, 100 scattered edits):
  sy ~100 ms vs rsync ~80 ms — the one measured local regression;
  signature building and the extra destination pass cost more
  than the bytes saved on local disk (whole-file copy is 17 ms).
  Delta still pays over slow media and remotely.

## Parity gates

Behavioral semantics are the contract in
[architecture.md](architecture.md), including its "Changes to the user
contract" table. The old test suite was removed with the old engine;
its cases are rewritten as black-box tests per milestone (see
`tests/clean_slate_sync.rs` for the M0 set). A milestone is done when
its tests pass and, from M2 on, the desktop pipe benchmarks show no
regression category versus rsync.
