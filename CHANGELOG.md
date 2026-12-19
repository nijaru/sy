# Changelog

> [!NOTE]
> Entries through `0.6.1` describe the old engine. See the
> [migration notes](README.md#moving-from-06x) before trying the rewrite.

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.7.2] — 2026-12-19

### Fixed

- Refuse backups that would overwrite a selected source name. Previously,
  `--delete -b` could copy `foo~` and then silently replace it with the
  destination's old `foo`. Use a separate backup directory for such trees.
- Report an error instead of counting a deletion when the backup name and
  the original are hard links to the same file.

## [0.7.1] — 2026-12-18

### Fixed

- Avoid repeated copies on exFAT, FAT32 and HFS+ when the destination
  truncates timestamps. Skip ineffective permission repairs on macOS FAT volumes.
- Preserve symlink xattrs on macOS and leave macOS-managed AppleDouble files
  alone during FAT and exFAT mirrors.
- Handle case-only renames even in directories too large to sort in memory.
  Match equivalent Unicode spellings on APFS and HFS+ without counting a deletion.
- Refuse copies that would overwrite a literal `._` file or a managed AppleDouble
  sidecar on macOS FAT volumes, even without `-X`.
- Restore read-only modes when the destination rejects an extended attribute.
- Honor trailing slashes on local paths containing non-UTF-8 bytes.

## [0.7.0] — 2026-12-16

### Changed

- **Breaking:** the new CLI and SSH protocol are incompatible with 0.6.x.
  Use the same revision on both hosts. Pass `-t` to preserve modification
  times or `-a` for times and permissions.
- Ordinary copies now process one directory at a time. A late error can
  leave earlier changes in place. With `--delete --max-delete N`, sy still
  checks the limit before writing.
- With `-t`, sy applies the directory timestamp observed during the scan
  after processing its children. Changes during a run may need another sync.

### Performance and distribution

- Local copies, SSH pushes and SSH pulls now share one destination-side
  engine. Wide listings and deferred work can spill to temporary storage.
- Remote copies batch small files and can reuse blocks from an existing file.
  Full zero chunks take less space on disk and over the wire.
- Release binaries cover Linux x86-64 (GNU and static musl), Linux ARM64
  (static musl) and Apple silicon macOS.

## [0.6.1]

### Performance

- Reuse destination directory profiles from discovery and batch checks for
  predicted-absent parents on an empty destination. Older v5.0 peers still
  work; both peers need the new capabilities to use these paths.
- Skip journal and directory metadata work on unchanged pushes when no
  requested preservation or later work needs it.
- Look farther ahead for independent directory branches during creation and
  finalization without increasing active workers or the retained path budget.
  Replay spilled directory metadata in blocks instead of seeking for each record.
- Reuse native staging and publication checks on regular pushes without
  relaxing destination custody.
- Buffer small agent namespace catalogues within the existing spill limits.
  Reuse the root write check when an empty target's child directories are
  proved absent. On Linux 7.0 and later, query FUSE mount options by descriptor
  when possible instead of repeatedly reading the mount table.
- Let the agent create directories under independent, already-observed parents
  concurrently. Reuse the original held parent for the last pre-commit absence
  check on file creates; native publication still revalidates the full binding.
- On compatible SSH peers, fold a final bounded parent write check into the
  namespace seal to save a round trip. Explicit idle deadlines keep the
  requests separate.
- Carry up to 2,048 original directory profiles in the destination scan on
  compatible SSH peers. Wider trees can skip the extra parent lookup requests
  without skipping namespace seal checks.
- Widen automatic scheduling for large fresh PUSHes over delayed connections
  when both processes have headroom. Explicit parallel limits and constrained
  agents still use their existing budgets.
- Reuse absent-parent batches for compatible uniform destination trees such as
  Btrfs. This replaces repeated parent registration and write checks without
  changing the native seal or the fallback for older peers and idle deadlines.
- On Linux, combine inode and mount checks for static directory profiles and
  retained directory pins. A validated fixed-mode FUSE mount reply supplies
  both the mount ID and options; sealed ancestry checks can use path-only
  descriptors for observation. Replay sealed paths without duplicating their
  component names or hashing the same parent twice.
