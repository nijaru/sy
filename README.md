# sy

Fast one-way file synchronization in Rust with a small rsync-style CLI and a
private remote protocol.

> [!WARNING]
> **Rewrite branch, unreleased.** This checkout is
> `rewrite/clean-slate`, a from-zero replacement of the 0.6.x engine. It has
> no CLI or wire compatibility with released `sy` builds or `main`, and `sy`
> over SSH requires the same build on both ends. No release is cut from this
> branch; use disposable copies until it ships.

## Build

Linux and macOS only, with stable Rust (edition 2021). Remote sync also needs
`ssh` and a matching `sy` on the remote host's `PATH`.

```bash
cargo build --locked --release
./target/release/sy --help
```

So far the branch is local-build only: `cargo install sy --locked` still
installs the old engine from crates.io.

## Quick start

```bash
# Copy the contents of /source into /destination
sy /source/ /destination

# Archive the directory itself as /destination/source
sy -a /source /destination

# Preview changes without writing anything
sy -a -n --delete /source/ /destination

# Mirror changes, deleting destination-only entries
sy -a --delete /source/ /destination

# Remote push and pull over SSH
sy -a /local user@host:/remote
sy -a user@host:/remote /local
```

Each invocation runs once and prints a summary line to stdout:

```text
42 created, 0 updated, 7 skipped, 3 deleted, 1 backups, 2 dirs, 1048576 bytes, 0 sources removed
```

`-v` also prints each create, update, or hardlink line. Exit status is `0` on
success, `1` after a sync error (already-published work remains), and `2` for
an operand or command-line error.

## Usage

```text
sy [OPTIONS] SOURCE... DEST
```

The last operand is the destination; all earlier operands are sources. See
`man/sy.1` or `sy --help` for the generated flag reference.

A trailing slash on a source directory copies its contents; without one, the
destination gains a child named after the source. The rule applies to local
copies and both remote directions. Multiple local sources are allowed; only
one operand may be remote, and both operands cannot be remote.

| Flag | Behavior |
|------|----------|
| `-a, --archive` | Preserve permissions and modification times (`-p -t`) |
| `-p, --perms` | Preserve permission bits |
| `-t, --times` | Preserve modification times |
| `-H, --hard-links` | Recreate source hardlink groups |
| `-X, --xattrs` | Copy extended attributes |
| `-A, --acls` | Copy POSIX access and default ACLs (Linux `system.posix_acl_*`) |
| `-n, --dry-run` | Report changes and counts; write nothing to the destination |
| `-v, --verbose` | Print each published entry |
| `-l, --links` | Copy symlinks as symlinks (already the default) |
| `-u, --update` | Skip a file when the destination is newer |
| `-z, --compress` | Compress streamed file data on remote transfers with zstd |
| `-b, --backup` | Move replaced or deleted entries aside |
| `--backup-dir <DIR>` | Put backups under `DIR` (relative to `DEST` unless absolute); implies `--backup` |
| `--suffix <SUFFIX>` | Backup suffix, default `~` |
| `--ignore-existing` | Skip files and symlinks that already exist at the destination |
| `--existing-only` | Skip files and symlinks missing at the destination; directories still merge |
| `--size-only` | Skip regular files whose size matches |
| `-I, --ignore-times` | Skip regular files whose size matches, regardless of timestamp |
| `--modify-window <SEC>` | Treat mtimes within `SEC` seconds as equal; default `0` |
| `--delete` | Remove destination-only entries |
| `--delete-excluded` | Also remove destination-only entries matching a filter |
| `--max-delete <N>` | Refuse the run if more than `N` entries would be deleted |
| `--no-delta` | Disable delta transfer |
| `--remove-source-files` | Unlink each regular source file after it is published |
| `--exclude <PATTERN>` | Exclude matching paths (repeatable, first match wins) |
| `--include <PATTERN>` | Include matching paths (repeatable, first match wins) |

By default only file contents and directory entries are copied. Pass `-a` or
`-t` to preserve mtimes so repeated runs can skip unchanged files; without
time preservation a same-size file with a different mtime is copied again.

`SOURCE... DEST` also accepts single files and symlinks. A lone local file
source copies to `DEST` itself (renaming it) unless `DEST` is an existing
directory, in which case it lands inside as `DEST/basename`. With several
sources, file and symlink sources land inside `DEST`. A remote file source
behaves the same way for PULL. For PUSH of a file, end the remote destination
with `/` to place it inside that directory; otherwise the remote path is the
destination file name.

### Filters

`--include` and `--exclude` are evaluated in command-line order and the first
match decides. Patterns support `*` and `?` within a path component, `**`
across components, a trailing `/` for directories only, and anchoring with a
leading `/` or any `/` inside the pattern. Patterns without a slash match the
final component. Excluded source directories are not descended; excluded
destination entries are protected from `--delete` unless `--delete-excluded`
is given.

### Comparison and metadata

Regular files are skipped when size and mtime match (within
`--modify-window`), unless `-p` sees a mode difference. `--size-only` and
`-I` skip based on size alone; `-u` additionally keeps a newer destination;
`--ignore-existing` and `--existing-only` limit which entries are written.

