# sy — temporary Rex migration handoff

This is a user-requested, uncommitted migration checkpoint, not project policy or an accepted redesign. Written 2026-10-30 for replacement with a fresh Pi conversation loading updated global AGENTS. Do not commit this file. Do not read/overwrite the unrelated preexisting `/Users/nick/github/nijaru/sy/handoff.md`.

## Active goal and exact checkpoint

The user has just requested:

> “OK, it seems like the latest version work has gone horribly awry. We should start from first principles and redesign this aggressively and fix any issues, and then aggressively refactor. Think about what it actually needs to do and what's optimal for that data structures algorithms implementation wise if you were to start From scratch today, and then align with that”

**No redesign edits have begun.** The previous optimization phase is finished and committed. A consequential safety-contract question was asked with `ask_user_question`. The tool reported it declined, but the migration coordinator confirmed that **the coordinator dismissed it solely to let the migration message be handled**. This was NOT a user rejection, answer, or safety-contract choice. Preserve that unresolved question; replacement should re-present it and await the user's decision rather than implement a guessed relaxation. The migration coordinator explicitly requested quiescence at this checkpoint.

Last message to the user explained that the target should be near-linear scan/reconcile with per-file work proportional to that file's binding/transaction, not the whole source; it also identified incidental nlink/ctime protection as a consequential policy choice.

### Pending question, verbatim substance

May the strict whole-source effect-exclusion policy be replaced with practical synchronization semantics, while retaining transactional writes, source-byte and preservation-metadata protection, per-binding race checks, confined paths, and verified deletion/removal?

Options offered:

1. **Practical sync semantics (recommended, NOT accepted):** permit incidental nlink/ctime changes from retiring destination hardlinks; unrelated source-tree changes need not abort every file; remove mandatory per-effect whole-source censuses; redesign admission around local proofs and update the canonical architecture accordingly. No in-place writes to potentially shared file data or preservation metadata.
2. **Retain strict exclusion:** keep protecting every original and newly arrived source alias, including incidental inode metadata, before each public effect. Optimize within that guarantee, but do not promise rsync-like scaling on general mutable filesystems.

This is not merely an implementation toggle. The old contract explicitly demanded fresh global native censuses; the broad redesign request authorizes reconsideration, but the user has not yet answered the concrete semantic change. Do not silently replace source protection with a static inode index, lexical ancestry, cached proof, or one-time preflight certificate.

## Workspace ownership and authority

- **ONLY implementation workspace:** `/Users/nick/github/nijaru/sy-source-effect-exclusion`
- Branch `task/source-effect-exclusion`, HEAD **`d6b580f`**.
- Clean immediately before writing this handoff. The only expected new untracked file is this temporary handoff.
- Default old Pi cwd `/Users/nick/github/nijaru/sy` is **PRIVATE MAIN**, branch `main`, HEAD `48c47b2`. **Never edit, build, stage, integrate, or clean there.** Do not read the preexisting handoff there.
- MAIN has ten unrelated staged paths:
  - `src/engine/{discard_catalogue,discard_catalogue_tests,discard_manifest,discard_manifest_tests,mod}.rs`
  - `src/rooted_fs.rs`
  - `src/rooted_fs/{retirement,scan,tree_retirement,tree_retirement_tests}.rs`
- MAIN cached binary patch SHA-256, verified unchanged throughout:
  `794e1ca41d5610100eb047a24e84d2ad21d72f9249f612e3366647044b47cb4d`.
- Preserve unrelated archive `/Users/nick/.local/state/sy/worktree-archives/20261013-124125`.

Prior explicit scope: coherent SOURCE local commits authorized; **no pushes, integration, new Git worktrees, releases/tags/installations, history rewrites, dependency/version/protocol/configuration changes**. Docs/knowledge/handoff writes were previously prohibited; this exact migration handoff is now explicitly requested. Latest “redesign and align” may encompass canonical architecture updates once the contract is resolved; do not treat it as permission to publish or change dependencies/protocol versions. Package remains 0.4.1, Edition 2021, Rust stable 1.99.1, exact protocol 3.13.