- Read ahead by up to 8 KiB once file traffic starts on short-turn tree PUSH
  sessions. Discovery, slower sessions, and sessions with explicit idle
  deadlines keep the existing read pattern. No wire change.
- Overlap source discovery with destination setup and scanning on tree pushes
  when the client has resource headroom. Both scans still finish before entry
  comparison, and the native namespace seal still precedes writes. No wire change.
- Limit concurrent native commits for small new files on short-turn Linux
  PUSHes to fixed-mode NTFS-3G. File transfer credit and publication checks
  are unchanged.
- Reduce mkdir round trips on delayed fresh PUSHes of deep trees with
  compatible peers. The receiver runs short parent-to-child chains with the
  same native checks for every directory. Timestamp-only finalization on
  these pushes also groups short child-to-parent chains. On delayed
  automatic pushes the file window also widens from 128 to 256 concurrent
  files with negotiated peers, retiring a file only after both completion
  frames arrive. Older peers keep individual requests.
- Capture each SOURCE file with one rooted walk instead of repeated
  binding, metadata, and open walks, and fuse the read-window begin and
  finish verifications into single walks each, reducing component opens
  on deep trees. The same identity, size, binding, and descriptor checks
  run inside those walks.

### Fixed

- Return the actual remote staging refusal in stderr and JSON output, with
  a dry-run example. Permissionless staging still requires the explicit
  exclusivity assertion and compatible preservation options.
- Report an exact APFS name that appeared after discovery as a destination
  change, while still refusing the copy before applying that plan.
- On Linux FUSE, give a deferred private hardlink a bounded time to retire
  before reporting committed cleanup failure. sy never removes FUSE's hidden
  name or any other unexpected entry.

## [0.6.0]

### Added

- Match case and Unicode normalization on APFS destinations in local sync and
  SSH push/pull. For otherwise unchanged single-link files under exactly named
  parents, `sy` renames in place without transferring file data or charging the
  delete limit. SSH push requires an agent with spelling support.

### Changed

- **Breaking:** SSH requires private wire v5.0 on both peers. Startup takes
  one round trip and rejects older peers before remote operand access.

- **Breaking:** Mirror deletion requires `--delete`. Use `--dirs` for
  nonrecursive directory copies. `--max-delete=0` forbids deletion and
  `--max-delete=unlimited` removes the ceiling.
- **Breaking:** `--backup` is operand-free. Select simple or numbered
  backups with `--backup-mode`.
- Added `--modify-window` for size-and-mtime comparisons and
  `--no-perms`, `--no-times`, and `--no-links` to override archive
  defaults. `--no-links` also overrides `-L` on pulls.
- Added `--assume-exclusive-destination` for compatible mounted local and
  SSH push and pull destinations. FAT32, exFAT, fixed-mode NTFS-3G, NFS, and SMB are
  qualified during preview and apply. Mount-specific filename, file-size,
  timestamp, staging, and preservation limits apply.

### Fixed

- Protect differently spelled APFS destination names when source scanning
  prunes an ignored directory. If SSH push loses confirmation of an APFS
  rename, report that the rename may have committed and stop before deletion.
- Protect pruned source names and retained filesystem staging artifacts
  during mirror planning. Check directory exchange and file-size limits
  before selected writes. Files skipped by comparison rules do not trigger
  write-representability checks.
- Verify the mount identity of cached Linux directory bindings. Retain old
  metadata during timestamp-only inode replacement, and reconcile ambiguous
  NFS rename replay against the held stage before allowing cleanup.
- Apply explicit filters before inspecting excluded special files in local
  verification. Tightened filter handling and ordered shutdown on interrupt.
- Propagate NDJSON output errors and retain graceful handling of closed pipes.
- Apply client exclusions to special files reported by SSH pull. Preserve
  excluded slots during mirror deletion and reject selected specials in preflight.
- Hardened frame validation and request routing. Restored the Windows compile gate.

- Report the observed owner and mode when a destination cannot create a
  private staging directory, rather than reporting a changed inode. The copy
  still refuses to stage data on mounts that cannot enforce private access.