Files are written to a hidden staging name in the destination directory and
published with one rename. Source identity, size, and mtime are rechecked at
the end of the read. Symlinks are copied as symlinks; a destination symlink
leaf is never followed. Type mismatches are refused: a regular file will not
replace a directory or symlink, a directory will not replace a non-directory,
and a symlink will not replace a directory. Selected special files (FIFOs,
devices, sockets) fail the run when reached. Directories are merged and their
permissions, xattrs, ACLs, and mtimes (when requested) are applied after their
children. With `-a` the destination root receives the source root's metadata
even for a contents copy.

`-H` links later members of a source hardlink group to the first published
copy. `-X` copies all readable xattrs when requested. `-A` copies the Linux
POSIX ACL xattrs; platforms without them read nothing. `--remove-source-files`
unlinks a regular file only after its publication succeeds (including each
extracted hardlink); skipped files, symlinks, and directories stay.

### Mirror deletion and backups

`--delete` removes destination-only entries after processing the source
entries of a directory. Deletion is recursive for destination-only
directories. Filters protect matching destination entries unless
`--delete-excluded` is set. `--max-delete N` counts the deletable entries for
the whole tree before any destination write and refuses the run when the count
exceeds `N`; there is no default limit.

Backups use `rename`: regular files replaced by a regular file, and
non-directory entries removed by `--delete`, move to `name<suffix>` or to
`--backup-dir` instead of being unlinked. Existing backup targets are
overwritten, and the backup destination must be on the same filesystem.
Numbered backups and backing up symlink overwrites or removed directories are
not implemented.

### Delta transfer and compression

Changed files of at least 1 MiB (and at most 256 MiB) use delta transfer when
a non-empty regular destination file exists. The receiver builds block
signatures from the destination, the source streams copy and literal
operations, and `--no-delta` forces whole-file copies. Local delta verifies
copied blocks as it writes and falls back to a full rewrite on mismatch;
remote delta uses BLAKE3 block signatures. Whole-file remote streams are
verified end to end with BLAKE3 and the source identity/size/mtime checks. On
local disk delta can cost more than a whole-file copy; it is aimed at slow
media and remote links.

`-z` applies zstd compression to streamed whole-file chunks on PUSH and PULL.
Delta streams are not compressed.

### Remote sync

Remote operands use `[user@]host:path`. The client runs
`ssh -T [-l user] -- host sy __serve`, so `~/.ssh/config` aliases and options
work. `__serve` is an internal agent entry point; stdout carries a framed
postcard wire protocol (private version 1) and stderr is inherited. Both
sides must run the same build. There are no timeout, bandwidth limit, port,
or extra-SSH-argument flags; use an SSH config alias for connection settings.

PUSH runs the destination engine on the remote agent; PULL runs it locally
against the remote source. Both directions support filters, deletion,
filter-protected deletion with `--max-delete`, backups on the destination,
`-H`, `-X`, `-A`, `-z`, source removal, and delta updates. The agent validates
wire-supplied relative paths against its configured root and refuses path
escapes.

## Not implemented yet

This branch drops the old engine rather than carrying its features forward.
The following 0.6.x surfaces are absent:

- profiles/config files, `.syignore`/`--exclude-from`/`--filter`/
  `--exclude-template`/`--gitignore`, and `--exclude-vcs`
- `-L`/`--copy-links`, `-j`/`--parallel`, COW cloning (`clonefileat`,
  `FICLONE`), numbered backups, directory backup, and directory type exchange
- `--checksum`, `--min-size`/`--max-size`, `--verify`, `--json`,
  `--itemize-changes`, `--stats`/`--perf`, `--bwlimit`, `--timeout`/`--contimeout`,
  `--no-perms`/`--no-times`/`--no-links`, and Windows compile support
- general whole-run preflight, signal/cancellation handling, or rollback. A
  late error stops further admission and reports the error, leaving
  independent published work in place. Abrupt process termination can leave
  `.sy-stage-*` files behind.

## Benchmarks

Desktop Linux evidence and the exact fixture/reproduction notes live in
[docs/clean-slate.md](docs/clean-slate.md). Median warm-cache release timings
from interleaved runs with rsync on the same fixture:

| Workload | sy | rsync |
|----------|---:|------:|
| Nested tree, 10% edits | 81 ms | 143 ms |
| Flat tree, 10% edits | 77 ms | 131 ms |
| Nested fresh copy | 53 ms | 109 ms |
| Nested unchanged | 11 ms | 66 ms |
| Deep tree (60 levels), all edited | 8 ms | 55 ms |

Over process pipes with an SSH-like shim, nested PULL edits took 129 ms versus
85 ms for a local sy copy (still ahead of the 143 ms local rsync). Large-file
local delta (64 MiB, 100 scattered edits) took about 100 ms versus rsync's
80 ms; whole-file copy took 17 ms. These are process-pipe measurements, not
live SSH results.

Run the harness on an idle desktop with release builds:

```bash
cargo build --locked --release
python3 scripts/clean-slate-bench.py
```

[scripts/benchmark.py](scripts/benchmark.py) and
[docs/benchmarks.md](docs/benchmarks.md) record the old engine's experiments
from `main`, not this branch.

## Documentation

- [docs/clean-slate.md](docs/clean-slate.md): branch status, milestones, and
  current benchmark evidence
- [docs/architecture.md](docs/architecture.md): target design and user-contract
  changes the rewrite is converging on
- [docs/bulk-execution.md](docs/bulk-execution.md): design rationale from the
  old engine's costs
- [CONTRIBUTING.md](CONTRIBUTING.md): build and verification commands
- [CHANGELOG.md](CHANGELOG.md): release history for `main` up to 0.6.1

## License

MIT