Parent exclusively performs commands, mutations, builds and probes. Any child is **read-only** (`read` or tools `[]`): no commands/bash, network, edits, artifacts, or delegation. Check updated global guidance as well.

## Desktop and scratch state

- User earlier said desktop offline, then explicitly said **desktop is up again**. Ordinary desktop SSH is authorized for this task.
- **Benchmarks only on desktop.** User said laptop is not quiet. Laptop correctness checks are allowed; never infer laptop speed.
- Verified SSH route:
  ```sh
  ssh -o BatchMode=yes -o ConnectTimeout=10 \
    -o HostName=desktop.local -o HostKeyAlias=desktop desktop
  ```
- Desktop Fedora 44, Linux `7.2.13-200.fc44.x86_64`, Btrfs `/home`, Rust 1.99.1; Cargo `/home/nick/.cargo/bin/cargo`. Fish login shell: use `bash -s` for compound commands.
- No sudo/install/sysctl/config/VPN changes. Preserve unrelated processes, checkouts, targets, packages, mounts.
- **All owned experiment scratch has been cleaned:**
  - `/home/nick/.cache/sy-radix-profile.oniL9C` removed after latest-code cp/rsync comparison.
  - `/home/nick/.cache/sy-ordinal-profile.00a0Ps` removed after final d6b580f qualification.
  - `/tmp/sy-next-profile.FAEtxh` removed, including runners, fixtures, mutant/gate logs and retrieved profiles.
- No running benchmarks, shells, SSH jobs or other task processes remain. Future work must create new exact-owned scratch, not assume the old paths exist.
- Native positive SOURCE fixtures on Linux must use owned Btrfs TMPDIR, not `/tmp` tmpfs. Linux gates must be serial.
- Use plain source archives and owned targets; no new worktrees. Overlay timestamps must force genuine `Compiling sy`; copy/fingerprint baseline before target reuse. Cargo success/hash difference alone is insufficient evidence of a genuine rebuild.

## Proven architectural issue and limits of the assessment

Latest discussion was analysis, not an accepted new architecture:

- `src/rooted_fs/local_source_effects.rs::{qualify_native_effect_blocking,validate_footprint_blocking}` routes destination effects into `SourceInventory::excludes_objects_blocking`.
- `src/rooted_fs/source_observations/inventory/census.rs::excludes_candidates_blocking` (~line 244) authenticates source originals, enumerates native membership and closes exact exhaustion/bindings for effect admission.
- Public creation/publication effects repeat source-wide work for individual files. Total cost is approximately **source entries S × effects E**, plus index and ancestry costs. When most files change, E grows with S: near-quadratic scaling.
- `inventory.rs::with_original_batch` (~line 418) holds the shared catalogue mutex through validation, serializing the expensive batches. More transfer workers do not fix the asymptotic cost.
- Native whole-copy/reflink byte paths remain fast. Many-small-file cost is primarily safety validation, not byte copying or Rust/Tokio overhead.
- Canonical architecture's one engine, ordered bounded streams, endpoint capabilities, private staging/verification/commit, read-only source, deferred exact deletion, strong paths and resource ownership remain sound starting points. There is no basis yet to throw away all of them.
- Bounded RAM/queues do not imply scalable CPU. Authenticated radix lookups are defensible under scratch-integrity requirements but expensive at this frequency; constant-factor optimizations cannot remove the S×E term.
- Complete preflight introduces a scan/startup barrier versus incremental streaming; that is a separate intentional safety/latency trade-off, not proof of the quadratic cause.
- `engine/scheduler.rs` acquires resource classes in a fixed order and retains work-item permits until completion. That can conservatively retain capacity across phases, but no measured attribution or concrete scheduler bug has been established. Do not invent one.
- Fresh native checks are observational race detection, **not snapshot isolation**. A static captured object set misses aliases arriving after capture; lexical root separation is not native physical disjointness; moved original members matter under the existing contract.
- If full fresh source census remains mandatory before each file effect, changing the radix/hash alone cannot produce linear scaling. Reconcile contract vs performance explicitly before claiming parity is attainable.