- Refuse macOS sync destinations that cannot set file permissions, including
  the tested FAT and exFAT drivers. A staged-file identity change is no longer
  reported as a change to the target.
- Release staging data handles before retiring private hardlinks on Linux.
  This fixes spurious finalization failures when a FUSE driver defers unlink
  until the handle closes.
- Verify retirement of already-linked files through a surviving hardlink on
  Linux FUSE. Close source data handles before `--remove-source-files` unlinks
  the input, and report known unlinks accurately if final verification fails.
- Clean up aborted FUSE stages without waiting for an open private data handle,
  and deliver remote hardlink-group errors before the session closes.
- Accept disjoint local directory operands spelled through a symlink, including
  a trailing slash, but reject source lookups that pass through the write scope.
- Include the local release and wire version in SSH handshake failures and
  print protocol mismatches without debug dumps.
- Report failures from parallel workers without repeating the preceding chain
  for each failure. Confirmed progress and unconfirmed publications are still
  reported.
- Replace the yanked `pin-project-lite` lockfile version with 0.2.19, which
  fixes an upstream soundness bug.

### Performance

- Reduce local planning journal I/O, improve fresh-copy reflink fallback,
  reduce pathname allocation in native calls, and reuse qualified directory
  descriptors with bounded parallel preparation and finalization.
- Batch up to 512 rolling signatures per frame with 20 bytes per record.
  A session-wide upload window lets delta pulls send signatures with the
  fetch request. Separate limits bound inbound frames and basis indexes.
- Reduce SSH scratch I/O and combine delta matches.

## [0.5.0]

### Added

- Single sync engine across local sync, SSH push, and SSH pull with root-confined staged atomic commits and BLAKE3 verification
- Guarded copy-on-write cloning and patching: APFS `clonefileat` (≥64 KiB) on macOS and `FICLONE` fresh clones + reflink patching on Linux Btrfs/XFS
- Private multiplexed v4.3 SSH protocol (`sy __serve`) with capability negotiation, pipelined small-file transfers, and a 16 MiB client buffer budget
- Whole-group hardlink (`-H`) topology and metadata preservation for local sync, SSH push, and SSH pull
- Remote-to-local pull support for `--delete`, `--max-delete`, and source-ignore protection
- Upfront refusal of overlapping local `SOURCE`, `DESTINATION`, and `--backup-dir` paths (including dry runs)
- Bounded `--verify=only` audit output, `--json` `planning` progress events, lossless non-UTF-8 JSON path encoding, and formatted `--perf` output
- Generated man page (`man/sy.1`) and shell completions via `usage-rs`

### Changed

- **Breaking**: One-shot synchronization only; removed bidirectional sync, watch mode, and command hooks
- **Breaking**: SSH sync requires matching v4.3 `sy` binaries on both peers
- Permission preservation protects directory access before publishing children, including on failure or cancellation
- **Breaking**: Requests for metadata that either endpoint cannot preserve fail instead of being silently skipped. Windows builds refuse synchronization.
- **Breaking**: `--remove-source-files` is restricted to local and SSH push transfers and unlinks sources only after verified commit and preservation
- Local deletion backups copy into staging before unlinking instead of renaming

### Performance

- Parallel local directory-batched transfers and bounded parallel stat prefetching during scans
- Faster ASCII path normalization and collision checks
- Coalesced SSH frame writes, single-round-trip small-file transfers, and a wider automatic SSH pipeline. Explicit parallel limits are not widened.
- Both the CLI and SSH agent automatically reduce concurrent work and transport buffering under tight Linux cgroup v2 or Unix descriptor limits. A constrained agent narrows the client's window too. Nested copies avoid pinning ancestor chains in constrained processes.
- SSH delta transfers combine contiguous matches into fewer copy frames. With `--bwlimit` at or below 4 MiB/s, existing files as small as 4 MiB can use delta.

### Fixed

