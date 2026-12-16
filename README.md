# sy

sy syncs files one way, locally or over SSH, on Linux and macOS. It uses
rsync-style paths and flags, but speaks its own protocol. Remote copies can
reuse unchanged blocks from the destination.

> [!WARNING]
> **Unreleased rewrite.** This checkout replaces the 0.6.x engine and is
> not CLI or wire compatible with released builds. Use the same revision on
> both ends of SSH and test on disposable copies before relying on it.

[Quick start](#quick-start) · [Usage](#usage) · [Mirroring](#mirror-deletion-and-backups) · [SSH](#remote-sync) · [Migrating from 0.6.x](#moving-from-06x)

## Build from source

Use stable Rust on Linux or macOS. Build from this checkout:
`cargo install sy --locked` still gets the old engine from crates.io.

```sh
cargo build --locked --release
./target/release/sy --help
```

The examples below assume the resulting `sy` is on your `PATH`. For SSH,
the initiating host needs `ssh`, and the remote shell must find `sy` on its
`PATH`. Build both from the same revision. The binaries can target different
platforms. Until the release version changes, `sy --version` alone cannot
distinguish this checkout from 0.6.1.

The release workflow targets Linux x86-64 (GNU and static musl), Linux
ARM64 (static musl), and Apple silicon (macOS). On recent x86-64 glibc
systems, prefer the GNU build for large directory scans. The static Linux
builds need no system libc.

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
sy -a /local/ user@host:/remote
sy -a user@host:/remote/ /local
```

Use `-a` for repeat syncs. It preserves permissions and modification times,
so files with matching size and mtime can be skipped. Use `-t` for times alone.
Preview `--delete` with `-n` first: a sync is not a transaction.

Each invocation runs once and prints a summary line to stdout:

```text
42 created, 0 updated, 7 skipped, 3 deleted, 1 backups, 2 dirs, 1048576 bytes, 0 sources removed
```

`-v` lists file and link changes for local copies and pulls. Pushes print
only the summary. Exit status is `0` on success, `1` after a sync error
(already-published work remains), and `2` for an operand or command-line error.

## Usage

```text
sy [OPTIONS] SOURCE... DEST
```

The last operand is the destination; all earlier operands are sources. See
`man/sy.1` or `sy --help` for the generated flag reference.

A trailing slash on a source directory copies its contents; without one, the
destination gains a child named after the source. The rule applies to local
copies and both remote directions. A trailing slash on a single-file
destination treats it as a directory, even when that directory does not exist
yet. Multiple sources require a local destination and local sources. SSH
takes one source and one destination, exactly one of them remote.

<details>
<summary>All command-line options</summary>

| Flag | Behavior |
|------|----------|
| `-a, --archive` | Preserve permissions and modification times (`-p -t`) |
| `-p, --perms` | Preserve permission bits |
| `-t, --times` | Preserve modification times |
| `-H, --hard-links` | Recreate source hardlink groups |
| `-X, --xattrs` | Copy extended attributes (excluding POSIX ACL pseudo-xattrs) |
| `-A, --acls` | Copy POSIX access and default ACLs (Linux `system.posix_acl_*`) |
| `-n, --dry-run` | Report changes and counts; write nothing to the destination |
| `-v, --verbose` | List file and link changes for local copies and pulls |
| `-l, --links` | Copy symlinks as symlinks (already the default) |
| `-u, --update` | Skip a file when the destination is newer |
| `-z, --compress` | Compress remote whole-file data with zstd, not deltas |
| `-b, --backup` | Move replaced or deleted entries aside |
| `--backup-dir <DIR>` | Put backups under `DIR` (relative to `DEST` unless absolute); implies `--backup` |
| `--suffix <SUFFIX>` | Backup suffix, default `~` |
| `--ignore-existing` | Skip files and symlinks that already exist at the destination |
| `--existing-only` | Skip files and symlinks missing at the destination; directories still merge |
| `--size-only` | Skip data transfer for regular files whose size matches |
| `-I, --ignore-times` | Always copy regular files, even when size and mtime match |
| `--modify-window <SEC>` | Treat mtimes within `SEC` seconds as equal; default `0` |
| `--delete` | Remove destination-only entries |
| `--delete-excluded` | With `--delete`, remove excluded destination entries too |
| `--max-delete <N>` | With `--delete`, refuse before writing if deletions exceed `N` |
| `--no-delta` | Disable remote delta transfer (local copies are always whole-file) |
| `--remove-source-files` | Remove verified source files and symlinks after destination work succeeds |
| `--exclude <PATTERN>` | Exclude matching paths (repeatable, first match wins) |
| `--include <PATTERN>` | Include matching paths (repeatable, first match wins) |
| `--exclude-from <FILE>` | Read exclude patterns from `FILE`, one per line (repeatable) |
| `--include-from <FILE>` | Read include patterns from `FILE`, one per line (repeatable) |

</details>

Without time preservation, sy copies a same-size file again if its mtime
differs. sy applies a directory's scanned mtime after processing its children.
If the source directory changes during the copy, run sy again.

`SOURCE... DEST` also accepts single files and symlinks. A lone local file
source copies to `DEST` itself (renaming it) unless `DEST` is an existing
directory or ends with `/`, in which case it lands inside as
`DEST/basename`. With several sources, file and symlink sources land inside
`DEST`. A remote file source behaves the same way for PULL. For PUSH of a
file, end the remote destination with `/` to place it inside that directory;
otherwise the remote path is the destination file name.

Several local directory sources form one merged source tree: trailing-slash
sources merge at the destination root, named directories mount by basename,
and file/symlink leaves land by basename. Directories with the same name merge
their children (the last source supplies directory metadata); conflicts
between non-directory entries fail instead of overwriting. `--delete` and
backups evaluate the union, not each source separately. Local source,
destination, and backup-directory overlaps are refused before writing.

### Filters and ignore files

See [example ignore files](templates/README.md) for Rust, Node.js and Python.

`--include` and `--exclude` are evaluated in command-line order, including
patterns expanded by `--include-from` and `--exclude-from` at the position of
their flags. The first match decides; files support `#` comments, blank lines,
and a leading `!` to negate the default for that file. Patterns support `*`
and `?` within a path component, `**` across components, a trailing `/` for
directories only, and anchoring with a leading `/` or any `/` inside the
pattern. Patterns without a slash match the final component.

A root `.syignore` file in a directory source supplies additional rules after
CLI rules, using the same pattern syntax and `!` negation. It is read with
`O_NOFOLLOW`, must be a regular UTF-8 file under 1 MiB, and applies to that
source's subtree (`.syignore` files in subdirectories are not loaded). For
named directory sources its rules are scoped to that mount. Excluded source
directories are not descended; excluded destination entries are protected
from `--delete` unless `--delete-excluded` is given. `.syignore` does not
filter explicitly named single-file operands. The `.syignore` file itself is
copied like any other entry unless a rule excludes it.

### Comparison and metadata

Regular files are skipped when size and mtime match (within
`--modify-window`). When the quick check says unchanged but requested metadata
differs, sy normally updates the metadata in place. If the destination file
has other hardlinks, sy stages a private copy of its existing bytes so the
metadata change cannot affect those other names. `--size-only` skips data
transfer based on size while still applying requested metadata; `-I` forces
regular-file copies;
`-u` keeps a newer destination; `--ignore-existing` and `--existing-only`
limit which entries are written.

Files are written to a hidden staging name in the destination directory and
published with one rename. Source identity, size, and mtime are rechecked at
the end of the read. Before backup, metadata updates, deletion or publication,
sy rechecks the destination identity and type. For files and symlinks it
also checks size and mtime. A detected change stops the run. These checks
do not lock out concurrent writers or detect every edit.

Without `-p`, new files and directories receive the source mode masked by the
local umask, while existing destination file modes are retained on update.
With `-p`, source modes are applied exactly. Newly created directories stay
writable while their children are populated and receive final modes postorder;
archive sync can temporarily grant owner access to existing read-only or
mode-000 directories. If a child fails, sy attempts to restore those working
directories to their original modes, children first. It reports a cleanup
failure alongside the transfer error. This does not roll back published files.
Metadata failures fail the run.

Symlinks are copied as symlinks without following them; a destination symlink
leaf is never followed. Type mismatches are refused: a regular file will not
replace a directory or symlink, a directory will not replace a non-directory,
and a symlink will not replace a directory or special file. Selected special
files (FIFOs, devices, sockets) fail the run when reached.

`-H` recreates hardlink groups and repairs missing links even when file
content is unchanged. Entries skipped by `-u` or `--ignore-existing` stay
untouched and never supply the contents of other group members. `-X` syncs
the exact non-ACL xattr set (adding, updating, and removing extra attributes);
`-A` syncs the Linux POSIX ACL xattrs and does nothing on other stores.

`--remove-source-files` waits for destination work to succeed, then checks
each transferred file or symlink before unlinking it. sy rechecks identity,
type, size and mtime against the source scan and the destination observed
after publication. It rereads both files or link targets and compares
their BLAKE3 digests. Skipped entries and directories
stay. A failed check stops removal without undoing earlier unlinks. Keep both
trees quiescent: these checks and the unlink are not one atomic operation.

### Mirror deletion and backups

`--delete` waits for the whole copy pass to succeed before removing
destination-only entries, children first. sy rechecks each entry's identity
before removal and finalizes affected directories afterward. A failure during
deletion or finalization does not roll back previous changes.

Wide directories may need temporary space on either host. The local walker
sorts large listings in runs and merges them in raw filename order. Remote
sources stream wide listings in chunks of up to 1,024 entries. The 64 MiB
frame limit applies to each chunk, not to the directory as a whole.

Large plans also need temporary space on the destination host. sy buffers up to
1 MiB each for deletions, directory finalization and source removal, then
spills to anonymous files in the system temporary directory (`TMPDIR`).
Individual metadata records can exceed that buffer. sy checks all spilled
plans before starting deletion and checks each page again when reading it.

Filters protect matching destination entries unless
`--delete-excluded` is set; with `--delete-excluded`, destination entries whose
source counterparts are excluded are also deleted. `--max-delete N` counts the
deletable entries for the whole tree before creating the destination or any
destination write and refuses the run when the count exceeds `N`; there is no
default limit.

Backups use `rename`: regular files replaced by a regular file, symlinks
replaced by a symlink, hardlink replacements, and non-directory entries removed
by `--delete` move to `name<suffix>` or to `--backup-dir` (preserving the
destination-relative path) instead of being unlinked. Existing backup targets
are overwritten, and the backup destination must be on the same filesystem.
Directories removed by `--delete` are not backed up themselves (their files
are). Numbered backups are not implemented. A failed backup removes its
staged file.

### Delta transfer and compression

Local copies skip delta processing. Changed remote files from 1 MiB through
256 MiB use delta transfer when the destination is a non-empty regular file
no larger than 256 MiB. The receiver sends block signatures. The sender scans a
bounded window and streams copy instructions and literal bytes. The receiver
checks the reconstructed size and BLAKE3 digest before publication.
`--no-delta` forces whole-file remote copies and can be faster on fast links
when the files share little data. Whole-file remote
streams are verified end to end with BLAKE3 and source identity/size/mtime
checks. Both paths hash the bytes as they arrive or are reconstructed.
They do not reread the staged file to verify what the filesystem stored.
`--remove-source-files` separately rereads the published destination before
removing a source.

A full 64 KiB chunk of zeros can be sent as a marker and left unwritten in
the new file. The logical size and contents are unchanged. This can save
space on sparse files, but sy does not preserve the exact layout of holes
and allocated blocks. It still reads the source bytes.

`-z` applies zstd compression to streamed whole-file chunks on PUSH and PULL.
Delta streams do not use zstd.

### Remote sync

Remote operands use `[user@]host:path`. The client runs
`ssh -T [-l user] -- host sy __serve`, so `~/.ssh/config` aliases and options
work. `__serve` is an internal agent entry point; stdout carries a framed
postcard wire protocol (private version 9) and stderr is inherited. Both
sides must run the same revision. A nonzero SSH exit fails the run even if the
files have already been published. There are no timeout, bandwidth limit, port,
or extra-SSH-argument flags; use an SSH config alias for connection settings.

PUSH runs the destination engine on the remote agent; PULL runs it locally
against the remote source. For directory contents, the source sends root
metadata and ignore rules immediately after negotiation. On unfiltered walks
without a deletion-count precheck, it sends up to 1,024 directory listings
per request. A streamed listing ends the reply, as does a listing that
brings the reply to 1 MiB.

Both directions batch files smaller than 1 MiB, up to 4,096 files and
4 MiB of payload per request. A request can span new or existing sibling
directories that contain only regular files. Unchanged files and policy
skips need no payload. Each requested file is verified and published
separately. A later failure leaves earlier published files in place.

Both directions support filters and source
`.syignore`, deletion, `--max-delete`, destination backups, `-H`, `-X`, `-A`,
`-z`, source removal, delta updates, and single files or named directories
without a trailing slash. The agent validates wire-supplied names and relative
paths against its configured root and refuses path escapes, bounds frame and
decompressed chunk sizes, and verifies stream/delta digests.

## Moving from 0.6.x

Update both SSH endpoints together. Check scripts against `sy --help` and
preview mirrors with `sy -an --delete SOURCE/ DEST` before applying them.
Archive mode means `-pt`; add `-H`, `-X` or `-A` separately if needed.

The rewrite omits these 0.6.x features:

- profiles/config files, nested `.syignore` files, `--filter`,
  `--exclude-template`, `--gitignore`, and `--exclude-vcs`
- `-L`/`--copy-links`, `-j`/`--parallel`, COW cloning (`clonefileat`,
  `FICLONE`), numbered backups, directory backups, and directory type exchange
- `--checksum`, `--min-size`/`--max-size`, `--verify`, `--json`,
  `--itemize-changes`, `--stats`/`--perf`, `--bwlimit`,
  `--timeout`/`--contimeout`, `--no-perms`/`--no-times`/`--no-links`, and
  Windows support

Ordinary sync does not preflight the whole tree, detect remote overlap or
roll back changes. A late error leaves earlier published work in place.
The first SIGINT or SIGTERM requests a stop at an entry or chunk boundary
and cleanup of staged files. Abrupt termination (e.g. SIGKILL) can leave
`.sy-stage-*` files behind.

## Benchmarks

On a Linux desktop, six interleaved
release runs per tool gave median wall times of 81.8 ms for sy vs 128.6 ms
for rsync on 2,800 nested edits, and 11.2 vs 56.8 ms on the unchanged tree.
With 20,000 matching names and one deletion under `--max-delete=1`, sy took
24.9 ms vs 79.2 ms for rsync.

See [results and trade-offs](docs/clean-slate.md#benchmarks) and
[how to reproduce them](CONTRIBUTING.md#benchmarks). Remote pipe timings
measure local processes, not live SSH.

## Documentation

- [Architecture](docs/architecture.md): current contract and release gates
- [Implementation notes](docs/clean-slate.md): scope, limits and measurements
- [Original proposal](docs/bulk-execution.md): historical design rationale
- [CONTRIBUTING.md](CONTRIBUTING.md): build and verification commands
- [CHANGELOG.md](CHANGELOG.md): release history and unreleased changes

## License

[MIT](LICENSE)
