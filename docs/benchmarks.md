# sy vs rsync on Btrfs

At `da18894`, sy was faster in all 75 local pairs. Over process pipes, rsync
was faster in all 80 pairs on the 2,800-file trees. Single-file results were
closer. These are warm-cache CLI measurements, not live SSH or disk throughput.

## Local copies

Median milliseconds, **sy / rsync**, five pairs per cell. The changed run
patches up to eight bytes in 10% of files (at least one) and advances their
mtimes. Each sample starts from the original basis, not the preceding edit.

| Fixture | Initial | Changed | Unchanged |
|---|---:|---:|---:|
| 102.4 MB file | 6.9 / 75.6 | 28.4 / 87.7 | 3.5 / 46.6 |
| 505 mixed files | 32.9 / 86.0 | 12.7 / 53.6 | 7.0 / 49.0 |
| 1,000 small files | 43.0 / 74.9 | 15.7 / 54.6 | 7.5 / 49.2 |
| 5,000 source files | 147.2 / 168.3 | 54.8 / 119.8 | 31.8 / 78.0 |
| Deep directories | 47.5 / 54.5 | 32.9 / 49.8 | 11.5 / 48.6 |

The filesystem supports reflinks. The large initial copy does not represent
reading and writing 102.4 MB on a non-cloning disk. The smallest median lead
was on initial source trees (sy 140–154 ms, rsync 159–173 ms).

## Remote protocols over local pipes

Median milliseconds, **sy / rsync**, five pairs per cell. Delay applies only to
peer stdout, including file data on PULL. The peer inherits stdin directly.
The Python relay queues up to 64 chunks of at most 64 KiB with overlapping
deadlines. Startup and relay costs are included for both tools. There is no
SSH handshake, encryption, network or configured bandwidth cap. The queue
and pipe capacities can still limit throughput.

| Fixture | PUSH +0 ms | PUSH +30 ms | PULL +0 ms | PULL +30 ms |
|---|---:|---:|---:|---:|
| Fresh, 700 directories | 905 / 151 | 1,365 / 412 | 935 / 114 | 2,410 / 361 |
| Fresh, flat | 358 / 130 | 877 / 315 | 328 / 102 | 1,618 / 311 |
| Unchanged, 700 directories | 122 / 83 | 430 / 317 | 131 / 85 | 609 / 322 |
| 70 edits, 700 directories | 191 / 114 | 619 / 348 | 222 / 94 | 691 / 357 |
| Fresh 8 MiB file | 59 / 70 | 253 / 248 | 45 / 51 | 220 / 331 |
| 64 KiB edit to 8 MiB | 43 / 84 | 248 / 256 | 51 / 54 | 220 / 257 |
| Deletion preview | — | — | 71 / 54 | 454 / 206 |
| Checksum preview | — | — | 38 / 47 | 442 / 209 |

The trees contain 2,800 × 1 KiB files, either four per directory or all in
the root. The edit replaces one file in every tenth directory. The previews
use one shared file plus 128 extra destination files or 128 matching files.
The single-file edits test elapsed time, not how many bytes crossed the pipe.

At +30 ms, fresh PULL took 2,391–2,440 ms against 358–382 ms. Removing the
subdirectories helped, but even flat PULL took 1,615–1,626 ms against
304–324 ms. There is also a cost without delay: fresh wide PULL used a median
8.00 CPU seconds against 0.12 across the child processes, including the relay.
By contrast, the +30 ms single-file PUSH ranges overlap (247–267 ms against
242–260 ms). A five-sample median alone doesn't establish a winner there.

## Small-file follow-up at `23136c7`

After the PULL staging and scheduling changes, rsync still won all 50 pairs
in this subset. Median milliseconds, **sy / rsync**, five pairs per cell:

| Fixture | +0 ms | +30 ms |
|---|---:|---:|
| PUSH fresh, 700 directories | 912 / 136 | 1,207 / 397 |
| PULL fresh, 700 directories | 670 / 117 | 1,506 / 354 |
| PULL fresh, flat | 178 / 120 | 1,007 / 315 |
| PULL unchanged, 700 directories | 135 / 81 | 567 / 271 |
| PULL 70 edits, 700 directories | 207 / 107 | 642 / 352 |

Flat PULL without added delay was variable: sy took 137–519 ms, rsync
105–123 ms. With 30 ms added, sy took 997–1,016 ms flat and 1,421–1,540 ms
across 700 directories. These are separate runs from the earlier table,
not paired comparisons between sy versions.

Use the runner with the directory timestamp fix and add `--case push-fresh
--case pull-fresh --case pull-flat --case pull-unchanged --case pull-edit`
to the pipe command below. The runner sets fixture directory mtimes two
seconds earlier so rsync's whole-second comparison won't skip restoring a
new directory's timestamp. It still checks exact nanoseconds for both tools.

## Reproduce

Fedora 44, Linux 7.3.8, i9-13900KF, Btrfs, Rust 1.100.1, default release
features, Python 3.15.3, rsync 3.5.2-g83d74e46. Set `TMPDIR` to a writable
scratch directory on the filesystem under test. Use a new output path.

```sh
cargo build --locked --release --bin sy
python3 scripts/benchmark.py --iterations 5
python3 scripts/benchmark_pipe.py --iterations 5 --delay-ms 0 30 --output pipe.json
```

The local runner appends to `benchmarks/history.jsonl`. The Unix pipe runner
records sample order, elapsed and child CPU milliseconds, system details and
binary hashes. Repeat `--case` to select rows, e.g. `--case pull-fresh --case
pull-flat`. It runs the actual `sy __serve` and `rsync --server` locally via a
temporary `ssh` stand-in. Both use `-a --no-perms` on ordinary caller-owned
files. This does not test general archive metadata equivalence.

Both runners alternate which tool starts each pair and check names and
contents outside timing. The pipe runner also checks descendant mtimes,
source integrity and basis resets. Unchanged and preview runs include
`sy --json` or rsync repeated itemization in the timed command. The runner
checks zero reported payload, file identities and timestamps, and deletion
counts or names. A failed check aborts the report.