- An unreadable or malformed `.syignore` stops the run before any changes. Explicit CLI excludes and parallelism take precedence over configured values.
- Selected-file sync never schedules mirror deletion, including when an SSH push filters a source copied under a different name.
- Refuse backups whose output would overwrite a source-backed destination or replace a nonempty directory, including in dry runs.
- Ctrl-C stops and joins discovery, including scans of an external backup directory.
- Preserve the copied operand directory's mode and mtime, without following a destination symlink at its derived basename. New roots stay private while copying with `-p` or `-a`.
- Refuse source-file removal with link following in directory copies.
- Make verification respect source depth and ignore scope without using the destination's ignore rules.
- Bound the SSH application handshake with `--timeout`. During transfers,
  distinguish transport stalls from deliberate `--bwlimit` waits.
- SSH cancellation covers handshake through connector exit, with time for a
  cooperating peer to discard uncommitted stages before forced termination.
- `--bwlimit` shares one sustained byte budget across concurrent copies in local sync, SSH push, and SSH pull. Zero is rejected before sync starts.
- Runtime `--verify=after` summary reports `(BLAKE3)` instead of `(xxHash3)`, `--verify=only` no longer prints a duplicate header, and `Mode:` / verification `Duration:` print human-readable values
- `--backup=none` no longer enables backups, invalid `--backup` modes are rejected, and `--backup-dir` implies simple backups
- `--exclude-template` fails loudly when a requested template cannot be loaded instead of silently copying without it
- `--json --stats` emits valid NDJSON without appending human summary text to stdout
- `--dry-run --diff` and `--dry-run -i` use the mapped destination names, identify the effective destination root, and describe planned copied-root metadata preservation. `--diff` does not require `-v`.
- Read-only SSH push previews compare destination checksums correctly, and all three directions report planned hardlink topology repairs.
- SSH pulls preserve the destination write error when data was already in flight at cancellation. A missing SSH push publication acknowledgement is reported as unconfirmed, not as a completed update.
- Remote-to-remote SSH arguments, `-j 0`, and `--verify=only --remove-source-files` are rejected with clear errors
- `config.toml` `[defaults]` and profile `min_size` / `max_size` / `~` home paths are applied as documented
- A single-file copy to `dir/` keeps its basename in local sync, SSH push, and SSH pull. A directory operand never replaces a dangling or cyclic symlink.
- On Unix, a final backslash stays part of the filename rather than being treated as a separator.
- Root-anchored filter patterns (`/foo`, `/*.log`, `/build/`) match relative to the transfer root
- `--verify=only` applies filters, size limits, and `--links=skip` symmetrically to destination entries and prints `✗ Verification failed` when differences are found
- Bracketed IPv6 SSH targets (`[::1]:/path`, `user@[::1]:/path`) parse cleanly
- Diagnostic `tracing` logs write to stderr so stdout remains clean for piping and `--json`

### Removed

- Bidirectional sync (`--bisync`), watch mode (`--watch`), and pre/post command hooks
- Legacy unconfining direct-path transfer code paths

## [0.4.1] - 2026-06-30

### Changed

- All production `.unwrap()` calls converted to `.expect()` with descriptive messages (79 sites)

### Fixed

- Perf regression test thresholds relaxed for slower machines
- Resume state tests use process-scoped temp dir via `SY_CACHE_DIR` to avoid parallel test races

### Added

- 13 new proptest/fuzz tests: delta round-trip, protocol decoder fuzzing, filter property tests, checksum round-trip

## [0.4.0] - 2026-06-23

### Highlights

- **New architecture**: SyncSession + TaskExecutor replace monolithic SyncEngine
- **1.25-11.5x faster** than rsync across all scenarios
- **SSH competitive**: 10% faster than rsync for incremental sync
- **Critical SSH fixes**: --exclude/--include/--filter and --dry-run now work correctly
- **Data safety audit**: all destination writes use atomic temp+rename
- **APFS sparse file fix**: SEEK_DATA/SEEK_HOLE returning wrong results caused silent data loss
- **Library API curated**: 24 pub modules reduced to 8 stable + 4 doc-hidden + 14 private

### Added

