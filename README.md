# sy

Sync files one way on Linux and macOS, locally or over SSH. `sy` uses
rsync-style paths and flags. Over SSH it can reuse unchanged blocks from
the destination. It doesn't speak the rsync protocol.

> [!WARNING]
> sy is experimental. Use with caution.

## Install

```sh
brew install nijaru/tap/sy
```

Or install from source with stable Rust:

```sh
cargo install sy --locked
```

[Download binaries and SHA-256 checksums](https://github.com/nijaru/sy/releases/latest)
for Apple silicon and Linux. On x86-64 Linux with glibc, choose the GNU build.
The static musl builds for x86-64 and ARM64 don't need a system libc.

## Copy files

```sh
sy -a photos/ backup/       # Copy the contents of photos into backup
sy -a photos backup/        # Copy the directory as backup/photos
sy -a notes.txt draft.txt   # Copy one file under a new name
```

Use `-a` for repeat copies. It preserves permissions and modification times
(`-p -t`), so the next run can skip files with matching sizes and timestamps.
That's a quick check, not a content comparison. Same-size edits within one
timestamp tick can be missed: 10 ms on exFAT, one second on HFS+ and two
seconds on FAT32. Use `-I` to force a copy. On macOS, FAT32 and exFAT don't
preserve Unix permissions.

Symlinks are copied as links. Hardlinks (`-H`), extended attributes (`-X`)
and Linux POSIX ACLs (`-A`) are separate options. With `-X`, both systems
must support the attributes being copied. For example, Linux generally
accepts `user.*` attributes on regular files but not on symlinks. On macOS,
sy leaves `com.apple.provenance` and FAT AppleDouble sidecars to the OS.
On FAT and exFAT, macOS can replace `._name` when writing `name`. If a
regular file occupies that sidecar name, sy stops rather than overwrite it.

You can merge several local sources into one directory. Directories with the
same name merge; conflicting file names stop the run.

## Sync over SSH

Install the same version of `sy` on both hosts. The remote shell must find
`sy` on its `PATH`. SSH config aliases work.

```sh
sy -a photos/ desktop:/srv/photos/    # Push
sy -a desktop:/srv/photos/ photos/    # Pull
```

Use one source and one destination. For a single-file push, end the remote
destination with `/` to put the file inside that directory. Use absolute
remote paths to avoid relying on shell expansion. Make sure the two paths
don't overlap: `sy` can't detect shared storage across hosts.

## Mirror a directory

By default, extra files at the destination stay there. `--delete` removes
them after copying succeeds. Preview the same command with `-n` first:

```sh
sy -anv --delete --max-delete 20 photos/ backup/
sy -av  --delete --max-delete 20 photos/ backup/
```

`--max-delete 20` refuses the run **before writing** if more than 20 entries
would be removed. Without it there's no limit. `-v` lists file and link
changes for local copies and pulls. Pushes print only a summary.

To keep the previous version of replaced or deleted files, add `-b` for a
`~` suffix or `--backup-dir .previous` for a directory under the destination.
Backups must be on the same filesystem. Keep backup names separate from
files you're syncing. For example, if the source includes `foo~`, sy refuses
to back up `foo` to that name. A later backup can overwrite an earlier
backup. This isn't a version history.

## Filters and ignore files

```sh
sy -a --exclude 'target/' --exclude '*.log' project/ backup/
```

The first matching rule wins. `--include` and `--exclude` rules, including
rules from `--include-from` and `--exclude-from`, apply in command-line order.
Then `sy` checks `.syignore` at the source root, not in subdirectories.
See [example ignore files](templates/README.md) for Rust, Node.js and Python.

`*` and `?` match within a path component, `**` can cross directories, and a
trailing `/` matches directories only. Excluding a directory skips its entire
subtree. Excluded destination entries survive `--delete` unless you also use
`--delete-excluded`.

## If a sync fails

`sy` stages each regular file before renaming it into place. A run isn't a
snapshot or a transaction: earlier changes remain after a failure. If SSH
disconnects, the remote side may already have made changes. Check both trees
and preview another run before retrying a mirror.

`--remove-source-files` waits for destination work to succeed, then rereads
and compares each transferred file or link on both sides before removing the
source. Skipped entries and directories stay. Keep both trees idle during
removal: checking and unlinking aren't atomic.

Exit status is `0` for success, `1` for a sync error and `2` for invalid usage.
Run `sy --help` for all options.

## Local performance

Median time for 2,800 files of 1 KiB each, using `-a` on Linux (Btrfs,
Core i9-13900KF). Each tool ran six times per case, alternating order.

| Local copy | sy 0.7.0 (GNU) | rsync 3.5.2 |
|---|---:|---:|
| First copy into 700 subdirectories | 58.1 ms | 107.7 ms |
| Update every file in those directories | 90.4 ms | 140.7 ms |
| Repeat with no changes | 19.6 ms | 64.3 ms |
| Update every file in one directory | 81.3 ms | 126.5 ms |

These are warm-cache, small-file workloads, not SSH or large-file results.
The [benchmark](CONTRIBUTING.md#benchmarks) checks the copied files outside
the timed run.

## Moving from 0.6.x

Upgrade both SSH endpoints together. The wire protocol and CLI changed.
Use `-t` or `-a` to preserve timestamps. Check scripts against `sy --help`:
profiles, nested ignore files, `--checksum`, `--json` and several other
0.6.x options are no longer supported.

[Changelog](CHANGELOG.md) · [Contributing](CONTRIBUTING.md) · [MIT license](LICENSE)
