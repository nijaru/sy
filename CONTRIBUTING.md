# Contributing to sy

Start with the [usage examples](README.md). The destination runs the same
sync engine (`src/engine.rs`) for local copies, pushes and pulls. Keep file
selection and safety checks there; `src/wire.rs` handles the SSH transport.

## Build

Use stable Rust and the edition declared in `Cargo.toml` (2021). Linux and
macOS are the supported development platforms.

```sh
cargo build --locked
cargo run --locked -- /source /destination --dry-run
```

POSIX ACL preservation (`-A`) uses the Linux `system.posix_acl_access` and
`system.posix_acl_default` xattrs, so there is no optional `acl` feature or
`libacl` dependency. On platforms without those xattrs the feature reads and
writes nothing.

## Verification

Run the checks before committing:

```sh
cargo fmt --check
cargo clippy --offline --locked --all-targets -- -D warnings
cargo clippy --offline --locked --all-targets --all-features -- -D warnings
cargo test --offline --locked
```

[CI](.github/workflows/ci.yml) checks formatting and Clippy only. Run tests
locally; the manual [release workflow](.github/workflows/release.yml) also
checks Linux and macOS builds. Test filesystem behavior on both; a macOS run does not
prove Linux semantics. Use a native disk filesystem (for example `/var/tmp`)
rather than a temp directory that hides rename or sync behavior.

Run `python3 scripts/check_mirror.py --rsync --cases 32` after building the
debug binary. Replay a failure with `--seed N --cases 1`. Each seed checks
local, PUSH and PULL against a generated tree model. `--rsync` also checks
modern rsync against that model. The shared cases force transfers and avoid
file-type conflicts because sy can refuse replacements that rsync accepts.
Set `SY_REQUIRE_ACL=1` on Linux to fail rather than skip unavailable ACL tests.

Run deeper checks locally as needed with nightly, Miri and `cargo-fuzz`:

```sh
cargo +nightly miri test --locked --lib -- validate_rel_rejects_escapes wire_entry_names wire_single_file_names pre_epoch_versions
cargo +nightly fuzz run mirror -- -max_len=8 -max_total_time=180
```

The fuzz target checks selected file contents and source removal across
backup suffix collisions. Replay with `cargo +nightly fuzz run mirror <artifact>`.

For CLI/help changes, install the `usage-cli` version used for releases
(6.12.0) and regenerate the man page:

```sh
cargo run --locked --example man-gen
git diff --exit-code man/sy.1
```

## macOS filesystem check

After `cargo build --locked`, run
`python3 scripts/check_macos_removable.py --sy-binary target/debug/sy`.
It attaches disposable APFS, HFS+, exFAT and FAT32 images with `hdiutil` and runs
local, PUSH and PULL copies through the same binary. No external drive or
SSH server is needed. The checks use unaligned timestamps and verify the
next representable timestamp, xattrs, case-only renames and mirror backups.
A case-sensitive HFS+ image supplies colliding names. Large xattrs force
listings to spill without creating tens of thousands of files.

## Linux resource check

Run the release binary on a native disk filesystem with cgroup v2, a systemd
user manager, Bash and GNU coreutils. Check each unpacked release
candidate for the host architecture. To build locally, use the matching Rust
target (`x86_64-unknown-linux-gnu` for the GNU build) and `musl-gcc` for the
static builds. The check itself needs no sudo or network access.

```sh
target="$(uname -m)-unknown-linux-musl"
cargo build --release --locked --bin sy --target "$target"
TMPDIR=/var/tmp python3 scripts/check_resources.py --sy-binary "target/$target/release/sy"
```

The local case combines 70,000 matching files, 132 nested directories and
three prechecked deletions under 32 MiB and 32 descriptors. A second local
case forces all three deferred queues to spill across 6,000 directories
under the same limits. PUSH and PULL each share 32 MiB across the client,
agent and counting pipe. The delta cases allow 64 descriptors per process;
the 33,000-entry sparse update and deletion cases allow 32.
The check compares manifests and summaries and requires source traffic for
eight edited files to stay below the size of one whole file. Cgroup peaks
include file cache, not just process RSS.

To test actual disk exhaustion during staging and deferred-plan writes, run
`TMPDIR=/var/tmp python3 scripts/check_enospc.py --sy-binary target/release/sy`
on Linux with unprivileged user namespaces enabled. It mounts a 768 KiB
tmpfs in a private mount namespace. Do not run it with sudo.

## Benchmarks

Use an idle host and record the filesystem, tool versions and flags.
The local script runs the four [README cases](README.md#local-performance)
by default. It alternates sy and rsync and verifies each copy outside timing.
To time an installed release instead of a local build, prefix the
`BENCH_ROOT` command with `BENCH_BINARY="$(command -v sy)"`.

```sh
cargo build --locked --release
work=$(mktemp -d /var/tmp/sy-bench.XXXXXXXX) || exit 1
findmnt -T "$work"
BENCH_ROOT="$work/local" python3 scripts/clean-slate-bench.py
TMPDIR="$work" python3 scripts/benchmark_pipe.py --iterations 4 --delay-ms 0 2 --output "$work/pipe.json"
```

Check the fixture filesystem before timing. The local script deletes and
recreates `BENCH_ROOT`, so give it a disposable subdirectory. Save the
results before removing the scratch tree. For a different release artifact,
set `BENCH_BINARY` for the local script and pass the same path to the pipe
runner with `--sy-binary`.

The pipe runner launches `sy __serve` and `rsync --server` through an SSH
stand-in. Its delay applies only to peer output. Report these results
separately from live SSH. Add `--bytes-per-second 8388608` for an 8 MiB/s cap
in each direction and per-direction byte counts. The `push-holes` and
`pull-holes` cases record allocated bytes for a file with holes;
`flat-sparse` edits a subset of ordinary files.

## Changes

Add black-box tests in `tests/clean_slate_sync.rs` for observable behavior,
including partial-progress and failure cases when they define the contract.
Check that failed copies prevent mirror deletion, failed destination work
prevents source removal, and earlier publications survive later errors.
Exercise transport changes through real `sy __serve` pipes in both directions,
including peer loss. Update CLI help and user examples when behavior changes.
Use `type(scope): imperative description` for commit subjects.