- Full rsync-compatible CLI: --backup, --remove-source-files, --itemize-changes, --compress-level, --timeout, --bwlimit, --max-delete, --keep-dirlinks, --archive, --gitignore, --exclude-from, --include-from, and more
- SSH streaming comparison flags (--size-only, --checksum, --update) wired end-to-end
- SSH streaming --bwlimit and --verify wired end-to-end
- Streaming protocol edge case tests (25 tests)
- SSH integration tests (21 tests)
- Backup failure path tests
- Auto-generated man page from CLI definition
- Feature status table in README (stable/local-only/experimental/not-implemented)
- Runtime warnings for flags not wired in SSH mode
- Protocol backward compatibility for new trailing fields (filter_patterns, files_scanned, max_delete)
- Sparse test serialization (SPARSE_MUTEX) for APFS parallel race condition

### Fixed

- **Critical: APFS SEEK_DATA/SEEK_HOLE returning wrong results** — SEEK_DATA returns file_size instead of error for non-sparse files, SEEK_HOLE doesn't detect holes. Both caused zero bytes copied = silent data loss. Now returns Unsupported so callers fall back to block-based copy.
- **Critical: --exclude/--include/--filter silently ignored in SSH pull mode**
- **Critical: --dry-run creating files on remote in SSH mode**
- **Critical: pull-mode scan options (respect_gitignore, exclude_vcs, dirs_only) not propagated**
- **Critical: Hello protocol frame length missing comparison_flags field** (caused "Unexpected message during Initial Exchange: Done" in SSH tests)
- **ReceiveFile temp file leak on early error** (TempFileGuard)
- **SSH streaming files_scanned reported as 0** (Done message now carries scan count)
- Duplicate stats/mode/error output
- Symlink overwrite bug
- Filter ordering
- Delta sync strategy detection
- Lock file truncate(false) to preserve holder PID
- BSD flags JSON propagation
- setuid/setgid stripping in safe_received_mode()
- --retry default changed from 3 to 0 (was not wired, misleading)

### Changed

- **Breaking**: Library API surface reduced from 24 pub modules to 8 stable + 4 doc-hidden + 14 private
- **Breaking**: --retry default changed from 3 to 0
- Consolidated triplicated detect_data_regions to single implementation in sparse.rs (-161 lines)
- Removed deprecated SyncEngine::new(), migrated all callers to with_config()
- Replaced blanket #![allow(dead_code)] in server/mod.rs with targeted allows
- Test suite restructured: 16 root files consolidated to 6, 9 moved to tests/sync/
- Man page auto-generated from CLI (was outdated 0.0.22)
- .pi/, .tasks/, .mailmap removed from git tracking
- Co-authored-by tags stripped from history
- README rewritten with feature status table
- CI: Release workflow now manual dispatch only (no auto-release on tag push)
- CI: cargo test (not --all) to skip ignored SSH tests in CI

### Known Limitations

- --partial, --stream: not implemented (hidden from --help)
- Sparse file handling not in streaming protocol
- Bisync: experimental, limited conflict resolution
- S3/GCS: code complete, not tested against real infrastructure

### Removed

- --rsh flag (deferred to v0.5, too complex)
- Deprecated SyncEngine::new() (135 lines)
- Triplicated sparse detection code (-161 lines)
- 7 sparse test #[ignore]s (now pass on both macOS APFS and Linux ext4)

## [0.3.0] - 2026-06-10

### Added

- Bidirectional sync (bisync mode)
- Watch mode with file system monitoring
- SSH sync with streaming protocol
- S3 sync support
- Delta sync with change detection
- Directory cache for faster incremental sync
- Checksum database for content verification
- Resume interrupted transfers
- Post-write verification
- JSON output mode
- Performance profiling

## [0.2.0] - 2026-05-15

### Added

- Hard link preservation
- Symlink handling
- Extended attributes (xattr) preservation
- ACL preservation
- Sparse file detection
- Bandwidth limiting
- Filter patterns (exclude/include)
- Comparison modes (size-only, checksum, update)

## [0.1.2] - 2026-04-20

### Fixed

- Fix symlink overwrite bug
- Fix permission preservation

## [0.1.1] - 2026-04-10

### Fixed

- Fix trailing slash behavior
- Fix dry-run output

## [0.1.0] - 2026-04-01

### Added

- Initial release
- Basic file sync
- Dry-run mode
- Progress reporting
