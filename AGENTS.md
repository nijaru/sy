# sy — fast one-way file sync

Aim to match or beat current rsync with ordinary defaults. Optimize elapsed
time within resource limits; verify equivalent work and report trade-offs.
Keep synchronization policy shared across local copies, PUSH and PULL.
Internal APIs, scheduling choices and the private wire protocol can change.

- Check user-visible behavior against `README.md`, `sy --help` and the
  black-box tests in `tests/clean_slate_sync.rs`. Historical proposals and
  benchmark results are evidence, not requirements.
- Keep the declared edition and stable toolchain. Use `rust-reference` for
  Rust work and `rust-cli` for CLI changes. Preserve the usage-rs facade and
  generated help, manpage (`examples/man-gen.rs`) and completions.
- The remote agent is the same binary's `__serve` entry point. Exercise real
  process pipes for transport changes. Prefer desktop for quieter local
  tests and benchmarks. Use another host when it better fits the workload,
  such as testing an attached drive. Follow `CONTRIBUTING.md#benchmarks`
  and verify the fixture filesystem.
- `CONTRIBUTING.md#verification` lists local checks; `.github/workflows/ci.yml`
  owns CI coverage. Test semantics on Linux and macOS. Run relevant unsafe
  and path code under Miri where practical. Do not respond to issue #26 unless asked.
