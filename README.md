# sy

> [!WARNING]
> **Work in progress.** `main` is the unfinished 0.5 rewrite. The published
> crate is still on the older 0.4.x series; it does not include the changes
> described here. Test on disposable copies before trusting either version
> with important data.

[![CI](https://github.com/nijaru/sy/actions/workflows/ci.yml/badge.svg)](https://github.com/nijaru/sy/actions)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

Fast file synchronization. Same mental model as rsync, built in Rust.

## Try the 0.5 development build

From a checkout of `main`:

```bash
cargo build --release
./target/release/sy /source /destination --dry-run
```

To test ACL preservation, build with `cargo build --release --features acl`.
This needs platform ACL libraries (for example, `libacl` on Linux).

Static Linux/musl artifacts intentionally omit ACL support so they remain
standalone remote-agent binaries.

## Quick Start

```bash
# Basic sync
sy /source /destination

# Preview changes
sy /source /destination --dry-run

# Mirror (delete extra files)
sy /source /destination --delete

# Remote sync via SSH
sy /local user@host:/remote
sy user@host:/remote /local
```

## Features

- **Parallel** — bounded concurrent transfers, `-j N` to tune
- **Delta sync** — can reuse matching destination blocks on large SSH transfers
- **COW cloning & patching** — guarded APFS `clonefileat` (≥64 KiB) on macOS and
  `FICLONE` fresh cloning + descriptor-bound reflink patching on Linux Btrfs/XFS
- **rsync-compatible flags** — `--delete`, `--exclude`, `--compress`, `-i`, etc.
- **SSH sync** — private v4.0 protocol over SSH stdin/stdout (`sy __serve`)
- **Integrity** — BLAKE3-verified transfers; race-checked, staged atomic commits

## Usage

```
sy [OPTIONS] <SOURCE> <DESTINATION>
```

Each invocation runs once. Use an external watcher or script for repeated syncs
or commands before and after a sync.

### Common Flags

| Flag | Description |
|------|-------------|
| `-n, --dry-run` | Preview changes without applying |
| `-d, --delete` | Delete files not in source |
| `-v, --verbose` | Increase verbosity (repeatable) |
| `-q, --quiet` | Suppress output |
| `--stats` | Show transfer statistics |
| `--exclude <PATTERN>` | Exclude files matching pattern |
| `--exclude-from <FILE>` | Read exclude patterns from file |
| `--include <PATTERN>` | Include files matching pattern (use after `--exclude`) |
| `--compress` | Compress transfers (auto-detected) |
| `-j, --parallel <N>` | Parallel transfers (default: 10) |

Use `-t` or `-a` to preserve source modification times in local, push, and pull
transfers. Without them, `sy` does not apply source timestamps. Because the
default comparison uses size and mtime, a later bare sync may copy those files
again; use `-t` for timestamp-based incremental synchronization.

### Sync Modes

```bash
# Mirror mode
sy /source /dest --delete

# Directories only (no recursion)
sy /source /dest --dirs
```

### Remote Sync

```bash
# Push to remote
sy /local user@host:/remote

# Pull from remote
sy user@host:/remote /local

# With SSH timeout
sy /local user@host:/remote --timeout 30
```

SSH sessions widen the transfer pipeline to cover network latency. `-j` values
below 10 retain that concurrency limit; values of 10 or more use a window of
64–128 operations. The client shares a 16 MiB file-buffer budget, so larger
files can reduce actual concurrency.

Remote-to-local pulls support `--delete` with remote source-ignore protection
and the same `--max-delete` safety threshold as local sync and push.
`--remove-source-files` and `--copy-links` remain unsupported for pulls.

### Filters

```bash
# Exclude patterns
sy /source /dest --exclude "*.log" --exclude ".git"

# Exclude from file
sy /source /dest --exclude-from .syignore

# Include specific patterns (after exclude)
sy /source /dest --exclude "*" --include "*.rs"
```

### Backup & Safety

Local sync refuses obvious self-sync and overlapping operands before discovery,
including dry runs, hardlink and link-following modes, deletion, backups and
source removal. An explicit local backup directory must also be disjoint from
SOURCE. These checks compare ordinary paths and native identities; they do not
claim to detect every bind-mount or remote alias.

```bash
# Backup before overwrite
sy /source /dest --backup

# Custom backup directory
sy /source /dest --backup --backup-dir /backups

# Custom suffix
sy /source /dest --backup --suffix .bak

# Force delete when threshold exceeded
sy /source /dest --delete --force-delete
```

### Verification

```bash
# Verify staged content against the source before commit
sy /source /dest --verify=after

# Audit file integrity without modifying anything
sy /source /dest --verify=only

# Show itemized changes
sy /source /dest --itemize-changes
```

Remote transfers are always BLAKE3-verified against the source before the
destination commit; `--verify` adds staged verification on local copies.

`--verify=only` reports exact totals, but retains at most 32 examples per
category under a shared 64 KiB detail budget. Error messages are capped at
2 KiB and marked when shortened. Human output notes omitted entries. With
`--json`, the `files_mismatched_count`, `files_only_in_source_count`,
`files_only_in_dest_count`, and `errors_count` fields are the totals; their
corresponding arrays contain examples, not necessarily every finding.

`--json` emits sampled `planning` events during source discovery, destination
discovery, and comparison. `entries_seen` counts observations in that phase;
it is not the final count or a percentage. In human output, `--perf` shows
these samples on stderr unless quiet output is requested.

JSON paths are strings when valid Unicode. Otherwise they use
`{"encoding":"unix_bytes","bytes":[...]}` on Unix, or
`{"encoding":"windows_utf16","units":[...]}` on Windows, preserving the
native name without replacement characters. This encoding applies to event
paths and verification examples; it does not imply Windows sync support.

## Feature Status

Linux and macOS are the sync platforms exercised by CI. Windows is compile-checked
only; synchronization is not supported there yet because native race-safe file
identity and root-confined filesystem operations are not implemented.

The table describes the 0.5 development implementation, not a release or
cross-platform qualification claim. Local sync refuses obvious self-sync and
overlapping operands up front before discovery, including local `--backup-dir`
overlaps. See the [release gates](docs/architecture-0.5.md#05-release-gates).

| Feature | Status | Notes |
|---------|--------|-------|
| Local sync | Supported | Staged atomic regular-file replacement with binding checks |
| SSH push | Supported | Private v4.0 protocol over `ssh host sy __serve` |
| SSH pull | Supported | Whole-file and delta fetch with staged verification |
| Delta sync (SSH) | Supported | Rolling weak checksums + BLAKE3 strong block signatures |
| Filters (--exclude/--include) | Stable | rsync-style patterns, `--filter`, templates |
| Delete mode (--delete) | Supported | Local/push/pull, with source-ignore protection and `--max-delete` safety threshold |
| Compression (-z) | Stable | zstd, auto/always/never |
| Hard links (-H) | Supported | Whole-group topology and metadata for local, SSH push and SSH pull |
| Symlinks | Stable | `--links=preserve/follow/skip` |
| Backup mode (--backup) | Stable | Replacements and deletions |
| Atomic writes | Stable | Private staging, verified, atomic replace |
| Preservation (-X/-A/-F) | Stable | xattrs; ACLs with the `acl` feature; BSD flags on macOS. Unsupported combinations fail loudly rather than being silently skipped |
| --bwlimit | Stable | Paced at the byte stream |
| --checksum | Stable | BLAKE3 content comparison instead of mtime+size |
| --update / --existing | Stable | Comparison modes for selective sync |
| --ignore-times / --ignore-existing | Stable | Force transfer / skip existing |
| --verify | Stable | Staged verification (`after`/`only`) |
| Directory type transitions | Limited | A file or symlink can replace an empty directory in tree sync where native exchange is supported. Selected-leaf directory targets, nonempty directory replacement, and directory over file/symlink are refused. |
| Bidirectional sync (bisync) | Removed | Not part of 0.5 |
| S3/GCS endpoints | Planned | Not part of 0.5 (local and SSH sync engine focus) |

Nonempty directory replacements are refused even with `--delete`: descendant
identities are not yet carried into transaction cleanup. Existing deletion
scope, protected-descendant and threshold checks still apply before refusal.
Empty-directory replacement checks for children before exchange and uses only
`rmdir` afterward. If a child arrives after the check, the replacement may be
published, but cleanup fails and the old directory stays in private staging;
its children are never recursively deleted.

Symlink replacements use private same-filesystem staging, apply requested
mtime before publication, and validate the scanned destination and held parent.
Creates do not overwrite a name that appeared concurrently. Updates still use
separate identity checks and rename/exchange syscalls, not atomic
compare-and-swap; concurrent namespace writers can race those checks. Rename
also does not promise power-loss durability or whole-run rollback.

With `--remove-source-files`, transferred local or push sources are removed only
after commit and required preservation succeed. Remote-to-local pulls refuse
`--remove-source-files`. An unchanged regular file is eligible only
with `--checksum`: sy re-reads both files and checks requested permissions,
mtime, xattrs, ACLs and flags against the observed identities before removing
its source. Local and SSH push `-H` groups also verify actual byte parity before
any member's source removal, including quick-equal members. A changed destination or required
preservation failure stops the operation and retains the source. Other quick-check
skips and unchanged symlinks are retained.
Source/destination namespace aliases are refused; distinct hardlink names are
allowed. Remote files with indistinguishable inode and namespace identifiers
are conservatively treated as aliases. These checks are not atomic with source
unlink and do not provide isolation from concurrent namespace writers.

For staged file replacements, cancellation or a remote session ending closes
publication admission. A commit not yet admitted aborts staging and retains the
old destination. An admitted native commit may finish afterward; cancellation
cannot interrupt it or undo publication. A lost acknowledgement leaves completion
uncertain. This cutoff does not yet cover every directory, link, backup or
in-place metadata operation.

Local and SSH `-H` complete one selected group at a time. The first selected path in
catalogue order supplies baseline metadata; explicit preservation overrides it.
If any member transfers or destination links need repair, source bytes become
canonical for the group—even for quick-equal members. Already-linked groups
needing only metadata retain destination bytes; a private staged replacement
isolates changes from outside aliases. Fully matching linked groups stay
unchanged. Excluded and policy-skipped names are not members to coalesce.

SSH peers must support the same exact private protocol version, currently v4.0.
Group declarations and final acknowledgements bind all selected names; a lost
final acknowledgement does not authorize source removal.

Ordinary metadata-only updates isolate shared destination files in fresh inodes,
retaining OLD destination bytes rather than copying SOURCE bytes. Unrequested OLD
metadata is retained. `-X` mirrors native xattrs before mode and explicit `-A`, so
it can replace or remove Linux access ACLs too. An incompatible final ACL/mode
request fails rather than silently changing the intended mode. Qualified
single-link files may use non-atomic in-place setters; matching state avoids setters.

Observation checks are not snapshots or atomic compare-and-swap; earlier published
members remain if a later member fails. Source removal waits for verified
completion of every selected member.

Deletion backups apply to regular files only. Symlink targets are never copied.
A backup is staged and identity-checked before publication; failure leaves the
deletion candidate intact. Local deletion backups now copy then unlink rather
than rename, which adds I/O. As with source removal, final checks and namespace
mutation are not an atomic compare-and-swap.

## Benchmarks

The CLI harness compares archive-style copies of caller-owned files. On macOS
APFS (Apple M3 Max, 5 iterations), the current 0.5 build is faster than rsync
3.5.2 across local initial, delta, and unchanged runs (`small_files`,
`source_code`, `mixed`, and `large_file`). On native Linux Btrfs (Fedora x86-64,
i9-13900KF, 5 iterations), it is faster than rsync 3.5.2 on `small_files`
(1.18× initial, 4.51× delta, 5.70× unchanged), `mixed` (1.81× initial, 4.45×
delta, 5.50× unchanged), `large_file` (10.09× initial via `FICLONE`), and
`source_code`/`deep_dirs` delta and unchanged runs, while initial copies of
directory-heavy trees (`source_code` 205 ms vs 159 ms, `deep_dirs` 96 ms vs 54 ms)
remain slightly behind rsync due to staged per-file atomic commits. Live
macOS ↔ Fedora OpenSSH qualification (24 tests) passes. The harness checks exact
destination trees outside timing and reports unchanged samples only when public
transfer evidence proves zero file payload. Rates count logical file bytes, not
wire traffic.

```bash
cargo build --release
python3 scripts/benchmark.py --quick --sy-binary target/release/sy
cargo bench  # Engine and codec microbenchmarks
```

The quick run checks the harness; it is not a representative performance study.
For a local before/after comparison, build and preserve each release binary
separately, then run both against the same fixture:

```bash
python3 scripts/benchmark.py --scenario small_files --iterations 6 \
  --sy-binary /path/to/candidate/sy --baseline-binary /path/to/baseline/sy
```

The harness rotates both builds and rsync (if installed), verifies the results,
and saves individual timings and executable hashes. It rejects identical `sy`
binaries. Add `--phases` in a separate local run to record each `sy` sample’s
scan/planning and transfer/finalization times in `benchmarks/history.jsonl`.
These internal timings do not include process startup and are not rsync phase
timings.

## Configuration

sy supports named profiles in its configuration file (`~/.config/sy/config.toml`
on Linux, or `~/Library/Application Support/sy/config.toml` on macOS; run
`sy --list-profiles` to print the exact path):

```toml
[profiles.backup]
source = "/source"
destination = "user@host:/backups/source"
delete = true
parallel = 8
exclude = [".git", "node_modules", "*.pyc"]
```

Run a profile with `sy --profile backup` (CLI flags override profile settings),
or inspect configured profiles with `--list-profiles` and `--show-profile <NAME>`.

## Comparison to rsync

| Feature | sy | rsync |
|---------|-----|-------|
| Delta sync | Yes (rolling + BLAKE3) | Yes |
| COW reflinks | Linux Btrfs/XFS (`FICLONE`), macOS APFS (`clonefileat`) | No |
| SSH sync | Yes | Yes |
| Wire protocol | Custom | rsync protocol |
| Incremental | Yes | Yes |
| Compression | zstd | Multiple codecs |

**sy is not a drop-in rsync replacement.** Same mental model, different protocol. For rsync-to-rsync compatibility, use rsync.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for development setup and verification
gates.

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

## Changelog

See [CHANGELOG.md](CHANGELOG.md) for release history.

## License

MIT