The old “parity with rsync” version has **not** been remeasured with the identical historical binary/fixtures on this desktop. Source-effect prototype checkpoint is `6968f70` (2026-10-23); it clearly introduces this subsystem, but there is no exact benchmark bisect assigning the entire regression to one commit. Do not repeat older invalid laptop timings or infer an exact historical regression factor.

The parent candidly told the user it should have surfaced this contract/algorithm conflict sooner, instead of presenting successive CPU improvements as sufficient progress toward parity.

## Latest completed implementation: d6b580f

**`d6b580f perf(source): resolve ordinals through canonical entry bindings`** — locally committed, nothing pushed. Nine files, 287 insertions/62 deletions. Commit body retains rationale, checks and performance conditions.

Canonical SOURCE entries already own authenticated observation locator `[u8;48]` and optional original state `{ordinal:u64, children:u64, disposition:u8}`. This optimization removes the duplicate ordinal-map Merkle-key namespace.

- `Catalogue.original_hints: File` stores raw fixed 32-byte candidate keys at `ordinal*32`, one additional constant FD and O(entries) disk, no per-entry RAM/FD.
- **The tape is not authority.** Ordinal-first replay freshly authenticates the canonical entry under the current native-owned index root, requires original state with exactly the requested immutable ordinal, authenticates/decodes the observation blob, and verifies reconstructed path key plus synthetic ROOT namespace.
- Name-first census replay freshly authenticates the independently known canonical key, then requires the tape slot at its authenticated ordinal to point back to that key. No retained proof/cache.
- `original_hint` checks ordinal bounds, checked arithmetic, fresh held-file metadata length equal to native count×32, and exact positional reads.
- `check_scratch_extents` checks blob and hint extents at begin, batch closure, and classified-race retry.
- Insertion prechecks arithmetic/old tape extent, writes native-computed candidate first, then completes blob/canonical/parent-state writes before publishing native count. Existing unhealthy batch failures remain terminal. Acquisition/successor errors discard unpublished owners.
- Obsolete `ordinal_key` and `IndexRecord::Ordinal` were removed; tag 2 is now invalid. Other internal record variants unchanged; no public protocol change.
- All three mandatory public native censuses and fresh checks were retained.

Affected paths:
```
src/rooted_fs/source_observations.rs
src/rooted_fs/source_observations/index_record.rs
src/rooted_fs/source_observations/inventory.rs
src/rooted_fs/source_observations/inventory/census.rs
src/rooted_fs/source_observations/inventory/census/tests.rs
src/rooted_fs/source_observations/inventory/hints_tests.rs
src/rooted_fs/source_observations/inventory_tests.rs
src/rooted_fs/source_observations/operator.rs
src/rooted_fs/source_observations/operator_tests.rs
```

New four tests in `inventory/hints_tests.rs` cover substituted ROOT/child/other/missing/derived/epoch candidates in both replay directions, restored bytes remaining terminal, extent checks at entry/closure, ordinal immutability and arithmetic, and real partial append. The partial-write test isolates RLIMIT_FSIZE=48 in a subprocess: existing 32-byte root hint plus first 16 bytes of a new candidate are written before EFBIG; count/canonical entry remain unpublished; trimming the tape cannot revive owner health. Existing raw-corruption/native census/retry fixtures were migrated, not weakened; late census hints and retry truncate/extend cases added.

Temporary mutants removing each ordinal equality, inverse equality and hint extent guard failed the intended tests (invalid substitutions/extensions became `Ok(())`), then were restored before final gates.

