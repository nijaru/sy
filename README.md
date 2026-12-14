# sy

> [!WARNING]
> **Experimental software.** `sy` is pre-1.0 and still evolving; test on
> disposable copies before relying on it for irreplaceable data.

[![CI](https://github.com/nijaru/sy/actions/workflows/ci.yml/badge.svg)](https://github.com/nijaru/sy/actions)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

Fast one-way file synchronization in Rust, using rsync's CLI mental model
without attempting rsync wire compatibility.

## Install

Download sy 0.6.0 from [GitHub Releases](https://github.com/nijaru/sy/releases)
or install it from crates.io with stable Rust:

```bash
cargo install sy --locked
```

This checkout is the unreleased 0.6.1 candidate. To build it on Linux or macOS:

```bash
cargo build --locked --release
./target/release/sy /source /destination --dry-run
```

Windows builds are compile-checked but do not support synchronization. For SSH,
use matching release binaries on both ends. This checkout uses private wire
v5.0 and cannot sync over SSH with released 0.5.0 or older. Development builds
can also have different protocols despite reporting the same package version.
If the handshake fails, check which executables the
local and remote shells find:

```bash
command -v sy; sy --version
ssh host 'command -v sy; sy --version'
```

> [!WARNING]
> **Do not rely on `--dry-run` to protect data in 0.4.0.** In a local test
> with the published macOS ARM64 binary, a single-file dry run overwrote an
> existing destination file while reporting “no changes made.” Directory dry
> runs also created missing destination directories. Use only disposable
> copies with 0.4.0. The tested 0.5 build left the destination unchanged in
> those same cases.

For ACL preservation (`-A`), build with `cargo build --locked --release --features acl`
(requires `libacl` development headers on Linux). Static Linux/musl builds omit
ACL support so they remain standalone remote-agent binaries.

## Quick start

These examples use 0.6.0 syntax. If you built it above, use `./target/release/sy`
where the examples say `sy`.

```bash
# Copy the contents of /source into /destination
sy /source/ /destination

# Preview a mirror with a list of the proposed changes
sy -ani --delete /source/ /destination

# Apply the mirror: delete destination-only entries in scope
sy -ai --delete /source/ /destination

# Archive the directory itself as /destination/source, without deletions
sy -a /source /destination

# Remote sync over SSH (requires the same sy version on the remote host)
sy -a /local user@host:/remote
sy -a user@host:/remote /local
```

Each invocation runs once. Use an external watcher or script for repeated syncs
or pre/post commands.

## Usage

```text
sy [OPTIONS] <SOURCE> <DESTINATION>
```

Run `sy --help` or see [man/sy.1](man/sy.1) for the complete flag reference.

### Common flags

| Flag | Description |
|------|-------------|
| `-a, --archive` | Recurse and preserve permissions, timestamps, and symlinks (`-rlpt`) |
| `-n, --dry-run` | Preview changes without applying them |
| `--delete` | Delete destination-only entries in scope |
| `--max-delete <LIMIT>` | Cap mirror deletions by count or percentage. Default `50%`, use `0` to forbid deletions or `unlimited` to remove the cap |
| `--backup` / `--backup-mode <MODE>` | Enable backups with the operand-free flag and choose `simple` or `numbered` |
| `--modify-window <SECS>` | Allow this timestamp difference in the quick comparison. Default `0` |
| `--no-perms`, `--no-times`, `--no-links` | Override permission, time, and symlink handling enabled by other flags, including `-a` and `-L` |
| `--assume-exclusive-destination` | Allow compatible destinations where `sy` cannot prove owner-only staging. Requires exclusive access to the destination mount for the run |
| `-t, --preserve-times` | Preserve source modification times (default in this checkout) |
| `-p, --preserve-permissions` | Preserve permission bits |
| `-X, -A, -H, -F` | Preserve xattrs, ACLs (`acl` feature), hardlinks, BSD flags (macOS) |
| `-v, --verbose` / `-q, --quiet` | Increase verbosity (repeatable) / print errors only |
| `-i, --itemize-changes` | Print per-file change summaries |
| `--stats` / `--perf` | Print transfer statistics / timing summary |
| `--exclude <PATTERN>` | Exclude files matching pattern (repeatable) |
| `--include <PATTERN>` | Include files matching pattern (evaluated before `--exclude`) |
| `--filter <RULE>` | Ordered `+ PATTERN` / `- PATTERN` rules (also `include` / `exclude`). `!` clears the current list |
| `-z, --compress[=MODE]` | zstd compression (`auto`, `extension`, `always`, `never`) |
| `-j, --parallel <N>` | Upper limit on file concurrency; defaults adapt to the operation and resource limits |

This checkout preserves modification times by default, so repeating `sy src/ dest/`
skips files whose size and timestamp match. Use `--no-times` to opt out, even
with `-a` or `-t`. This can cause later runs to recopy unchanged files. With
released 0.6.0, pass `-t` or `-a` to get incremental copies by timestamp.

With `--size-only` or a positive `--modify-window` on a quick check, time
preservation still requires `-t` or `-a`. Otherwise a skipped file with different
contents could acquire the source timestamp and fool the next quick check.

`sy -a src dest` copies `src` as `dest/src` and preserves that directory's
mode and mtime. `sy -a src/ dest` copies just the contents and leaves the
operator-selected destination root's metadata alone. With `--delete`, those
same forms mirror `dest/src` or all of `dest`, respectively. Exclusions protect
matching destination entries from deletion. A source directory pruned by an
ignore rule protects the matching destination name regardless of its type.

Use `--dry-run --itemize-changes` before mirroring. For directory copies, the
header gives the destination root for the listed paths. `.` refers to the
copied root itself; its metadata line shows what will be preserved, not
a comparison of old and new values.

With `-p`, new copied directories stay owner-only until their contents are
ready. Existing copied directories are narrowed before writing children if
their group or other mode bits exceed the source's. If comparison policy
requires keeping the old mode, or an ACL prevents checking access, `sy`
refuses rather than writing those children.

`-X`, `-A` and `-F` currently require the trailing slash for directory operands;
they do not apply to `dest/src` itself.

### Remote sync (SSH)

`sy` uses external OpenSSH to launch `sy __serve` on the remote host over a
private multiplexed v5.0 protocol. Install a v5.0-capable `sy` on both peers.
The agent rejects earlier wire versions before accessing the remote operand.
Startup takes one round trip.

```bash
sy -a /local user@host:/remote
sy -a user@host:/remote /local
sy -a /local user@host:/remote --timeout 30 --contimeout 10
```

By default, local sync allows up to 10 concurrent file operations. SSH uses a
wider automatic window to hide network latency. Set `--parallel` or a profile
value to limit concurrency further. When Linux cgroup v2 reports a tight memory
or task limit, both the CLI and the SSH agent reduce concurrent work and use
smaller transport queues automatically. A constrained SSH agent also tells
the client to reduce its file window. Low open-file limits on Unix trigger the
same behavior and keep nested copies from holding full directory chains open. These measures do not guarantee a minimum RAM requirement:
staging, temporary files and the OS page cache also use resources.

Changed SSH files are eligible for delta transfer when the existing destination
is at least 10 MiB.
For bandwidth-limited SSH transfers, `--bwlimit=4194304` (4 MiB/s) or a lower
limit makes existing files of 4 MiB or larger eligible. The limit must be
positive. One budget covers all concurrent file payloads, with an initial
burst of one second's worth of bytes. SSH push counts sent payload bytes;
pull paces decoded file data before staging. Protocol overhead and bytes copied
from an existing delta basis are not included, so this is not a wire-rate cap.

`--contimeout` sets OpenSSH's connection timeout. `--timeout` bounds the
application handshake and stalls during transport I/O. Intentional
`--bwlimit` waits do not count as I/O stalls. Ctrl-C cancels an SSH run
through the connector's final exit. A cooperating peer gets time to clean
up staging; files already committed are not rolled back.

SSH pulls support `--delete` (with source-ignore protection and `--max-delete`).
`--remove-source-files` and `--copy-links` (`--links=follow`) are refused on
pulls when enabled. `--no-links` overrides `-L`. Local copies and pushes
can follow links or remove files when copying a directory. Combining the two
can invalidate a different file’s followed link and is refused.

Use `--delete` explicitly for mirror deletion. The former `-d` alias is
rejected, and `--dirs` is the non-recursive directory option. The default
deletion ceiling is 50% of eligible destination entries. Use
`--max-delete=0` to refuse all deletions or `--max-delete=unlimited` to
remove the ceiling.

`--modify-window <SECS>` gives the size-and-mtime quick comparison a
timestamp tolerance. The default is zero. `--no-perms`, `--no-times`,
and `--no-links` disable the corresponding preservation behaviors,
including when `-a` is set.

### Filters

```bash
# Exclude patterns or read them from a file
sy /source /dest --exclude "*.log" --exclude ".git"
sy /source /dest --exclude-from .syignore

# Include specific patterns alongside an exclude
sy /source /dest --include "*.rs" --exclude "*"

# Explicit first-match-wins ordering
sy /source /dest --filter "+ *.rs" --filter "- *.log"
```

Filter precedence: `--filter` rules (in CLI order), then `--include` /
`--include-from`, then `--exclude` / `--exclude-from` / `--exclude-vcs`, then
`--exclude-template`, then `.syignore` in a local source directory. With
`--gitignore`, the source scan prunes ignored entries before applying these
filters, so `--include` cannot re-include a pruned entry. Local sync and SSH
pull skip excluded special files such as FIFOs. A selected special file
fails preflight before any destination changes.
A local `.syignore`
that cannot be read or parsed stops the run, including previews. See
[templates/README.md](templates/README.md) for reusable ignore templates.

### Backups and verification

```bash
# Back up overwritten or deleted files
sy /source /dest --backup
sy /source /dest --backup --backup-dir /backups --suffix .bak
sy /source /dest --backup --backup-mode=numbered

# Verify staged bytes with BLAKE3 before committing local writes
sy /source /dest --verify=after

# Read-only integrity audit (local paths)
sy /source /dest --verify=only
```

`--backup` takes no value. `--backup` and `--backup-dir` enable simple
backups by default. `--backup-mode=numbered` adds a numeric run version
(`file.~VERSION~`) and protects existing numbered backups during mirror
deletion. Overwriting a destination symlink with backups enabled is refused.

An in-tree simple backup can replace an existing backup slot, but not a destination
name that another source entry maps to or a nonempty directory. If the names
overlap, use a different suffix or a separate backup directory. In-tree
rotation can retain older suffix chains such as `file.bak.bak` even with
`--delete`. Use a backup directory outside the destination tree if those names
should be eligible for deletion. With `-H`, selected hardlink groups reserve
backup slots for possible topology repairs, even if a group later needs no
repair.

SSH transfers are always BLAKE3-verified before the destination commit;
`--verify=after` enables the same staged verification for local copies.

## Feature status

| Feature | Status | Notes |
|---------|--------|-------|
| Local sync | Supported | Root-confined staged atomic replacement; APFS `clonefileat` (≥64 KiB) and Btrfs/XFS `FICLONE` |
| SSH push & pull | Supported | Private v5.0 protocol over OpenSSH (`sy __serve`), delta sync (rolling + BLAKE3), zstd compression |
| Filters & ignore files | Supported | `--filter`, `--include`/`--exclude`, `*-from`, `--exclude-template`, `.syignore`, `--gitignore`, `--exclude-vcs` |
| Mirror deletion (`--delete`) | Supported | Local, push, and pull; source-ignore protection and `--max-delete` threshold (default: 50%) |
| Hard links (`-H`) | Supported | Whole-group topology and metadata for local, SSH push, and SSH pull |
| Symlinks | Supported | `--links=preserve`, `follow` (`-L`, local/push), `skip` |
| Preservation (`-p`, `-t`, `-X`, `-A`, `-F`) | Supported | Unsupported combinations fail loudly instead of silently skipping |
| Backups (`--backup`) | Supported | Overwrites and regular-file deletions with `--backup-mode`, `--backup-dir`, and `--suffix` |
| Comparison & limits | Supported | `--checksum`, `--size-only`, `--update`, `--existing`, `--ignore-existing`, `--ignore-times`, `--bwlimit`, `--min-size`/`--max-size` |
| Verification & JSON | Supported | `--verify=after` / `--verify=only`, `--itemize-changes`, `--json` |
| Directory type transitions | Limited | A file or symlink can replace an empty directory in tree sync where native exchange is supported; nonempty directory replacement and directory-over-leaf are refused |
| Windows sync | Not supported | Compile-checked only |
| Bidirectional sync / watch / hooks | Removed | One-way, one-shot tool in 0.5 |
| Object stores (S3/GCS) | Not implemented | Out of scope for 0.5 |

## Behavior and limits

`sy` provides practical, observational synchronization rather than filesystem
snapshots or whole-run rollback. The current engine completes discovery and
preflight before writing and recaptures required source directory metadata
at finalization. The [replacement design](docs/architecture.md) proposes
earlier publication for ordinary copies and different timestamp handling.
Those changes are **not in this build**.

- **Overlap checks**: Local sync refuses obvious self-sync and overlapping
  `SOURCE`, `DESTINATION`, and `--backup-dir` paths before scanning (including
  dry runs). It does not attempt to detect every bind mount or remote alias.
- **Staged commits and cancellation**: Regular files are written to private
  same-filesystem staging, checked against the expected destination identity,
  and swapped into place. Cancelling or losing an SSH session stops new commits,
  but an already-admitted commit or earlier published files are not rolled back.
  On mounts that defer unlink, replacing or deleting a hardlinked file can
  require a verified surviving link inside the sync root. See the mounted
  destination policy below.
- **Concurrent writers**: sy checks for changes while reading a source and
  before publishing to the destination. It stops on a detected conflict, but
  validation and rename are separate syscalls. A change between them can be
  overwritten. If you need a consistent tree, sync from a snapshot and keep
  other writers off the destination.
- **Directory transitions**: Replacing a nonempty directory (even with
  `--delete`) or replacing a file/symlink with a directory is refused.
- **Source removal (`--remove-source-files`)**: Supported on local sync and SSH
  push only. A source file is unlinked only after the destination commit and
  requested preservation succeed; unchanged files require `--checksum` (and
  verified byte parity for `-H` groups).
- **Hard links (`-H`) and metadata updates**: Hardlink groups are processed one
  group at a time. Metadata-only updates isolate shared destination inodes
  rather than mutating outside links, and conflicting mode/ACL combinations fail
  loudly.
- **Deletion backups**: Regular files only (symlinks are never dereferenced into
  backups). Local deletion backups copy into staging before unlinking the target.
- **Audit and JSON bounds**: `--verify=only` reports exact totals while capping
  retained examples at 32 per category (64 KiB shared budget) and truncating
  long error messages at 2 KiB. `--json` emits sampled `planning` events and
  encodes non-UTF-8 paths losslessly as `{"encoding":"unix_bytes","bytes":[...]}`.

### Filename spelling on APFS

Local sync, SSH pull, and SSH push with a supporting agent can change an
existing file's case or Unicode normalization on an APFS destination to
match the source. Both destination names must resolve to the same single-link
regular file, the parent spelling must already match, and the selected
comparison must find no other update. If contents match but timestamps differ,
use `--checksum --no-times` to request only the spelling change. Use `-ni` to
preview `old -> new`. The rename writes no file data and does not count toward
`--max-delete`. If an SSH push loses confirmation of a rename, `sy` reports
that it may have committed and stops before mirror deletion. A new run checks
the destination again.

This applies to regular files in tree syncs, not directory names or
individually selected files. A spelling change cannot be combined with
backups, hardlink preservation, extended metadata preservation, or source
removal. During mirroring, an excluded source name can still protect a
verified destination alias. When a pruned name aliases a differently spelled
whole destination directory, `sy` may refuse the run rather than guess how to
protect its subtree. Upgrade an older v5 agent if it cannot supply the
observations needed for deletion protection.

### Mounted destinations

During planning, including dry runs, `sy` refuses destinations where it
cannot establish private owner-only staging. This includes FAT32, exFAT,
fixed-mode NTFS-3G, and NFS or SMB mounts whose permissions cannot establish
private staging. Permission-enforcing NTFS mounts can qualify directly.
These checks concern the destination. Read-only source copies can use
supported mounts without this assertion.

For local copies, SSH pushes, and SSH pulls, use
`--assume-exclusive-destination` only while you control all access to the
destination mount for the entire run. For an SSH push, the remote agent
qualifies the destination during preview and apply. When using `-a`
on a mount without proven private permissions, add `--no-perms` and omit
explicit ACL (`-A`), xattr (`-X`), and BSD flag (`-F`) preservation.
FAT32 and exFAT also require `--no-links` to skip symlinks and cannot
preserve hardlinks. On macOS FAT32 and exFAT, exclude AppleDouble files
with `--exclude='._*'` when mirroring. The filesystem can create these
sidecars independently of the copy.

```bash
sy -a --no-perms --no-links --assume-exclusive-destination --exclude='._*' \
  /source/ /Volumes/REMOVABLE/
```

FAT32 limits each file to 4 GiB minus one byte and compares mtimes at
two-second resolution. FAT32, exFAT, and NTFS destinations enforce the
mounted filesystem’s filename constraints. A leaf can replace an empty
directory only on a mount qualified for exchange. NFS and SMB stages are
written back before publication. When the result of a network mutation
cannot be established, the run stops admitting destructive work and retains
the remaining names for inspection.

## Benchmarks

[Btrfs comparisons and reproduction steps](docs/benchmarks.md) cover
different development builds. At `da18894`, sy was faster in all 15 local
cases. A later [PULL comparison](docs/benchmarks.md#batch-nested-pull-directory-finalization)
at `2733f4e` updated 2,800 small files in 112 ms versus rsync's 125 ms in
one directory, but took 190 ms versus 128 ms on the nested tree. These
are warm-cache medians over process pipes without added delay, not live SSH
results.

### Earlier local and SSH results

Compared against `rsync 3.5.2` using [scripts/benchmark.py](scripts/benchmark.py)
(5 iterations, warm cache, archive-style copies, exact destination tree verified
outside timing):

| Workload | macOS APFS (M3 Max) — initial / delta / unchanged | Linux Btrfs (i9-13900KF) — initial / delta / unchanged |
|----------|---------------------------------------------------|--------------------------------------------------------|
| `large_file` (102.4 MB) | 20.1 / 20.3 / 4.9 ms (**7.3× / 7.4× / 11.2× faster**) | 7.8 / 28.6 / 5.3 ms (**10.2× / 2.8× / 8.9× faster**) |
| `mixed` (505 files, 56.3 MB) | 103.6 / 28.1 / 15.0 ms (**2.1× / 2.0× / 4.6× faster**) | 62.1 / 12.4 / 9.0 ms (**1.3× / 4.4× / 5.6× faster**) |
| `small_files` (1,000 × 1 KiB) | 103.0 / 30.9 / 11.3 ms (**2.5× / 2.2× / 3.5× faster**) | 66.1 / 16.1 / 9.4 ms (**1.1× / 3.4× / 5.4× faster**) |
| `source_code` (5,000 × 5 KiB, 200 dirs) | 642.6 / 120.1 / 58.4 ms (**1.9× / 1.7× / 1.6× faster**) | 290.6 / 55.6 / 31.6 ms (1.8× slower / **2.1× / 2.4× faster**) |
| `deep_dirs` (100 files, depth 10) | — | 101.1 / 39.1 / 16.3 ms (1.9× slower / **1.3× / 3.0× faster**) |

These figures are from earlier development builds (Linux: `b42ab10`), not
measurements of the released binaries. Initial copies of
directory-heavy trees were slower than `rsync` on Btrfs. Over a simulated
20 ms round-trip link capped at 4 MiB/s, SSH delta tuning cut the time to sync
a 64 KiB edit to an 8 MiB file from 2.22 s to 0.31 s on push and from 2.16 s
to 0.28 s on pull. Both `sy` builds used `--bwlimit=4194304`; the link
simulator independently enforced the cap. `rsync` still took about 0.23 s in
both directions and was also faster on the small-file SSH workload.

### NTFS-3G push

The 0.6.1 candidate at `dee3acf`, released sy 0.6.0, and rsync 3.5.2 were
compared on the same 698-file tree on Fedora, from Btrfs to fixed-mode NTFS-3G. The tools ran
their real clients and agents over process pipes, not OpenSSH. These are
wall-clock medians of three interleaved samples per case. Names, contents, and
descendant timestamps were verified outside timing. sy used
`-a --no-perms --assume-exclusive-destination` on disposable scratch; rsync used
`-rlt`.

| Workload | Added RTT | sy 0.6.0 | sy 0.6.1 candidate | rsync 3.5.2 |
|----------|----------:|---------:|-------------------:|------------:|
| Initial copy | 0 ms | 1.36 s | 0.51 s | 0.21 s |
| Unchanged dry run | 30 ms | 12.70 s | 0.37 s | 0.25 s |
| Unchanged apply | 30 ms | 14.17 s | 0.31 s | 0.27 s |
| One changed file | 30 ms | 14.30 s | 0.40 s | 0.25 s |
| Initial copy | 30 ms | 22.49 s | 1.60 s | 0.43 s |

rsync was faster on this fixture, especially for the initial copy. Batched
qualification requires support on both sy peers. On supported Linux kernels,
the sy agent can also query FUSE mount options by descriptor instead of
rereading the mount table. Staging refusal and explicit exclusivity are unchanged.

A later interleaved comparison used the same fixture and a 2,800-file,
701-directory tree. The original directory profiles can now travel with the
scan instead of requiring separate lookups. Large fresh pushes can use a
larger automatic work window when the connection is delayed and both peers
have headroom. Fast connections, explicit limits, and older agents keep their
usual window.

| Workload | Added RTT | `fcc3aac` | Optimized 0.6.1 | rsync 3.5.2 |
|----------|----------:|----------:|----------------:|------------:|
| 698 files, initial | 0 ms | 0.391 s | 0.418 s | 0.172 s |
| 698 files, initial | 30 ms | 1.382 s | 1.054 s | 0.402 s |
| 2,800 files, initial | 0 ms | 1.124 s | 1.093 s | 0.350 s |
| 2,800 files, initial | 30 ms | 4.088 s | 2.772 s | 0.549 s |
| 2,800 files, unchanged | 30 ms | 1.066 s | 0.491 s | 0.505 s |

Each row is the median of five interleaved runs with the same verification as
above. The wide unchanged run was comparable to rsync on this fixture; rsync
was still considerably faster on initial copies.

A separate seven-run comparison on the wide tree tested fresh copies to both
Btrfs and NTFS-3G at 30 ms added latency. Extending absent-parent batching to
uniform destinations cut Btrfs PUSH from 3.73 s to 2.06 s (rsync: 0.36 s).
On NTFS-3G, combining native queries cut zero-delay PUSH from 1.05 s to
0.99 s (rsync: 0.38 s). These are process-pipe timings for small files, not
live SSH timings or a claim of parity on fresh copies.

In another paired run on the wide tree, more directory lookahead and buffered
journal replay cut fresh PUSH at +30 ms from 2.37 to 2.08 s on Btrfs and from
2.70 to 2.45 s on NTFS-3G. Rsync took 0.39 and 0.56 s respectively. The change
keeps the same limit on active operations and does not change the protocol.

To run the local benchmark harness:

```bash
cargo build --release
python3 scripts/benchmark.py --quick --sy-binary target/release/sy
cargo bench  # Engine and codec microbenchmarks
```

For an A/B comparison between two `sy` binaries against the same fixture:

```bash
python3 scripts/benchmark.py --scenario small_files --iterations 6 \
  --sy-binary /path/to/candidate/sy --baseline-binary /path/to/baseline/sy
```

## Configuration

`sy` supports named profiles in its config file (`~/.config/sy/config.toml` on
Linux, `~/Library/Application Support/sy/config.toml` on macOS; run
`sy --list-profiles` to print the exact path):

```toml
[profiles.backup]
source = "/source"
destination = "user@host:/backups/source"
delete = true
parallel = 8
exclude = [".git", "node_modules", "*.pyc"]
```

Run a profile with `sy --profile backup` (CLI flags override profile fields), or
inspect profiles with `--list-profiles` and `--show-profile <NAME>`.

## Comparison to rsync

| Feature | sy | rsync |
|---------|-----|-------|
| Wire protocol | Private v5.0 (`sy __serve`) | rsync protocol |
| Delta sync | Rolling + BLAKE3 | Rolling + MD5/xxHash |
| COW cloning | APFS (`clonefileat`), Btrfs/XFS (`FICLONE`) | No |
| Compression | zstd | zlib / zstd / lz4 |
| Parallel transfers | Built-in (`-j`) | Single-stream |

`sy` is not a drop-in `rsync` replacement; if you need wire compatibility with
an existing `rsync` server, use `rsync`.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for build setup and verification gates:

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

## Changelog

See [CHANGELOG.md](CHANGELOG.md).

## License

MIT
