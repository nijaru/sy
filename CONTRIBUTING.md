# Contributing to sy

Development on `main` targets the breaking 0.5 rewrite. Read
[the architecture](docs/architecture-0.5.md) for its scope and contracts;
[README.md](README.md) describes delivered usage.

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
cargo clippy --all-targets --all-features -- -D warnings
cargo test --locked
cargo test --locked --all-features
cargo deny check
```

[CI](.github/workflows/ci.yml) owns the platform matrix, security checks and
static-musl verification. Test filesystem behavior on Linux and macOS; a
cross-compile is not a semantic test. Run Linux filesystem tests unprivileged
with `TMPDIR` on a native filesystem, not on a container's overlayfs writable
layer. The ignored `physical_parents_protect_ancestors_not_independent_directories`
test also needs the real filesystem root visible through `..`; a bind-mounted
subdirectory is not enough.

For CLI/help changes, install the matching `usage-cli` version from CI, then:

```sh
cargo run --bin man-gen
git diff --exit-code man/sy.1
```

Use `cargo bench` for microbenchmarks. Release comparisons also need real CLI
and SSH workloads, verified output, and recorded CPU/memory/I/O conditions.
A microbenchmark alone does not establish that sy is faster than rsync.

## Changes

Add observable-contract tests for behavior changes. Keep old destinations intact
on failed regular-file preparation and test cancellation/peer failure through
the real entry point where helpers miss lifecycle behavior. Update usage docs
when delivered behavior changes. Use `type(scope): description` commit subjects.
