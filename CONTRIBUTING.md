# Contributing to sy

[README.md](README.md) describes current behavior. Read the
[architecture](docs/architecture.md) for the replacement contract and
release gates, and [execution design](docs/bulk-execution.md) for the
migration and current v5 paths. Keep existing behavior covered until its
replacement is explicitly tested and shipped.

## Build

Use stable Rust and the edition declared in `Cargo.toml`.

```sh
cargo build
cargo run -- /source /destination --dry-run
cargo build --features acl
```

The optional ACL feature needs system libraries on Linux: `libacl1-dev` on
Debian/Ubuntu, `libacl-devel` on Fedora, or `acl` on Arch. Static musl
artifacts omit ACL support. Linux all-feature tests also need `setfacl` (the
`acl` package). Object-store features are not implemented.

## Verification

Run the affected regression tests and repository gates:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked
cargo test --locked --all-features
cargo deny check
```

[CI](.github/workflows/ci.yml) owns the platform matrix, security checks, and
static-musl verification. Test filesystem behavior on Linux and macOS; a
cross-compile is not a semantic test. Run Linux filesystem tests unprivileged
with `TMPDIR` on a native filesystem (for example `/var/tmp` on Btrfs/ext4/XFS
when `/tmp` is `tmpfs`).

For CLI/help changes, install the matching `usage-cli` version from CI, then:

```sh
cargo run --locked --example man-gen
git diff --exit-code man/sy.1
```

Use `cargo bench` for microbenchmarks. Release comparisons also need real CLI
and SSH workloads, verified output, and recorded CPU/memory/I/O conditions.
A microbenchmark alone does not establish that sy is faster than rsync.

### Linux resource check

On a Linux host with cgroup v2, a running systemd user manager (systemd 254 or
later), Python 3.9+, and disk-backed scratch space, run this opt-in gate as an
ordinary user before release:

```sh
cargo build --locked --release --bin sy
TMPDIR=/var/tmp python3 scripts/check_resources.py --sy-binary target/release/sy
```

It checks a local sync with two wide trees and nested copies under a
32-descriptor limit, then changed blocks over real peer process pipes with
shared memory and task caps. It
verifies the applied limits, copied files, and absence of OOM kills. It
does not require OpenSSH or establish a minimum RAM requirement.

### Linux FUSE retirement check

On an owned scratch directory on a permission-enforcing FUSE filesystem (for
example a disposable NTFS-3G image mounted with `permissions`), run:

```sh
SY_TEST_FUSE_ROOT=/path/to/scratch cargo test --locked --test local_fuse_retirement -- --ignored
```

This exercises the real CLI for linked-file replacement and deletion, source
removal and refusal when a surviving destination link is outside the sync root.
It creates its own temporary subdirectory and does not mount or remount anything.

### macOS removable-filesystem check

On macOS with Python 3 and `hdiutil`, exercise FAT and exFAT destination
refusal before release:

```sh
cargo build --locked --release --bin sy
python3 scripts/check_macos_removable.py --sy-binary target/release/sy
```

This creates disposable disk images and checks preview and apply through local
copy and process-pipe PUSH/PULL, including a missing root and external backup.
It also checks that the same volumes can still be used as sources. It does not
use OpenSSH or touch a mounted user drive.

## Changes

Add observable-contract tests for behavior changes. Keep old destinations intact
on failed regular-file preparation and test cancellation/peer failure through
the real entry point where helpers miss lifecycle behavior. Update usage docs
when delivered behavior changes. Use `type(scope): description` commit subjects.