### Verification completed for d6b580f

macOS:
- fmt, all-target/all-feature clippy `-D warnings`.
- **1111** all-feature development library tests passed; duplicate low-FD test filtered here only.
- Full release **1091 library + 299 integration + 2 doctests** passed, including actual low-FD test.
- cargo-deny passed with existing warnings; existing 19 real-SSH and 3 doctest ignores unchanged.

Linux, serial native Btrfs TMPDIR:
- fmt/clippy passed.
- **241** rooted filesystem release/all-feature/include-ignored tests passed, including actual positive native prerequisite and low-FD test.
- **15** authenticated-index release tests passed.
- Full all-feature dev library/include-ignored/duplicate-low-FD-filtered: **1069 passed, same six known failures** below. Not an all-green Linux certification.
- Positive prerequisite actually passed: `native_handles_need_no_data_authority_and_do_not_follow_links`.
- Nine qualified files matched local sources. Sorted relative-name source manifest SHA-256: `f19eaa82fe13ef5db35d7d1bdfc144c6478e9ba1322af0846e79b0086c2f30aa`.

### Measured d6b580f improvement over 861efaa

Desktop Fedora/Btrfs/Rust as above; default-feature release with debug symbols, CPU0 P-core, warmed CLI archive copy. Candidate/base/base/candidate counters on 100/200×4096B files plus ten excluded mode-000 `.git` files; exact destination names/bytes and original source dev/ino/mode/nlink/size/mtime/ctime checked outside counters; excluded DATA never read. Coverage 100%, zero migrations.

Mean total user+kernel instruction reductions:
- 1 file: 5.770%; 10 files: 16.317%.
- **100 files: 24.582%; 200 files: 28.081%.**

Final two samples per variant, user/kernel:
```
100 baseline: 5868943783/4236230239 ; 5867472894/4221316992
100 candidate:4012117869/3608220281 ; 4012144353/3597450575
200 baseline:23345138523/14809136562 ; 23345215015/14804981205
200 candidate:15130660515/12304560404 ; 15133407768/12308699109
```
Genuine rebuilt copied binaries SHA256:
- baseline `e6dc743b82b1d45fa87463adc95ec3ea225301588abf5a3c07b60809ed90d65f`
- final candidate `38440a31fe2672e3fd6c219e47166d60ed90722ff38641ea7bc4500e31b4d6a1`

Separate warm randomized five-run **direct** CPU0 timings, fresh destinations, same default `sy -a -q`, without `.git`:
```
100 x4KiB: baseline749.732ms → candidate568.438ms ; rsync46.236ms
200 x4KiB: baseline2955.096ms → candidate2122.563ms ; rsync48.129ms
```
Thus ~24%/28% elapsed improvement, but still ~44× rsync at 200 files. cp medians in this run were noisy 5.966/7.980ms; do not present tiny cp timing differences as precision evidence.

Post-change user LBR profile: ~90.42% inclusive under census closure; index get~52.71%, read~45.96%; overlapping percentages **must not be summed**. No snapshot/throughput extrapolation. This is a constant reduction, not a scaling solution.

## Earlier finished checkpoints needed for context

