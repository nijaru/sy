# sy — Fast File Sync

Build a modern rsync-like utility, not rsync wire compatibility or a general
filesystem transaction system.

## Owners and boundaries

- `docs/architecture-0.5.md` owns the 0.5 target, safety contract, implementation
  cut and release gates; read affected sections before changing synchronization
  behavior. Earlier architecture drafts are not requirements.
- `README.md` owns delivered usage and release status; green tests do not prove
  the target design is complete.
- Keep synchronization policy in one engine. Local/remote adapters implement
  source and destination operations; byte strategies do not publish.
- Use `rust-reference` for Rust work and `rust-cli` for CLI changes. Keep the
  usage-rs facade and generated help, manpage and completions.
- Keep the declared edition and stable toolchain; an edition migration is a
  separate change. Consult relevant private sy constraints when revisiting
  consequential ownership, delivery or product decisions.

## Navigation and checks

Non-obvious pointers: `examples/man-gen.rs` generates the manpage, and the
private agent is the same binary's `__serve` entry point.

`CONTRIBUTING.md#verification` lists local gates; `.github/workflows/ci.yml`
owns required platforms, features, security, generated artifacts and static-musl
checks. Linux and macOS require semantic tests; Windows compilation alone does
not qualify synchronization. Run relevant unsafe/path code under Miri where
practical. Do not respond to issue #26 unless asked.
