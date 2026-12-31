# Native Windows support

Plan only. The first target is `x86_64-pc-windows-msvc` on local NTFS,
without WSL or a POSIX runtime. A Windows user should be able to copy a tree,
repeat the command without retransferring unchanged files, and push or pull
against Linux and macOS over OpenSSH. Keep one sync policy for all three paths.

## First milestone: prove safe replacement on NTFS

Start with one regular file in a nested directory. Don't port the entire
engine to find out whether its assumptions hold. Build a small native test
harness that can run independently of the Unix-only crate on a Windows runner.
Verify the fixture is NTFS. Run as a normal user and use a second process to
hold files open or change entries at explicit checkpoints, not timed sleeps.

| Exercise | Required observation |
| --- | --- |
| Open a root and descend one component at a time. Substitute a junction to a separate fixture before descent and again before publication. | Never follow the junction. Check the outside tree, not just the returned error. Record what happens to an already-open parent. |
| Stage a sibling, write it, close or flush as required, then publish over an existing file. | On success the new bytes are complete. On cancellation before publication or a denied replacement, the old file survives. No delete-then-rename fallback. |
| Hold the destination open with and without delete sharing. | Record which replacements succeed, which fail, and whether staging files remain after handled failures. |
| Replace the observed file with another of equal size and time, or edit it in place with a changed timestamp, before revalidation. | Detect the stale observation and refuse replacement or deferred deletion. Verify the replacement survives. |

Record the APIs, access rights, sharing modes, identity representation and
remaining race windows. Compare against `DestinationStamp`, `verify_destination`
and the replacement tests in `src/engine.rs`. Revalidation is not an atomic
compare-and-swap. Preserve the [existing failure model](../README.md#if-a-sync-fails):
no tree transaction, snapshot or crash-durability guarantee.

**Gate:** demonstrate these outcomes on native Windows before broad extraction.
If a guarantee needs a narrower scope, document it and decide whether to refuse
that operation. Keep the cases as backend tests, not a second copy engine.

## Integration milestones

1. **Isolate filesystem operations on Unix.** Move directory handles, listing,
   no-follow opens, identity, staging, publication and removal behind concrete
   platform modules. Keep `SourceAccess` for local versus remote reads, not OS
   dispatch. Keep planning, backup ordering and deferred work in the engine.
   Extend `src/engine/filesystem.rs` and `listing.rs` for volume and directory
   behavior rather than assuming one case rule per OS. Gate on Linux and macOS
   black-box tests and repeat the [benchmarks](../CONTRIBUTING.md#benchmarks)
   with equivalent work, especially unchanged and many-small-file runs.
2. **Ship a testable local slice.** Connect the NTFS operations to the shared
   engine. Port cancellation, temporary storage and operand parsing (`C:\src`
   is local; `host:C:/src` is remote). Exercise both trailing separators,
   regular files, directories, timestamps, quick checks, checksums, filters,
   dry runs and interruption in native Windows CI. Check that a second run
   skips unchanged data at NTFS timestamp precision.
3. **Prove interoperability.** Revise the private protocol in `src/wire.rs`.
   Interpret the remote root on its host. Encode relative paths as validated
   components with a defined wire sort order independent of destination lookup.
   Preserve arbitrary Unix names between Unix peers. Reject unrepresentable
   names, reserved names, stream syntax and destination aliases before mutating
   the affected siblings. Test real `__serve` pipes and OpenSSH with Windows as
   client and server, push and pull, including shifted-file delta transfers,
   filters, single-file renames, disconnects and incompatible versions.
4. **Enable destructive operations separately.** Verify backup collisions,
   locked and read-only files, deferred deletion, `--max-delete` refusal before
   writes and failure suppression of deletes. Keep `--remove-source-files`
   disabled until both endpoints pass the existing reread and identity checks.
   Compare final trees and untouched outside fixtures, not just exit codes.

## Release boundary

Before advertising experimental support, run the portable portion of
`tests/clean_slate_sync.rs` on all three platforms, keep platform-specific cases
visible, and smoke-test the packaged Windows binary. Document supported flags,
filesystems and failure behavior in help and the README.

Resolve `-a` versus explicit `-p` before enabling archive mode: modification
times must work without claiming Unix mode preservation. Define how to detect
and handle named streams on both source and replaced destination before allowing
potentially lossy copies. Refuse unsupported reparse points rather than following
or deleting them. Defer link creation, NTFS ACL and stream replication, VSS,
SMB, other Windows filesystems and ARM64 until separately verified.