- **861efaa** root namespace validation: shared `Catalogue::read_entry` now requires ROOT key zero to have parent zero and empty name, used by ordinary and original replay. Regression natively signs inconsistent ROOT fields and proves public lifetime-only checks previously returned `Ok(())`; restoration stays terminal. Mac full gates passed; later desktop qualification passed 237 rooted/15index and full1065pass+same6fail before d6.
- **3d499ff** canonical catalogue entries: consolidated original state with locator, eliminated duplicate state namespace. Strict `AuthenticatedIndex<66>` entry/epoch/empty payload union; original state17 bytes; derived padding validated. Desktop total instruction reduction ~15%/17% at100/200 versus6ae55f8. Not a throughput claim.
- **6ae55f8** authenticated radix six-bit digits: FANOUT64, LEVELS43, branch2594B (header34+64×40), leaf33+N, bounded transcript2628B, final4keybits+2zero padding. Current index still uses this geometry. Native-writer root preimage is freshly read/compared; nonroots freshly hashed; every index operation fresh fstat/native extent; failure retains old root/end and terminal health; no proof cache. Writer proof bounded ~136KiB estimated; one held index FD.
- Older retained optimizations: authenticated record reuse within one call (fresh ancestors/ROOT retained), bounded effect preflight batching, native Linux positive export-handle/view qualification, canonical empty-slot digest omission, native-writer root image, one-shot bounded hashing, Unix positioned writes, borrowed ephemeral branch views.
- Rejected/reverted experiments: packed16 branch frames (~2.5% regression); prefix-zero compression (~1% gains); packed64 frames (~3%/1.5% total gains insufficient complexity). Do not revive them as retained wins.

## Known Linux baseline failures — not waived

Five EACCES/OS13:
```
endpoint::local::tests::local_xattrs_round_trip_and_remove_stale_values
endpoint::local::tests::open_file_preservation_ignores_a_replacement_at_the_source_path
endpoint::transfer::tests::native_and_streaming_preservation_stays_with_held_byte_source
endpoint::transfer::tests::requested_xattrs_are_captured_from_the_byte_source
endpoint::transfer::tests::streaming_requested_xattrs_stay_bound_to_the_open_source_file
```
One mode mismatch:
```
endpoint::transfer::tests::copy_links_streaming_uses_target_metadata
actual0640, expected0600
```
SELinux enforcing is known, but causation was not diagnosed. Do not weaken assertions, skip/reclassify, or fix unrelated metadata behavior solely to get green.

## Independent reviews / jobs

No active or unread children. All reports consumed:
- `sa-761118` Sol read-only design review of ordinal hints: conditionally safe with canonical ordinal/bounds/extent/terminal/retry guards; caught that check_original_ordinal does not itself call original_at (surrounding ROOT barriers do). Guards implemented.
- `sa-761119` Sol read-only production/test review: no P1/P2.
- Architecture assessments `sa-761120` Sol and `sa-761121` DeepSeek Flash **failed immediately** with child RPC exit1; no architectural review content or independent validation resulted. Do not imply those reviews succeeded. No retries launched.

Old session model `openai/gpt-6.1-sol`, high reasoning. Parent session ID `01a1864f-92cd-7200-85d4-4ff5de6462e3`. Migration coordinator dotfiles session `01a18c04-728b-7116`; re-list before addressing.

## References and next action

Read current SOURCE `AGENTS.md` and `docs/architecture-0.5.md`, reconciled with freshly loaded global AGENTS. Skills read in old session: rust-reference, pi-subagents, creating-skills (because redesign may update canonical contracts), handoff, pi-intercom. CLI skill only if CLI work becomes necessary; no new CLI/dependency/protocol work selected.

Previously consulted private intent/research, useful if redesign resumes:
```
~/github/nijaru/knowledge/projects/sy/decisions/0.5-design-audit.md
~/github/nijaru/knowledge/projects/sy/research/0.5-rewrite.md
```
Do not turn this temporary checkpoint into project policy. Reconcile accepted design at its existing owner only after resolving the contract.

**Immediate next action after migration: re-present the unresolved safety-contract question and wait for the user's decision.** No redesign implementation, schema, new architecture document, or relaxation is already approved/selected. Once answered, reason from concrete sync scenarios and asymptotic budgets, design local/native per-binding admission and source-owned read evidence coherently, challenge redundant ownership/journals, plan caller migration and deletion of superseded stacks, and verify both semantics and desktop scaling before committing. Do not merely continue radix micro-optimization. Keep user-authorized aggressive refactor scope, but do not invent a second engine, snapshot guarantee, threat model, or compatibility requirement.
