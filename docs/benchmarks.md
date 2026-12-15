# sy vs rsync on Btrfs

**Archive: 0.6.x engine experiments on `main`.** Current
`rewrite/clean-slate` benchmark evidence and reproduction live in
[clean-slate.md](clean-slate.md).

These are comparisons at specific revisions, not a scorecard for the latest
checkout. Start with [nested PULL edits](#batch-nested-pull-directory-finalization)
and the [descriptor experiment](#descriptor-growth-and-nested-pull-costs)
for the measurements behind the [replacement design](bulk-execution.md).
These results are for the old engine and experiments, not a benchmark of the
destination-driven engine on `rewrite/clean-slate`. See [reproduction](#reproduce)
for the fixtures and limits.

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

## Flat PULL pages

On a fresh flat destination, pages beat rsync in all six delayed 2,800-file
runs, but rsync won all six without added delay. The comparison used the
real planner, agent and publication path, not the [feasibility
probe](bulk-execution.md#evidence-and-limits).

| Files | Added delay | Scalar sy | 8 pages | 64 pages (default) | rsync |
|---|---:|---:|---:|---:|---:|
| 2,800 | 0 ms | 153.5 | 105 | 103.5 | 88 |
| 2,800 | 30 ms | 710.5 | 545.5 | 238.5 | 270 |
| 6,901 | 0 ms | 346.5 | 203 | 206.5 | 174 |
| 6,901 | 30 ms | 1,358 | 1,193 | 698.5 | 729 |

Median elapsed milliseconds, rotated order, six runs per cell for the flat
fixture and four for the larger one. The larger tree adds 4,101 files:
every third file empty, the others 16 KiB. At +30 ms pages won three of
four against rsync there. The two page builds differed only in outstanding
pages (256 vs 2,048 records); both used eight writers. More read-ahead
helped with delay but not consistently at zero delay. On the smaller delayed
fixture, median aggregate child CPU was 560 ms for the default, down from
1,543.5 ms for scalar sy but still well above rsync's 80.5 ms.

A separate four-run repeat on 2,800 files measured 294.5 vs 305 ms with
delay (three wins for sy) and 106.5 vs 95.5 ms without it. On 1,536 files,
which fit in one window, the corresponding medians were 243.5 vs 274 ms
and 89.5 vs 72 ms. The delayed lead varied; the improvement over scalar sy
was much larger.

Gentoo Linux 6.18, i9-13900KF, Btrfs, Rust 1.99.1, rsync 3.5.2, scalar sy
at `6305ce7`. The same pipe relay, flags and source/destination snapshot
checks as below were used. Delay applies to peer stdout only. This does not
establish parity for nested trees, updates, PUSH or SSH.

## Shallow PULL pages

On the 700-directory fixture, a trace showed 22 requests for directory
preparation, 88 for the 2,800 files, then 22 for fresh directory metadata.
The client still waited for all directories before copying files and for all
file work and staging cleanup before finalization.

Median elapsed milliseconds in six rotated runs per cell, same Gentoo host
and pipe methodology as the flat tests above. Both sy builds already used
pages for flat trees. The newer one also limits simultaneous native page
reads to four, independently of the number of outstanding replies.

| Fresh PULL | Added delay | sy `fa5244d` | sy with directory pages | rsync |
|---|---:|---:|---:|---:|
| 700 directories | 0 ms | 625 | 205.5 | 101 |
| 700 directories | 30 ms | 1,087.5 | 386 | 306.5 |
| Flat | 0 ms | 109 | 120 | 84.5 |
| Flat | 30 ms | 298.5 | 278 | 298 |

On the wide tree the new build beat the previous one in all 12 runs,
but rsync won every pair. At +30 ms median aggregate child CPU fell from
1,830 to 622 ms, versus 95.5 ms for rsync. The flat control improved with
delay but regressed without it. These are local processes with added delay
on peer stdout, not live SSH.

A separate comparison kept file pages and the reader limit identical and
disabled only directory pages. Over five alternating pairs, directory pages
cut the wide median from 364 to 269 ms without delay and from 1,149 to
562 ms with delay. They won all ten pairs. The timing spread between
series is why these results should be compared within each run.

## Native discovery and directory preparation

A fresh wide PULL now checks predicted siblings in one native job and
uses one writer for their creation. Multiple source requests can still be
in flight. The agent groups native scan results before handing them to
the router, without changing the wire format.

Median elapsed milliseconds, nine rotated runs per cell. Each fixture
contains 2,800 files of 1 KiB. The wide tree has 700 directories. Both sy
builds include directory pages. As above, this is a Gentoo Btrfs process
pipe with delay on peer stdout, not live SSH.

| Fresh PULL | Added delay | sy `a56be62` | sy with grouped discovery | rsync |
|---|---:|---:|---:|---:|
| 700 directories | 0 ms | 249 | 162 | 97 |
| 700 directories | 30 ms | 549 | 395 | 351 |
| Flat | 0 ms | 114 | 115 | 96 |
| Flat | 30 ms | 274 | 257 | 303 |

On the wide tree sy beat its previous build in all 18 pairs, but rsync
remained faster. Median aggregate child CPU fell from 1,135 to 742 ms
without delay and from 1,076 to 914 ms with delay. On the delayed flat
tree sy beat rsync in all nine pairs. Without delay the flat median barely
changed, and CPU rose from 642 to 719 ms.

The relay queues 64 reads, not a fixed number of bytes. To check whether
small writes were filling it, a separate six-run series at +30 ms raised
only that limit to 4,096. The wide median still fell from 496 to 373 ms
(rsync 348.5 ms). The flat gain narrowed to 232.5 versus 223.5 ms
(rsync 303.5 ms). The queue affects the size of the gain, especially on
flat trees.

## Unnamed Linux stages

In a separate instrumented run, the no-replace rename alone took a median
67 µs per flat file and 59 µs per wide-tree file. These times include waits
and overlap across writers. The [unnamed stage](bulk-execution.md) avoids
that rename by linking the verified inode directly to its destination.

Median elapsed milliseconds on the same Gentoo Btrfs pipe fixtures. The
2,800-file runs used nine rotations per cell, the 6,901-file runs five.
The larger fixture mixes empty files and 16 KiB files with the flat tree.

| Fresh PULL | Added delay | sy `23eefcc` | sy with unnamed stages | rsync |
|---|---:|---:|---:|---:|
| Flat | 0 ms | 115 | 114 | 89 |
| Flat | 30 ms | 257 | 240 | 303 |
| 700 directories | 0 ms | 176 | 156 | 94 |
| 700 directories | 30 ms | 402 | 389 | 347 |
| 6,901 files | 0 ms | 225 | 209 | 175 |
| 6,901 files | 30 ms | 682 | 701 | 737 |

A separate 18-rotation repeat without delay showed the clearest gain on
flat files: 116 → 96.5 ms, faster in 15 pairs, with median aggregate child
CPU down from 735.5 to 588.5 ms. Rsync still won 11 pairs at a median of
91 ms. The wide result was mixed: 168 → 171.5 ms, CPU 811 → 867.5 ms.
With delay, sy beat rsync in all 14 flat comparisons, including the larger
fixture where sy lost to its own previous build in four of five pairs.
These results do not establish a general lead over rsync or predict SSH
performance.

## Carrying the source binding through capture

Reusing the original parent identity and name removed repeated lookups.
In eight alternating, instrumented runs without delay, median CPU time in
flat file capture fell from 180 to 94 ms. That counts the agent's native
reader threads, not elapsed time. On the wide tree, capture fell from 174
to 161 ms while destination writer CPU rose from 241 to 389 ms.

Median elapsed milliseconds in separate uninstrumented runs, same Gentoo
Btrfs pipe setup. Nine rotations per cell for 2,800 files and six for 6,901.

| Fresh PULL | Added delay | sy `502300d` | sy retaining the opening binding | rsync |
|---|---:|---:|---:|---:|
| Flat | 0 ms | 88 | 96 | 93 |
| Flat | 30 ms | 238 | 234 | 306 |
| 700 directories | 0 ms | 166 | 151 | 104 |
| 700 directories | 30 ms | 386 | 376 | 349 |
| 6,901 files | 0 ms | 182 | 163 | 182 |
| 6,901 files | 30 ms | 686.5 | 682.5 | 748.5 |

The new build beat rsync in all 15 delayed flat comparisons, but the
smaller flat result without delay was inconclusive. A 12-rotation repeat
there measured 109.5/93/90.5 ms, with five wins and two ties against the
previous sy. On the wide tree that repeat measured 163/158.5/94.5 ms.

## Fresh PUSH publication pages

On the Gentoo Btrfs desktop, a flat 2,800-file PUSH went from 11,200 file
frames outbound and 5,600 inbound to 88 publication pages and 88 receipts.
Scalar PUSH already pipelined the publish decision. The savings came from
handling groups of files per stream and native job and reusing private staging,
not from removing a round trip per file.

Median wall milliseconds over process pipes, not SSH. Seven rotations per
2,800-file cell and four for the 6,901-file mix of empty, 1 KiB and 16 KiB
files. Delay applies only to peer stdout. The CPU column gives median total
child CPU milliseconds in the same order, including the connector.

| Fresh PUSH | Delay | sy `76b4c16` | sy pages | rsync 3.5.2 | CPU ms |
|---|---:|---:|---:|---:|---:|
| Flat | 0 ms | 274 | 86 | 116 | 1,836 / 378 / 87 |
| Flat | 30 ms | 922 | 317 | 293 | 4,387 / 671 / 110 |
| 700 directories | 0 ms | 842 | 371 | 121 | 6,116 / 1,779 / 105 |
| 700 directories | 30 ms | 1,426 | 950 | 395 | 5,693 / 2,305 / 183 |
| 6,901 files | 0 ms | 823.5 | 169 | 191 | 6,287 / 936 / 185 |
| 6,901 files | 30 ms | 1,712.5 | 398.5 | 374 | 9,951.5 / 1,204 / 221.5 |

Pages beat the previous sy in all 36 pairs. They beat rsync in 10 of 11 flat
pairs without delay, three of 11 with delay and none of the 14 wide pairs.
That build still used scalar directory requests. Both
mixed-version pairings copied the flat fixture correctly using scalar PUSH.

To isolate staging, a second build kept the same protocol and workers but
disabled the page staging pool. In six flat rotations, separate stages / pooled
stages / rsync took 135.5/101/110.5 ms without delay and 353/313.5/300.5 ms
with delay. The pool also enables qualified Linux unnamed stages, so this
comparison measures both changes together.

A delayed wide trace took 985 ms. The first directory create left at 347 ms,
the first file page at 655 ms and the first directory finalization at 798 ms.
The 700 creates and 700 finalizations dominated the request count.

A separate 14,000-file run (3,500 directories, one empty and three 16 KiB
files each) used 438 pages and sent 173,386,417 bytes to the agent and 310,674
back. Sampled client/agent peaks were 26/246 descriptors and 90,504/49,588 KiB
VmHWM, including directory work. These are observations, not limits.

## Shallow PUSH directories

Seven interleaved rotations on the same Gentoo Btrfs desktop, 700 directories
with four 1 KiB files each. Median wall and total child CPU milliseconds over
process pipes, not SSH. Each run checked both trees, including directory times.
The baseline was rebuilt for this comparison.

| Added delay | sy `752cf84` | sy with directory changes | rsync 3.5.2 | CPU ms, same order |
|---|---:|---:|---:|---:|
| 0 ms | 384 | 368 | 121 | 1,802 / 1,840 / 108 |
| 30 ms | 940 | 650 | 397 | 2,286 / 1,697 / 190 |

With delay, sy improved in all seven pairs (845–979 ms before, 517–689 ms
after), but rsync still won every run. The client sent 11 parent prediction
requests in one window instead of three. A trace showed 44 mkdir requests,
88 file pages and 44 timestamp requests, down from 700, 88 and 700.

Without delay, the new build beat the baseline in five of seven pairs.
Grouping directory mutations unconditionally did not help in a separate
eight-rotation trial (380 ms vs 375.5 ms before). That build kept scalar
directory mutations on fast connections. Both mixed-version pairings copied
the wide fixture correctly with and without delay.

## Fast PUSH directory concurrency

On the same 700-directory fixture, the agent reached 74 threads during
scalar directory creation. Siblings contend for the same parent lock.
In a five-rotation sweep, directory page limits of 1, 2, 4, 8 and 64 took
194, 175, 160, 166 and 163 ms respectively. Four kept the writer supplied
without tying up as many workers as the wider windows.

The production change caps concurrent directory metadata operations at four
on fast connections eligible for PUSH directory pages. It leaves delayed
connections and file transfers alone. A pipe trace showed at most four
outstanding directory requests without delay and 44 with 30 ms added.

The table shows median milliseconds from ten interleaved rotations over
local pipes without added delay. The 64-page limit comes from a separate
experimental build. Every run checked both trees, including timestamps.

| Wide PUSH | Wall ms | Range ms | Total child CPU ms |
|---|---:|---:|---:|
| sy `cac0a5f`, scalar directories | 199 | 169–243 | 559.5 |
| sy, 64-page limit | 155 | 142–170 | 547.5 |
| sy, four-page limit | 145.5 | 139–158 | 438.5 |
| rsync 3.5.2 | 88 | 82–109 | 64.5 |

Four pages beat the scalar baseline in all ten pairs and the 64-page control
in eight. Absolute times varied: two other series measured 205 → 174 ms
and 306 → 248 ms against the scalar baseline. Across all three series, the
new build won 25 of 26 pairs against that baseline but none against rsync.

## PUSH source discovery

PUSH used to reopen the ancestry and look up an entry once to classify it
and again to build its scan record. Rooted Unix scans that do not follow
links now use the directory already open for enumeration, as local copies
do. They check ancestry again on exhaustion and resume. This changes neither
source capture nor destination publication checks.

On the same Gentoo Btrfs 700-directory fixture, eight interleaved rotations
and a nine-rotation repeat gave these median wall times in milliseconds.
The delay is on peer stdout, not a live SSH connection.

| Wide PUSH | sy `2f53584` | sy with shared scan | rsync 3.5.2 |
|---|---:|---:|---:|
| 0 ms | 160 | 125 | 94 |
| 0 ms, repeat | 160 | 126 | 121 |
| 30 ms | 457.5 | 459.5 | 310 |

The shared scan won all 17 zero-delay pairs against the previous sy, but
only four against rsync. With delay, source discovery overlapped two
remote setup requests. Both builds sent their first parent predictions at
126 ms in a separate trace. Faster scanning did not shorten that wait.

A fourth arm also grouped native directory checks into one blocking job
per page. It took 123 ms without delay and 458 ms with delay. It beat the
shared scan alone in only four of eight zero-delay pairs, so the extra
execution path was not retained.

Five separate zero-delay runs used Linux inotify on the destination. Median
milliseconds from launch to each observed event:

| Event | sy `2f53584` | sy with shared scan | rsync |
|---|---:|---:|---:|
| First directory | 82 | 53 | 21 |
| Last directory | 108 | 76 | 22 |
| First file at final name | 109 | 78 | 28 |
| Last file at final name | 137 | 105 | 60 |

All 700 directory and 2,800 file arrivals were observed in each run.
These are event-delivery times, not syscall timings or proof of completion.
The largest gap was before the first file appeared. sy finishes discovery,
namespace qualification and directory preparation before publishing files.
The two tools spent comparable time between the first and last file arrivals.

A separate four-iteration run of `scripts/benchmark_pipe.py` compared the
same build with rsync across PUSH workloads. Median wall milliseconds,
sy / rsync. Compare within rows: desktop load varied between series.

| PUSH | 0 ms | 30 ms |
|---|---:|---:|
| Fresh, 700 directories | 194 / 122 | 675 / 391 |
| Fresh, flat | 81 / 118 | 271 / 277 |
| Unchanged, 700 directories | 65 / 77 | 386 / 277 |
| 70 edits, 700 directories | 178 / 83 | 685 / 338 |
| Fresh 8 MiB file | 48 / 67 | 246 / 254 |
| 64 KiB edit to 8 MiB | 38 / 65 | 223 / 230 |

A separate delayed trace of the 70 edits took 664 ms. The agent sent 3,500
scan records. The client issued 16 namespace requests, including three waves
of four, before sending the first file at 461 ms. Each edit used its own
file stream; 70 directory metadata requests followed. The unchanged trace
sent no files but still issued 14 namespace requests.

## Existing PUSH directories: fewer waits

On the 700-directory fixture, the 11 batches that register existing parents
used to take three rounds. Allowing up to 16 requests in flight instead of
four lets all 11 travel together. With 70 edits, two more batches check write
access. The agent still checks each parent and the client waits for every
reply before sealing the plan.

Six interleaved rotations per row on Gentoo Btrfs, same checked pipe fixture
and 30 ms peer-output delay. Median wall milliseconds:

| PUSH | sy `43dd5d0` | sy wider window | rsync 3.5.2 |
|---|---:|---:|---:|
| Unchanged | 417 | 348 | 308 |
| 70 edits | 657 | 592 | 343 |

The wider window won all 12 delayed pairs against `43dd5d0`. In separate
traces the namespace request counts stayed at 14 and 16 respectively. For
70 edits the first file started at 347 ms instead of 468 ms. That still
leaves per-file publication and directory metadata work after preflight.

There was no corresponding win without delay. Across six rotations and a
12-pair repeat, unchanged medians were 70 → 69 ms and edits 208 → 219 ms.
The wider window won only seven of 18 pairs in each case. It trades more
simultaneous requests for fewer waits, not less native work.

## Reuse destination profiles during planning

The destination scan already records each observed directory's filesystem
and name-comparison rules. On a cache miss, planning used to walk from the
root to the directory again. It now reads the original record. Missing
records and predicted directories still take the native path. Sealing the
plan still rechecks every original binding before execution.

A separate counter run on a chain of 120 directories under `0/`, each with
one 1 KiB file, found 234 redundant planning walks covering 13,821 path
components. Reusing the observations removed all 234 walks. Both builds
still visited 7,381 components to verify the 122 directory records at seal.
These counts cover destination qualification, not the scanners or syscalls.

Gentoo Btrfs release builds, median wall milliseconds for unchanged local
copies with `-a --no-perms`. Each run checked zero file payload and verified
both trees and the destination files' original identities.

| Local tree | Rotations | sy `0b96a6f` | sy reusing profiles | rsync 3.5.2 |
|---|---:|---:|---:|---:|
| 120 levels | 9 | 67 | 49 | 61 |
| 180 levels | 6 | 148 | 93 | 92 |
| 270 levels | 6 | 324 | 198 | 121 |
| 150 branches, 8 levels each | 9 | 73 | 60 | 87 |
| 700 directories, 4 files each | 9 | 33 | 30 | 66 |

Depth still matters: at 270 levels sy used 424 ms of CPU against rsync's
83 ms. At this revision the remaining root-to-directory checks at seal
grew quadratically on a single chain.

Over local pipes, six interleaved wide PUSH rotations without delay took
82 → 63 ms unchanged and 209 → 189 ms for 70 edits (rsync 77 and 79 ms).
With 30 ms peer-output delay, the differences were small: 347 → 345 ms
and 576 → 571 ms (rsync 305 and 346 ms). Reusing profiles did not remove
any protocol rounds.

## Verify consecutive directory records in one walk

When consecutive catalogue records extend the same path, sealing now walks
only to the last directory in that chain. The walk checks every ancestor's
original binding or predicted absence. A sibling or unrelated record ends
the chain. The 120-level fixture above needs 121 component visits instead
of 7,381 at seal. This counts only that phase, not discovery or execution.

Same unchanged local fixtures and checks as above. Interleaved release
builds on Gentoo Btrfs, median wall milliseconds:

| Local tree | Rotations | sy `1bcbe36` | sy grouped seal | rsync 3.5.2 |
|---|---:|---:|---:|---:|
| 90 levels | 6 | 32 | 24 | 56 |
| 120 levels | 9 | 50 | 36 | 60 |
| 180 levels | 6 | 91 | 64 | 81 |
| 270 levels | 6 | 191 | 136 | 121 |
| 150 branches, 8 levels each | 9 | 62 | 48 | 82 |
| 700 directories, 4 files each | 9 | 31 | 27 | 62 |

The grouped seal won all 27 single-chain pairs against `1bcbe36`. At 270
levels sy still used 357 ms of CPU against rsync's 82 ms. This change does
not eliminate repeated ancestor checks in the scanners.

Wide PUSH over zero-delay pipes gave mixed results. In six rotations,
unchanged took 64 → 68 ms and 70 edits took 224 → 237 ms (rsync 90 and
94 ms). A 12-pair repeat with the sy builds starting in reverse order gave
72 → 65 ms and 224 → 199 ms. There are few consecutive parent–child
records in this shallow tree, so these runs do not establish a PUSH win.

## Small-file PUSH replacements

With 70 edits spread over 700 directories, the old automatic window could
admit 64 independent file streams while a shared lock serialized destination
publication. A five-rotation concurrency sweep without added delay took
199 ms on automatic, 211 ms at `-j 1`, 79 ms at `-j 4` and 78 ms at `-j 8`.

Two changes address different costs. On fast sessions, eligible small-file
updates start with up to eight workers and can expand after a slow sample.
The agent also lets single-link replacements with clean hardlink history
publish independently. In ten interleaved exploratory rotations, the old
build took 211 ms, the lock change alone 183 ms, the smaller start alone
86 ms and both 93 ms. With 700 edits, both changes together beat the
smaller start alone in all four exploratory pairs (241 vs 537 ms).

Final release comparison on Gentoo Btrfs over checked process pipes. One
1 KiB file changed in every tenth directory or in every directory. Delay
applies to peer stdout. Median wall milliseconds:

| PUSH | Delay | Rotations | sy `36851fa` | sy revised | rsync 3.5.2 |
|---|---:|---:|---:|---:|---:|
| 70 edits | 0 ms | 9 | 212 | 132 | 75 |
| 70 edits | 30 ms | 9 | 584 | 500 | 343 |
| 700 edits | 0 ms | 6 | 524 | 228 | 122 |

The revised build beat `36851fa` in all 24 pairs. With no added delay,
median aggregate CPU fell from 366 to 254 ms for 70 edits and from 1,914
to 953 ms for 700 edits. rsync used 48 and 111 ms respectively. Individual
file streams and directory metadata requests remain, and the delayed case
keeps the ordinary file window.

## Redundant destination-state walks on PUSH

A disposable agent probe over the dense fixture (700 one-KiB replacements,
640 sampled) attributed aggregate worker time per phase: stage preparation
14.7 ms, population 16.2 ms and commit 30.3 ms. Three of the sealed
root-relative destination walks cost 6.6 ms before staging, 5.5 ms at
readiness and 6.4 ms at commit entry. The stage constructor already checks
the scanned identity under its held parent, resolving exact own retirement
records, and native publication rechecks identity, link count and parent
binding after admission. The readiness walk is therefore skipped for
whole-file replacements with no opened delta basis and no PULL binding;
creates, COPY transfers and PULL keep it, as does the commit-entry check.

Agent staging, hashing, publication and cleanup together are under a tenth
of total CPU on this shape, so this does not close the gap to rsync. It
removes only provably repeated work. Pooled interleaved rotations on
Gentoo Btrfs (21 sparse-edit and 18 dense-edit pairs, zero added delay):

| PUSH | sy `d00e411` wall/CPU | revised wall/CPU | rsync wall/CPU |
|---|---:|---:|---:|
| 70 edits | 87 / 261 ms | 74 / 211 ms | 95 / 69 ms |
| 700 edits | 239 / 1068 ms | 240 / 1008 ms | 109 / 93 ms |

The revised build won 15 of 21 sparse-edit pairs and 9 of 18 dense pairs;
dense wall time is unchanged within noise, while median CPU fell in both
shapes. With 30 ms peer-output delay over nine sparse-edit pairs, wall
time changed 507 → 490 ms against rsync's 343 ms. Absolute times on this
loaded desktop vary widely between sessions; the pooled medians above are
the comparison of record for this change.

## Directory finalization on PUSH

Role-split accounting (agent child and relay sampled separately from the
client) put most dense-PUSH CPU in the agent, and handler timers located
it in directory finalization: 700 finalization requests whose apply work
averaged several milliseconds of wall time, almost all of it waiting on
the single destination-catalogue mutex (measured waits of 340–860 µs per
acquisition across thousands of acquisitions). The apply itself — stats,
admission and one `futimens` — takes microseconds.

Each finalization verified the sealed parent chain twice before mutating:
once after opening the parent (which the sealed walk already verified)
and again after admission, with only atomic admission between the two.
The mutation path now keeps the post-admission verify and the
post-apply verify; the observation-only path keeps its verify before
observation admission. No filesystem operation was removed, only one
catalogue acquisition and sealed walk per directory.

Dense PUSH (700 one-KiB replacements), median of 20 interleaved
rotations on Gentoo Btrfs: wall 240 → 227 ms (after won 13/20), total CPU
1,083 → 1,034 ms, agent CPU 710 → 667 ms (12/20 each). Nine earlier
paired rotations including rsync were neutral (223 → 217 ms against
rsync's 99 ms). The remaining catalogue contention is unchanged: sealed
reads still serialize on one mutex, which is the next target if a
shared-read design can preserve the catalogue's failure semantics.

## Sealed catalogue mirror for PUSH reads

The destination catalogue sits behind one mutex. Sealed reads — resolving
and verifying parents, checking a finalized directory's own record, and
requiring the seal before mutation — acquired it thousands of times per
run and waited hundreds of microseconds under concurrent finalization
and commit tasks. Records are immutable once inserted except for
predicted-to-observed advances during directory creation, and the tape
and index are already memory-resident for ordinary session agents.

The catalogue now maintains an in-memory mirror of its records on every
insert while the tape stays resident; when the tape spills, mirroring
stops and reads fall back to the locked path. Sealed readers consult the
mirror only for all-observed chains and only while the catalogue is
sealed and unpoisoned (any failed operation poisons both). Predicted
chains, missing records and every inconsistency still take the original
locked path with its exact errors, and native walks outside the lock are
unchanged.

Pooled interleaved rotations on Gentoo Btrfs (21 dense pairs, zero added
delay):

| PUSH | sy `7fc9e6a` wall/CPU | revised wall/CPU | rsync wall/CPU |
|---|---:|---:|---:|
| 700 edits | 186 / 625 ms | 134 / 594 ms | 128 / 110 ms |
| 700 fresh creates | 154 / 541 ms | 142 / 501 ms | 163 / 158 ms |

The revised build won 19 of 21 dense pairs and 7 of 9 fresh pairs. Sparse
edits were neutral (88 → 85 ms over nine pairs), as few directories need
finalization there. Agent CPU on the dense shape fell from a 625 ms
median to 529 ms in the split accounting of the first set. Dense wall
time is now at parity with rsync in median, though total CPU remains
several times higher.

## Namespace qualification batches on PUSH

Handler timers on the agent put the remaining planning-phase wall time in
namespace requests: 24 requests whose per-path work was mostly hopping
to a blocking thread and acquiring the catalogue lock (actual profile
work measured ~9 µs per path against ~90–180 µs wall). Two changes:

- `profile()` pre-seal now returns an observed record's stored profile
  from the catalogue mirror when present. Scan-time discovery inserts
  those records before qualification requests arrive, so the common case
  needs neither the catalogue lock nor a blocking hop. Misses, predicted
  records, a sealed catalogue and tape spill keep the locked walk.
- Write-access checks for a batch of paths run as one blocking hop under
  one catalogue acquisition (`qualify_namespace_writes`), with the same
  per-parent planning-cache updates and first-failure error as sequential
  calls. The engine trait default keeps the sequential loop for other
  implementations.

Pooled interleaved rotations on Gentoo Btrfs, median wall milliseconds:

| PUSH | sy `c8e62b4` | revised | rsync |
|---|---:|---:|---:|
| 700 edits (21 pairs) | 154 | 143 (11/21 wins) | 98 |
| 70 edits (9 pairs) | 75 | 68 (5/9 wins, ahead of rsync's 97 median) | 97 |
| unchanged (3 pairs) | 66 | 59 | 74 |

Total CPU was unchanged in median on the dense shape (734 vs 736 ms)
while agent CPU fell from 463 to 439 ms in the first set's split
accounting. The win is planning-phase latency, not transfer work.

## Mirror-backed seal and scan profiles on PUSH

Agent timers put the seal's tape record iteration at ~4 ms of its ~9 ms
(700 native walks at ~7 µs each remain), and scan-profile serving paid a
catalogue lock plus a tape read per directory. Both now use the
in-memory mirror when it is enabled and healthy:

- Seal snapshots mirror records into path order after rechecking every
  consistency property the tape loop checks implicitly (parent chains
  resolve within bounds, `key(path)` matches). Any inconsistency falls
  back to the tape iteration unchanged; native walks and poison
  semantics are identical either way.
- `original_scan_profiles_blocking` answers from the mirror for observed
  records (scan-time discovery inserted them before profiles are
  requested), falling back to the locked path on any miss, a sealed
  catalogue, or tape spill.

Interleaved rotations on Gentoo Btrfs, median wall milliseconds:

| PUSH | sy `d74a796` | revised | wins |
|---|---:|---:|---:|
| 700 edits (12 pairs) | 154 | 129 | 7/12 |
| 70 edits (15 pairs) | 72 | 74 | 5/15 |
| unchanged (9 pairs) | 59 | 62 | 4/9 |

Dense total CPU fell 755 → 623 ms with agent CPU 467 → 384 ms. The
sparse shapes are within noise of neutral; the gain is planning-phase
and scan-serving work on the agent, which the dense shape exercises
most. Client phase timers during this investigation attributed client
CPU mostly to execution (source capture plus async machinery); capture
segments are identity revalidation and were left intact.

## Full sweep at `81886ad` and PULL scan overlap

Median wall milliseconds over process pipes, five iterations per cell,
Gentoo Btrfs desktop, sy at `81886ad` against rsync 3.5.2. The PUSH
columns are the sweep build; PULL existing-destination shapes then got
the overlap below.

| Case | +0 ms sy/rsync | +30 ms sy/rsync |
|---|---:|---:|
| PUSH fresh (700 dirs) | 124 / 119 | 420 / 352 |
| PUSH flat | 66 / 110 | 259 / 272 |
| PUSH unchanged | 53 / 69 | 285 / 265 |
| PUSH sparse edit | 59 / 75 | 468 / 330 |
| PUSH large | 40 / 71 | 229 / 230 |
| PUSH delta | 110 / 129 | 336 / 293 |
| PULL fresh (700 dirs) | 160 / 101 | 385 / 345 |
| PULL flat | 90 / 96 | 203 / 285 |
| PULL unchanged | 98 / 61 | 516 / 263 |
| PULL sparse edit | 172 / 55 | 618 / 296 |
| PULL large | 32 / 43 | 180 / 310 |
| PULL delta | 36 / 48 | 197 / 235 |
| PULL delete preview | 67 / 44 | 439 / 198 |
| PULL checksum preview | 34 / 45 | 387 / 194 |

PUSH leads at zero delay in every shape except fresh (near par) and
trails at +30 ms where planning turns serialize. Dense PUSH edits
(700/700 dirs, separate driver) measured 112 ms against rsync's ~93 ms
in this sweep.

PULL against an existing destination serialized its local destination
scan inside preflight after the remote source scan completed. It now
captures the destination stream concurrently with the source scan (the
PUSH overlap pattern), emitting the same destination-discovery progress
from the capture observer. Interleaved rotations (9 pairs):

| PULL | before | overlap | rsync |
|---|---:|---:|---:|
| unchanged | 86 | 77 (9/9 wins) | 56 |
| sparse edit | 165 | 148 (7/9 wins) | 63 |
| fresh | 109 | 112 (neutral) | 98 |

Remaining PULL execute cost is per-directory metadata capture RPCs
against the agent (700 for the wide fixture); those are the next
target.

## CPU-constrained PULL (2 cores)

Same wide fixture with both processes pinned to two cores via
`taskset -c 0,1` (wrapper binaries; the agent inherits the pin through
the bench shim). Nine interleaved rotations:

| PULL, 2 cores | sy | rsync |
|---|---:|---:|
| unchanged | 94 ms / 145 ms CPU | 54 ms / 36 ms CPU |
| sparse edit | 159 ms / 173 ms CPU | 55 ms / 38 ms CPU |

sy's wall time is within ~10% of its unconstrained medians and total
CPU falls sharply (edit: ~709 ms unconstrained vs 173 ms pinned), so
the wide default windows do not collapse on small machines. No
core-count-adaptive window change was made; the remaining gap on
these shapes is per-operation CPU work (capture, prepare, finalize
machinery), not scheduling.

A batched directory-capture RPC was also implemented and measured
this round (64-wide batches, plus 16-wide and zero-window variants;
9–15 interleaved pairs each). Pooled results were ~50% wins with
inconsistent CPU, so it was reverted uncommitted: capture cost is
inherent identity revalidation, not RPC overhead.

## Delay-aware PUSH window widening

PUSH now uses the namespace-begin RPC duration as a latency estimate
for every shape, not just empty destinations. For eligible plans,
when it is at least 20 ms and the plan has at least 512 operations or
file creates, the automatic scheduler widens from the 64 baseline to
128 files (256 on the existing simple-tree path). Interleaved desktop
rotations at +30 ms: edit 457 → 434 ms pooled medians (17/21 wins),
unchanged 325 → 323 (12/21, neutral), fresh mixed (7/9 wins, worse
median). At +0 ms, edit medians were 65 → 62 ms. These comparisons
don't isolate the cost of individual preflight requests.

## Delay-aware PULL window widening

The PUSH begin-turn signal has a PULL analog: the source scan's
first-entry delay, which also includes remote enumeration. Previously
only small files in a pure create plan qualified for the wide budget, so
existing-destination shapes stayed at the 64-wide baseline. Now a
delay of at least 20 ms with at least 512 planned operations also
selects the wide budget; pages and compact start remain fresh-only,
and the byte budget still bounds resident file data. Interleaved
desktop rotations at +30 ms: edit 658 → 504 ms (9/9 wins), unchanged
493 → 389 (9/9), fresh 375 → 334 (6/9). At +0 ms, edit medians were
175 → 158 (3/5) and unchanged 73 → 68 (4/5).

## Skipping unchanged PULL work

PULL now uses the same execution journal policy as PUSH. The planner still
counts unchanged entries. It keeps clean directories for finalization only
when descendant work requires it. Previews, hardlink reconstruction and
extended metadata preservation still retain unchanged entries.

On the 700-directory tree, a separate instrumented run counted 3,500 journal
records and 700 directory finalizations before the change. An unchanged PULL
now writes no operation records and finalizes no directories. With 70 edits,
it writes 140 records and finalizes 70 directories. Client-opened streams
fell from 701 to 1 and 771 to 141 respectively. Both builds reported the
same skip counts.

Median elapsed ms, **before / after / rsync**, nine interleaved rotations
per cell. Gentoo, i9-13900KF, release builds against `0be0253`, rsync 3.5.2,
process pipes with added reply delay. The uninstrumented candidate won all
36 Btrfs pairs and 35 of 36 tmpfs pairs against the previous build.

| Fixture | +0 ms | +30 ms |
|---|---:|---:|
| Btrfs unchanged | 91 / 66 / 77 | 393 / 158 / 310 |
| Btrfs 70 edits | 201 / 160 / 82 | 530 / 357 / 349 |
| tmpfs unchanged | 84 / 61 / 61 | 409 / 166 / 309 |
| tmpfs 70 edits | 169 / 129 / 67 | 525 / 306 / 337 |

At +0 ms on Btrfs, median child CPU time fell from 252 to 111 ms unchanged
and 700 to 355 ms for edits. Without added delay, edits still took about
twice as long as rsync on both filesystems.

## PULL checksum and deletion previews

PULL can now send up to 64 read-only preflight requests before waiting
for the group to finish. Each endpoint admits at most 16 native reads at
a time. The agent releases the read slot before sending the result or
waiting for an acknowledgement. The client still applies decisions in
plan order. A narrower file limit still applies. Older agents, constrained
profiles and sessions with an idle timeout keep the previous window of
at most 16. PUSH namespace requests are unchanged.

Median elapsed ms, **before / after / rsync**, interleaved on Gentoo
Btrfs against `831ab74` and rsync 3.5.2. The pipe tests used 129 matching
files for checksum and one shared file plus 128 extras for deletion.
Both previews checked the reported result and verified no files changed.

| Preview | +0 ms (30 pairs) | +30 ms (9 pairs) |
|---|---:|---:|
| Checksum | 46.6 / 44.5 / 46.7 | 417 / 226 / 203 |
| Deletion | 68.7 / 69.9 / 45.2 | 442 / 248 / 205 |

Both previews beat the previous build in all nine delayed pairs. With no
added delay, checksum won 21/30 pairs and deletion 12/30. Median child
CPU time for deletion rose from 89 to 95 ms at +0 ms. The benefit comes
primarily from fewer waits, not less filesystem work.

## Compact start for small PULL updates

After unchanged work was removed, the 70-edit PULL still spent most of
its execution time on files. In a separate seven-run profile on Btrfs,
that phase took 77 ms at the automatic setting and 6 ms with `-j8`.
The client had 107 versus 21 threads at the end of the phase. Restricting
only stage creation did not reproduce the full gain in release comparisons.

At `97c59e1`, PULL began using its adaptive start for eligible updates with
at least 512 scanned source files, no source or basis file over 16 KiB,
and a first scan entry in under 2 ms. It starts with eight concurrent
file operations and restores the normal window if a sample of 128 transfers
takes over 20 ms. Directory scheduling and explicit worker limits are
unchanged. First-entry time includes enumeration, so even a local pipe can
miss the cutoff.

Median elapsed ms, **`8537b73` / after / rsync 3.5.2**, interleaved Gentoo
release runs. Wins compare the new build to the previous build.

| PULL fixture | Reply delay | Elapsed | Wins |
|---|---:|---:|---:|
| Btrfs 70 edits | 0 ms | 168 / 77 / 80 | 20/21 |
| Btrfs 70 edits | 1 ms | 176 / 176 / 96 | 7/21 |
| Btrfs 70 edits | 30 ms | 348 / 343 / 350 | 4/9 |
| tmpfs 70 edits | 0 ms | 120 / 73 / 63 | 8/9 |
| Btrfs all 2,800 files edited | 0 ms | 709 / 297 / 131 | 7/7 |

At zero delay on Btrfs, median child CPU time for 70 edits fell from 355
to 177 ms, versus 73 ms for rsync. Elapsed time still varied from 53 to
177 ms for the candidate, and from 216 to 754 ms for the dense edit.
Neither delayed comparison showed a clear improvement.

### Short bursts of updates

For the same small-file update workload, PULL now accepts a first entry
in under 5 ms when planned file creates and updates total at most 128.
That much work can finish before the scheduler would adjust the window.
Applying the longer cutoff to all updates slowed some dense runs, so larger
plans and fresh copies keep the 2 ms cutoff.

Median elapsed ms for 70 edits on Gentoo Btrfs, nine interleaved release
runs per delay, **`97c59e1` / after / rsync 3.5.2**. The pipe delays replies
only; the first-entry measurement also includes remote enumeration.

| Added delay | Elapsed | Wins vs `97c59e1` |
|---|---:|---:|
| 0 ms | 74 / 76 / 81 | 3/9 |
| 1 ms | 169 / 98 / 104 | 9/9 |
| 2 ms | 173 / 121 / 112 | 9/9 |
| 3 ms | 178 / 143 / 123 | 9/9 |
| 5 ms | 195 / 191 / 146 | 5/9 |

At 1 ms, median child CPU time fell from 362 to 208 ms, still more than
twice rsync's 90 ms. With all processes pinned to CPUs 0 and 1, elapsed
time at 1 ms fell from 135 to 75 ms (6/6 wins; rsync 55 ms). Neither the
zero-delay nor 5 ms control showed a clear improvement.

At 2 ms, the new build won all six pairs each with 16 and 128 edits,
and three of six each with 129 and 512 edits. With all 2,800 files edited,
the schedule was unchanged and timings varied: 625 → 700 ms at 1 ms
(2/5 wins) and 632 → 604 ms at 2 ms (3/5).

## Dense PULL updates

`pull-dense` edits all 2,800 existing 1 KiB files in the 700-directory
tree without changing their sizes. The client now groups eligible reads
into [pages](bulk-execution.md#pull-capture) and stages each update against
its planned destination identity. Limiting concurrent file transfers alone
was less effective: at +2 ms a fixed width of 32 took 516 ms versus 602 ms
for the previous automatic setting in a separate four-run diagnostic.

Median elapsed ms, **`fa2f58e` / after / rsync 3.5.2**, seven interleaved
release runs per delay on Gentoo Btrfs. The new build won all 28 pairs
against `fa2f58e`. Rsync was still faster at every delay.

| Added reply delay | Elapsed | Child CPU ms |
|---|---:|---:|
| 0 ms | 255 / 194 / 131 | 1565 / 794 / 150 |
| 1 ms | 562 / 186 / 144 | 3652 / 733 / 159 |
| 2 ms | 582 / 196 / 159 | 3793 / 687 / 170 |
| 30 ms | 1339 / 408 / 351 | 6748 / 939 / 203 |

At +2 ms with all processes pinned to CPUs 0 and 1, elapsed time fell
from 626 to 280 ms (4/4 wins; rsync 148 ms). With 511 edits the scalar
path stayed about even (320 → 312 ms). At 512 edits, pages cut elapsed
time from 305 to 136 ms. A mix of 512 creates and 512 updates fell from
416 to 131 ms. Both page cases won 5/5 pairs. These boundary checks also
verified that `--no-perms` kept existing file modes.

To repeat the dense comparison against rsync, run
`scripts/benchmark_pipe.py --case pull-dense --iterations 7 --delay-ms 0 1 2 30 --output dense.json`.

### Reusing staging directories for siblings

On Gentoo Btrfs, reusing a private directory across a page helped when
all its files had the same destination parent. Keeping several directories
per page slowed the four-files-per-directory fixture from 211 to 284 ms in
a separate six-pair trial, so `50f1005` kept single-use stages on mixed-parent pages.

Median elapsed ms, **`f655f36` / after / rsync 3.5.2**, six interleaved
release runs per delay. Each run changed all 2,800 existing 1 KiB files.
Wins are against `f655f36`.

| Layout | Added reply delay | Elapsed | Wins |
|---|---:|---:|---:|
| Flat | 0 ms | 241 / 134 / 133 | 6/6 |
| Flat | 2 ms | 228 / 135 / 157 | 6/6 |
| Flat | 30 ms | 384 / 294 / 328 | 6/6 |
| 28 directories × 100 files | 0 ms | 171 / 140 / 131 | 6/6 |
| 28 directories × 100 files | 2 ms | 191 / 150 / 145 | 4/6 |
| 28 directories × 100 files | 30 ms | 373 / 349 / 344 | 5/6 |

The flat zero-delay comparison split 3/6 against rsync. Median child CPU
was still 593 ms versus rsync's 144 ms. Pinned to CPUs 0 and 1, elapsed
time fell from 207 to 159 ms (5/5 wins; rsync 127 ms). The 700-directory
control stayed at 182 ms.

A repeat with the runner's `--case pull-flat-edit` fixture (`file`-prefixed
rather than numeric names) won another 18/18 pairs against `f655f36`.
The medians were 201 / 145 / 126 ms at zero delay, 231 / 152 / 149 ms
at +2 ms and 397 / 314 / 335 ms at +30 ms. Only the +30 ms median beat
rsync in both flat runs.

### One staging directory at a time on mixed PULL pages

On `pull-dense`, thread CPU timers around 2,800 updates showed that staging
and publication cost more than preparing the data. In one run, opening stages
took 112 ms of CPU, preparation took 31 ms and commit took 252 ms. A separate
instrumented run attributed 209 ms of 340 ms in commit to replacement renames.
Serializing publication made elapsed time worse. Instead, the client now uses
six writers for plans with updates and reuses one private directory at a time
per writer. Changing parents retires the previous directory.

Gentoo Linux 7.3.8, i9-13900KF, Btrfs, Rust 1.100.1. Six interleaved release
runs per delay without instrumentation, using the pipe runner's fixtures and
checks. Medians in ms: **`50f1005` / after / rsync 3.5.2**. Wins compare elapsed
time against `50f1005`.

| Fixture | Added reply delay | Elapsed | Child CPU | Wins |
|---|---:|---:|---:|---:|
| `pull-dense` | 0 ms | 190 / 165 / 132 | 702 / 648 / 150 | 5/6 |
| `pull-dense` | 2 ms | 208 / 172 / 156 | 732 / 611 / 167 | 6/6 |
| `pull-dense` | 30 ms | 389 / 360 / 352 | 905 / 771 / 201 | 6/6 |
| `pull-flat-edit` | 0 ms | 128 / 118 / 133 | 543 / 477 / 140 | 4/6 |
| `pull-flat-edit` | 2 ms | 146 / 143 / 142 | 596 / 602 / 136 | 3/6 |
| `pull-flat-edit` | 30 ms | 318 / 302 / 333 | 850 / 776 / 173 | 5/6 |

Pinned to CPUs 0 and 1 at zero delay, dense updates improved from 279 to
233 ms (5/5 wins; rsync 136 ms). Flat updates were about even at 159 versus
160 ms (rsync 127 ms). The candidate still used more than four times rsync's
CPU on the unrestricted zero-delay dense fixture.

### File pages for nested PULL updates

`pull-nested-edit` puts the `pull-dense` fixture under seven more directories.
The 700 leaf directories still contain four 1 KiB updates each. Previously,
one nested directory disabled all pages. The client now prepares and finalizes
nested directories in dependency order and batches only the file transfers.

Gentoo Linux 7.3.8, i9-13900KF, Btrfs, Rust 1.100.1. Medians in ms:
**`26dc99b` / after / rsync 3.5.2**, six randomized release comparisons per
delay. Each timed run used the pipe runner's reset and verification checks.

| Added reply delay | Elapsed | Child CPU | Wins vs `26dc99b` |
|---|---:|---:|---:|
| 0 ms | 2,685 / 1,031 / 147 | 8,608 / 2,061 / 175 | 6/6 |
| 2 ms | 2,734 / 1,213 / 158 | 8,288 / 2,328 / 177 | 6/6 |
| 30 ms | 3,377 / 1,843 / 389 | 8,786 / 2,591 / 221 | 6/6 |

Zero-delay results varied widely. The candidate ranged from 638 to 1,535 ms;
an earlier four-run prototype comparison measured 744 / 550 / 129 ms. On CPUs
0 and 1, zero-delay medians were 930 / 654 / 143 ms (5/5 wins). Both builds
ran faster with fewer CPUs in that comparison. The nested workload remains
substantially slower than rsync.

A separate mixed tree under one extra directory, with 350 existing and 350
new leaf directories, improved from 942 to 297 ms (5/5 wins; rsync 122 ms).
Shallow and flat controls each split 3/5 against the previous build.

### Open prepared parents directly on PULL updates

On `bfcd08f`, two instrumented `pull-nested-edit` runs spent 621–656 ms in
file transfers, 1 ms preparing directories and 13–16 ms finalizing them.
Although the controller had already prepared every parent, each update took
the directory-creation lock and rechecked every prefix before opening the
parent again. In a separate run that step accounted for 2,258 of 2,312 ms
summed across workers opening staging transactions, including overlapping
waits. File pages now open the sealed parent without requesting creation.
They still verify the root path and check the planned destination identity
at staging and publication.

Gentoo Linux 7.3.8, i9-13900KF, Btrfs, Rust 1.100.1. Medians in ms from
six randomized release comparisons per delay without instrumentation:
**`bfcd08f` / after / rsync 3.5.2**. All 18 comparisons beat `bfcd08f`.

| Added reply delay | Elapsed | Child CPU |
|---|---:|---:|
| 0 ms | 1,032 / 319 / 130 | 1,978 / 1,315 / 157 |
| 2 ms | 800 / 255 / 147 | 1,457 / 880 / 162 |
| 30 ms | 1,443 / 927 / 380 | 1,837 / 1,189 / 201 |

Other builds ran during parts of the sweep. Treat these times as provisional
and compare within each row, not across delays. A zero-delay repeat measured
886 / 254 / 160 ms (6/6 wins). Pinned to CPUs 0 and 1 at zero delay, elapsed
time fell from 665 to 389 ms (5/5 wins; rsync 150 ms).

At four directory levels, elapsed time fell from 252 to 191 ms (5/5 wins).
The one-level `pull-dense` control went the other way: 159 to 201 ms (1/5
wins), then 185 to 192 ms (5/15 wins) under load. The flat control stayed
about even at 115 versus 114 ms. Recheck the shallow result on an idle host.

### Batch nested PULL directory finalization

`2733f4e` requests fresh metadata for up to 32 siblings at a time. On
`pull-nested-edit`, 700 leaf requests become 22 pages. The seven ancestors
still finalize one at a time. A transport test with 35 siblings and one
parent observed two page requests followed by one ordinary metadata request.

Gentoo Linux 7.3.8, i9-13900KF, Btrfs, Rust 1.100.1. Medians in ms for
**`9e56f82` / `2733f4e` / rsync 3.5.2**. Each row used all six tool orders
in randomized sequence, with uninstrumented release binaries. The pipe
fixture checked the basis before each run and both trees and mtimes afterward.

| PULL workload | Reply delay | Elapsed | Child CPU |
|---|---:|---:|---:|
| Nested edits | 0 ms | 238 / 190 / 128 | 827 / 717 / 154 |
| Nested edits | 2 ms | 274 / 218 / 141 | 853 / 736 / 154 |
| Nested edits | 30 ms | 865 / 532 / 354 | 815 / 711 / 166 |
| Nested edits, CPUs 0 and 1 | 0 ms | 375 / 350 / 146 | 642 / 579 / 184 |
| Shallow dense edits | 0 ms | 153 / 138 / 127 | 529 / 507 / 146 |
| Flat edits | 0 ms | 114 / 112 / 125 | 439 / 440 / 131 |

Batching won 17 of 18 unrestricted nested comparisons and all six two-CPU
comparisons against `9e56f82`. The largest gain came at 30 ms, but nested
edits still took about 1.5 times as long as rsync without CPU limits. The
shallow and flat controls do not use nested pages. Their variation is not
evidence of a batching gain.

### Rejected: keeping destination ancestors open across PULL updates

A prototype reused up to 32 directory descriptors per active nested page
writer. It checked each held directory by name through its parent at staging,
publication and cleanup, including when retiring an idle staging directory.
It kept the per-file destination checks. This avoided opening each ancestor
again but still required a name lookup for every edge on each verification.

Gentoo Linux 7.3.8, i9-13900KF, Btrfs, Rust 1.100.1. Median elapsed ms on
`pull-nested-edit`, all six tool orders per row, uninstrumented release builds.
The baseline is `2967cd6`. An earlier run overlapped heavy disk reads and is
excluded.

| Added reply delay | Baseline | Pins | rsync 3.5.2 | Pins faster than baseline |
|---|---:|---:|---:|---:|
| 0 ms | 216 | 247 | 137 | 1/6 |
| 2 ms | 239 | 289 | 158 | 1/6 |
| 30 ms | 627 | 668 | 391 | 0/6 |
| 0 ms, CPUs 0 and 1 | 343 | 320 | 142 | 6/6 |

Two more unrestricted zero-delay runs measured 200 → 244 and 210 → 240 ms
(2/12 wins combined). On two CPUs, child CPU fell from 582 to 531 ms, but
without affinity limits it rose from 788 to 824 ms in the first row.
Reusing the catalogue's verified filesystem profile also lost 5/6 zero-delay
comparisons. With that change and four writers instead of six, child CPU
fell from 803 to 683 ms but elapsed time rose from 208 to 240 ms. Keep the
ordinary parent walks for file updates. These runs do not isolate the cause
of the slowdown.

### Descriptor growth and nested PULL costs

A follow-up at `f93835d` separated a startup stall from the cost of checking
parents. On the same Gentoo Btrfs nested-edit fixture, a launcher duplicated
stderr with `F_DUPFD_CLOEXEC` and closed the duplicate before executing sy.
Changing the requested minimum descriptor from 63 to 64 reduced the median
time with at least one active page writer from 99 to 76 ms in the pin
prototype. Without the duplicate it was 103 ms; with a minimum of 256 it
was 74 ms. Six instrumented runs per variant, no added delay. The threshold
is consistent with Linux growing a shared descriptor table during file work.
We didn't trace the kernel wait directly.

A separate instrumented baseline in that series took a median 93 ms from
scan start through planning, including 50 ms in discovery and 40 ms in
planning. The namespace seal accounted for 8 ms **within** planning.
Writers were active for 74 ms. These are independently computed medians,
not additive CPU totals or a measure of how much time can be removed.
They do not identify the source of the entire gap to rsync.

For the end-to-end check, both uninstrumented sy builds used the same
launcher with a minimum of 256. The candidate included the pin prototype;
rsync ran normally. Six randomized tool orders per row, median elapsed
milliseconds, with basis and tree checks as above.

| Reply delay | Baseline | Pins | rsync 3.5.2 | Pins faster than baseline |
|---|---:|---:|---:|---:|
| 0 ms | 223 | 222 | 143 | 3/6 |
| 2 ms | 258 | 250 | 145 | 3/6 |
| 30 ms | 605 | 630 | 390 | 0/6 |
| 0 ms, CPUs 0 and 1 | 346 | 322 | 146 | 6/6 |

At zero delay unrestricted median child CPU fell from 870 to 799 ms.
Avoiding the stall changed the interpretation of the earlier regression,
but did not establish an unrestricted elapsed-time win. Neither descriptor
preallocation nor the pin prototype is a default. These tests don't isolate
why the delayed runs lost.

## Reproduce

Fedora 44, Linux 7.3.8, i9-13900KF, Btrfs, Rust 1.100.1, default release
features, Python 3.15.3, rsync 3.5.2-g83d74e46. Set `TMPDIR` to a writable
scratch directory on the filesystem under test. The pipe runner creates
fixtures in Python's temporary directory, not beside the JSON output.
On Linux, verify the mount before timing. Record tmpfs runs separately
from disk-backed runs. Use a new output path.

```sh
export TMPDIR=/var/tmp
findmnt -T "$(python3 -c 'import tempfile; print(tempfile.gettempdir())')"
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
