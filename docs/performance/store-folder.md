# The store folder as a store: the import through the log, and a start

What the store engine's start costs once its folder is a store of
`om-store`'s (docs/server-storage.md 11, "The store folder", "What a start
does"): each file imported by a group of the log's entries, and every
start opening the store, which replays its log after the newest
checkpoint. Measured against the import before it, outside any log (one
page file, its batches units of work, a checkpoint at the end), for
[#1600](https://github.com/OpenMaker-Dev/openmaker/issues/1600)'s fourth
pull request, and with and without
[#1614](https://github.com/OpenMaker-Dev/openmaker/issues/1614)'s fix (an
entry applied once, its unit setting more pages aside as it runs short,
rather than applied again each time its reservation doubles).

## Method

- **The files** are `tests/view_timings.rs`'s `engines` files
  ([store-engine-file.md](store-engine-file.md), "Hosting on the store
  engine"): the Tasks fixture with one table of 200,000 or 1,000,000
  records, eight 64-byte text cells each, Creator holding `Admin` in nine
  records of ten, with Name's and Creator's value indexes stored by the
  file engine (`index`): 131.2 MB and 655.8 MB. The 1,000,000-record file
  is the largest this machine's rules allow: its store's page file is
  1,024.6 MB (977 MiB), under 1 GiB, and a larger file's would not be. A
  start killed part way through its import grew it to 1,458.9 MB, past
  that, in one run below.
- **The builds**, release, each started by `engines` as the server binary
  (`OM_TIMING_SERVER`): *before*, the head of #1838 (`0ee891b4b`), whose
  store engine imports outside any log; *without #1614*, this pull
  request's folder (`170cccced`); *with #1614* (`6407b63a2`).
- **The steps**, each a process of its own under an 8 GB memory cap
  (`systemd-run --scope -p MemoryMax=8G -p MemorySwapMax=0`), one at a time,
  twice for each build and file, each run from an empty store folder:
  *first start*, the server started on the `.fmp12` (which it imports),
  killed once it listens (`OM_TIMING_READS=none`); *a later start*, started
  again on the same store folder, then stopped as an administrator stops
  it (SIGTERM, `OM_TIMING_STOP=clean`), the stop timed; *after a clean
  stop*, started once more. Each start's time is from the process's start
  to its listening line, the file hosted; its memory the process's
  `VmRSS` and `VmHWM` two seconds later.
- **The machine:** a 16-thread virtual machine with 50 GB of memory, ext4,
  shared with other work: load averages of 8 to 12 during the
  200,000-record runs and 4.4 to 11.8 during the 1,000,000-record ones
  (one-minute), each step waiting up to ten minutes for a load under 12.

## Results

Seconds from the start to the file hosted; two runs each.

| | before (outside the log) | without #1614 | with #1614 |
|---|---|---|---|
| **200,000 records (131.2 MB)** | | | |
| First start (the import) | 6.48, 5.57 | 19.51, 24.78 | 17.02, 14.26 |
| Resident once hosted (peak) | 217 MB (217 MB) | 345 to 347 MB (the same) | 345 to 346 MB (the same) |
| A later start | 0.42, 0.54 | 0.63, 1.12 | 0.74, 1.80 |
| A clean stop | 0.04, 0.00 | 0.09, 0.15 | 0.12, 0.44 |
| A start after a clean stop | 0.46, 0.44 | 0.55, 0.83 | 1.00, 1.06 |
| Resident once hosted, a later start | 15 MB | 14 to 16 MB | 14 to 16 MB |
| The store folder | 224.1 MB (the page file) | 423.0 MB: page file 221.6 MB, log 201.3 MB (three segments) | the same |
| **1,000,000 records (655.8 MB)** | | | |
| First start (the import) | 34.20, 33.82 | 111.31, 120.75 | 78.37, 100.49 |
| Resident once hosted (peak) | 569 MB (569 MB) | 723 MB (the same) | 717 to 718 MB (the same) |
| A later start | 1.96, 1.75 | 2.50, 2.45 | 2.63, 2.31 |
| A clean stop | 0.04, 0.00 | 0.10, 0.15 | 0.12, 0.77 |
| A start after a clean stop | 1.71, 1.77 | 2.40, 2.61 | 2.11, 2.12 |
| Resident once hosted, a later start | 15 MB | 14 to 15 MB | 14 MB |
| The store folder | 1,035.8 MB (the page file) | 1,293.1 MB: page file 1,024.6 MB, log 268.4 MB (four segments) | the same |

Every later start found the store's copy and served it: the source's
digest the one recorded, no import. Every open replayed nothing: the
import's own checkpoint (taken after its publication when the pages
waiting pass half the budget) and the clean stop's left no entry after
the newest checkpoint but the start's own. These builds came before
the review rounds of [#1872](https://github.com/OpenMaker-Dev/openmaker/pull/1872),
since which the compaction after each open and at a clean stop takes one
checkpoint (below, "Starts killed again and again"); the table was not
measured again.

## What the numbers say

- **The import through the log takes 2.2 to 3.0 times the import outside
  it** with #1614's fix (14.3 to 17.0 s against 5.6 to 6.5 s at 200,000
  records, 78.4 to 100.5 s against 33.8 to 34.2 s at 1,000,000), above the
  1.3 to 2 times #1600's plan expected. Each part is now an entry: its
  edits encoded into a payload, hashed into the log's chain, decoded once
  to see which group it belongs to (`apply::group_space`) and once more to
  be applied, and written to the log as well as to the page file, with a
  synchronous write each 16 MiB. Which of those takes the difference is
  not measured: this machine does not let its user profile
  (`perf_event_paranoid` 4), and timing each step is left to
  [#1898](https://github.com/OpenMaker-Dev/openmaker/issues/1898).
- **#1614's fix takes about a quarter off the import** (29 % and 23 % of
  the two runs' mean): a part of 4,096 nodes writes a few hundred pages,
  and its reservation began at 8 pages and doubled, so each part was
  applied six or seven times (inferred from the doubling, not counted).
  With the fix each entry is applied once (`om_store`'s
  `a_large_entry_is_applied_once`).
- **Memory once hosted** is the import's: 345 MB and 718 MB against 217 MB
  and 569 MB before, what the page cache (256 MiB) and the pages waiting
  for a checkpoint hold, and the log's batch of parts not yet flushed
  (16 MiB). A later start holds 14 to 16 MB, as before.
- **A later start** costs what it did, plus the store's open: 0.6 to 1.8 s
  at 200,000 records and 2.3 to 2.6 s at 1,000,000, against 0.4 to 0.5 s
  and 1.8 to 2.0 s. Most of it is the source's digest, read whole as
  before (1.7 s at 655.8 MB).
- **The store folder** holds the log beside the page file until a
  checkpoint lets the log go: 201 MB and 268 MB of segments here, at the
  first start's kill, kept for the two checkpoints on disk
  (server-storage-format.md 3.10). Since the review rounds of #1872 the
  log holds what was published since the older of the two kept
  checkpoints, which a compaction after every open and at a clean stop
  moves up (below).

## A start killed part way through its import

The first start of each file killed part way through its import
(`OM_TIMING_KILL_AFTER`, SIGKILL), then started again on the same folder:
its open replays the log after the newest checkpoint, discards the
import's group with an `empty` entry, and the start imports the file
again. Measured at `a7a3b6c0d` (the build with #1614's fix and the open's
duration in its log line), one run each, load 6 to 12:

| File | Killed after | Entries replayed (from the checkpoint of entry) | The open, replay included | The start, to the file hosted | Resident once hosted |
|---|---|---|---|---|---|
| 200,000 records | 8 s | 289 (0) | 4.88 s | 19.84 s | 347 MB |
| 200,000 records | 12 s | 502 (0) | 7.82 s | 21.49 s | 340 MB (peak 345 MB) |
| 1,000,000 records | 40 s | 10 (1,216) | 0.71 s | 71.77 s | 808 MB |
| 1,000,000 records | 65 s | 511 (2,135) | 5.77 s | 76.30 s | 814 MB |

- **The replay** at these heads was bounded by the checkpoints an import
  takes when the pages waiting reach their budget (16,384 pages): the
  200,000-record import reached none in 8 or 12 s, so its open replayed
  every part from the store's creation (289 and 502 entries, 4.9 and
  7.8 s); the 1,000,000-record one replayed what followed its last
  checkpoint (10 and 511 entries). An open took no checkpoint, so each
  start killed again replayed every earlier attempt too; since round 1 of
  #1872 the open's own checkpoints bound it to the one attempt killed
  (below).
- **The start after it** takes the replay and a whole import: 19.8 to
  21.5 s against 14.3 to 17.0 s for a first start of the 200,000-record
  file, 71.8 to 76.3 s against 78.4 to 100.5 s of the 1,000,000-record one
  (measured at another time and load than the first starts above).
- **Memory** once hosted is the import's, a little more at 1,000,000
  records (808 to 814 MB against 718 MB) as the replay's pages join the
  cache.
- **The space** an import killed part way leaves, measured at
  `22f6a8b0d`, whose start reports the page file's pages, free and to be
  freed, and the log's segments: the import done again after the kill,
  the server stopped cleanly and started once more, against an import that
  was not stopped and the same stop and start.

  | File | Killed after | Pages, free, to be freed | In use | The page file |
  |---|---|---|---|---|
  | 200,000 records | not killed | 13,527, 1,068, 476 | 11,983 | 221.6 MB |
  | 200,000 records | 6 s | 13,527, 1,068, 476 | 11,983 | 221.6 MB |
  | 1,000,000 records | not killed | 62,537, 2,139, 475 | 59,923 | 1,024.6 MB |
  | 1,000,000 records | 65 s | 89,041, 2,543, 26,446 | 60,052 | 1,458.9 MB |

  The pages in use are the clean import's, within 129 pages at 1,000,000
  records (the store's own tree, with its discard and the starts' entries):
  no page of the discarded import is kept. At this head its pages were
  given back to the free pages as checkpoints let them go, each examining
  4,096 dying pages (`RECLAIM_AFTER_CHECKPOINT`), and each start says how
  many wait. At 200,000 records they were free before the import ran
  again and were reused; at 1,000,000 records the discarded part, about
  2,400 parts, was larger than what the import's checkpoints freed while
  it ran, the page file grew by 434 MB for the new import, and 26,446
  pages still waited to be freed by later checkpoints. Since round 1 of
  #1872 the open frees them before the import runs (below; not measured
  again at 1,000,000 records). The page file does not shrink: what it
  frees it reuses.

## Starts killed again and again, and a file imported again at every start

Measured for the review rounds of
[#1872](https://github.com/OpenMaker-Dev/openmaker/pull/1872) (round 1's
P1-1 and P2-3, round 2's P0-1 and P2-1, round 3's P0-1 and P3-1, and a
live test that found 192 MiB of log after a clean stop), with four
release builds, each the server binary of `engines`
(`OM_TIMING_SERVER`):

- *before*, `198862c4a`: an open takes no checkpoint, a clean stop one;
- *round 1*, `0c948be5b` (its release server code is `b6c335844`'s, whose
  binary was used): the compaction after every open and at a clean stop
  takes two checkpoints of the published entry, then frees what they let
  go;
- *round 2*, `b042f62f7` (the binary of `cab64e79b`, whose store code is
  the same): the compaction after every open and at a clean stop takes at
  most one checkpoint, of the published entry, when the newest kept one is
  older, and settles the pages waiting to die before it as well as after
  it;
- *round 3*, `f0bcbc865`: only an open that discarded a group compacts;
  any other open takes no checkpoint and frees what no kept checkpoint
  reaches; an import's own checkpoint is settled before as the
  compaction's is (docs/server-storage.md 11, "Checkpoints", "The log's
  size", "Moving to the store engine"). The head after it changes one log
  line.

The files are `engines`'s `generate` step's (no stored indexes): 200,000
and 200,500 records (98,947,072 and 99,196,928 bytes); 20,000 and 20,500
records (9,900,032 and 10,145,792 bytes). Each step was a process under
an 8 GB cap, one at a time, the four builds one after the other in one
run, the load under 32 before each step (one-minute load 4 to 18 during
the run). "The log" is the segment files in the store folder's `log/`
after the step, counted and summed with `ls` and `du`, the spare segment
the log makes ahead of need included. One run each.

**A.** One store folder: the 200,000-record file's start killed 6 s after
it began (SIGKILL), twelve times, then start 13 stopped cleanly (SIGTERM)
once its import was done, then start 14 stopped cleanly. Another folder:
one start, stopped cleanly once its import was done. Round 3's column is
a run at load 5 to 7; in a first run at load 10 to 17 three of its starts
were killed during their open, before replaying anything.

| | before | round 1 | round 2 | round 3 |
|---|---|---|---|---|
| One clean import: the log after its stop | 2 segments, 134,217,728 bytes | 1 segment, 67,108,864 bytes | 2 segments, 134,217,728 bytes | 2 segments, 134,217,728 bytes |
| Starts 2 to 12, each killed: entries replayed | 287, 433, one killed during its open, 435, 436, 510, 512, 513, 514, 515, 516 | 357, 73, 215, 215, 144, 215, 215, 185, 144, 286, 144 | 357, 73, 215, 0, 215, 215, 73, 73, 286, 0, 286 | 358, 144, 286, 215, 215, 215, 286, 215, 215, 215, 215 |
| Their opens, replay included | 3.38 to 5.25 s | 0.91 to 4.45 s | 0.26 to 4.80 s | 1.47 to 3.61 s |
| The log at each of the twelve kills | 2, 2, then 2 or 3 segments | 2, 1, 3, then 2 | 2, 2, then 2 or 3 | 2, then 3 (201,326,592 bytes) at every one |
| Start 13: entries replayed | 590 in 5.85 s | 215 in 2.18 s | 58 in 6.43 s | 215 in 2.15 s |
| The log after its clean stop | 5 segments, 335,544,320 bytes | 1 segment | 3 segments, 201,326,592 bytes | 3 segments, 201,326,592 bytes |
| Start 14: entries replayed; the log after its open / its stop | 0; 5 / 1 segment | 0; 1 / 1 | 0; 1 / 1 | 0; 3 / 1 |

- **The replay.** Before, every start replayed every earlier attempt from
  the store's creation: 287 entries growing to 590. Since round 1 the
  compaction of an open that discarded a group checkpoints what it
  replayed and discarded, so each start replays the one attempt killed
  since, as far as that attempt got in 6 s (0 where the start before was
  killed before its import began).
- **The log.** A checkpoint retires the segments whose entries all come
  before the entry after the older of the two checkpoints kept on disk,
  never the last (section 3.10 of the format). Before, the clean stop's
  one checkpoint made a pair with the creation's, which needed every
  entry: five segments stayed. Round 1 took two checkpoints of the same
  entry, so the log was its last segment after each open and stop, at the
  price of the fallback (round 2, P0-1). Since round 2 the older kept
  checkpoint stays at the entry of the one before: the log holds what was
  published since it, at each kill the last two attempts (3 segments
  here). Round 3's start 14 takes no checkpoint, so the log keeps what
  start 13 published (3 segments) until start 14's clean stop, where
  round 2's start 14 let it go at its open.

**B.** One store folder, thirty starts, each stopped cleanly, the hosted
`.fmp12` replaced before each by the other of the 20,000- and
20,500-record files, so that each start imports it again in place of the
store's copy.

| | before | round 1 | round 2 | round 3 |
|---|---|---|---|---|
| The page file after each stop | 29.5, 42.65, 60.7, 68.3, 86.4, 97.2, then 109.4 MB from start 11 to 30 | 29.5, 42.7, then 60.75 MB from start 3 to 30 | 29.5, then 42.68 MB from start 2 to 30 | 29.5, 42.65, then 60.7 MB from start 3 to 30 |
| Pages waiting to die after each open | 164 to 4,113 | 778 to 802 from start 3 | 6 or 7 from start 3 | 781 to 809 from start 3 |
| The log after each stop | 1 segment, 2 at five of the thirty | 1 segment | 1 segment, 2 at five of the thirty | 1 segment, 2 at five of the thirty |

**C.** The review's shape: one store folder, the hosted `.fmp12`
replaced before each of ten starts by the other of the 200,000- and
200,500-record files, then thirty plain starts, each stopped cleanly.

| | before | round 1 | round 2 | round 3 |
|---|---|---|---|---|
| The page file after each stop | 155.7, 280.5, 449.3, 568.6 (starts 4 to 6), 719.7, then 809.6 MB from start 8 to 40 | 155.8, 280.7, 449.6 (starts 3 to 6), then 505.8 MB from start 7 to 40 | 155.8, then 280.7 MB from start 2 to 40 | 155.7, 280.5, then 449.3 MB from start 3 to 40 |
| Pages waiting to die after each open, the ten imports | up to 31,547 | 7,830 to 13,025 from start 3 | 41 or 42 from start 3 | 7,833 to 7,930 from start 3 |
| The same, the thirty plain starts | 14,219, growing by about 75 a start to 16,500 | 7,880 down to 3 at start 18 | 42 (starts 11 and 12), then 3 from start 13 | 7,911 at start 11, 82, 43, then 4 from start 14 |
| The log after each stop, the ten imports / the plain starts | 3 segments (2 after the first) / 1 | 1 / 1 | 3 (2 after the first) / 1 | 3 (2 after the first) / 1 |

- **Before**, a replaced copy's pages were freed only as checkpoints let
  them go, 4,096 dying pages examined at each, and the page file grew
  with every import until it held several copies: 109.4 MB for a 10 MB
  file in B, 809.6 MB for a 99 MB file in C.
- **Round 1** froze the page file sooner, but its compaction settled
  dying pages only after its checkpoints. A page a map on disk records
  unsettled, settled afterwards, keeps its bytes until every checkpoint on
  disk was taken after the settling (format 4.5, "Holds"), and the page
  file held a third copy (505.8 MB in C).
- **Round 2** settled them before the stop's checkpoint, and every open's
  checkpoint replaced the one that reached them, so they were freed before
  that start's import: two copies, 42.68 MB in B, 280.7 MB in C. That
  open checkpoint is what round 3's review found gave up the fallback for
  every file's root page.
- **Round 3** takes no checkpoint at such an open, so during a run the
  older kept checkpoint still reaches the copy the run before replaced:
  three copies at the import's peak, 60.7 MB in B and 449.3 MB in C, and
  one copy waiting after each open (the run before's). That is what the
  fallback costs. The open still frees the copy two runs back, which the
  stop's checkpoint let go but the map on disk records as waiting, and an
  import's own checkpoint is settled before it: with neither, C's page
  file grew to 809.6 MB, as before round 1, and with the open's freeing
  alone to 568.6 MB (release builds of this round's `867cf9589` and
  `a46866b0f`, 809.6 MB each, and of `f0bcbc865`'s code without its
  settling before an import's checkpoint).

**D.** What a start after a clean stop writes and takes: one store
folder per build, seven hosted copies of the 200,000-record file imported
by a first start and stopped cleanly (a page file of 1.02 GB, as in the
review's measurement); then three starts, each stopped cleanly once it
listened, for their time; then three more under
`strace -f -y -e trace=write,pwrite64,pwritev,pwritev2`, the bytes the
calls wrote to files of the store folder summed, split at the moment the
stop was asked for. The server run directly, under the same cap; the
load 3.4 to 4.5 for the first three builds and 12.4 to 14.5 for round
3's.

| | before | round 1 | round 2 | round 3 |
|---|---|---|---|---|
| Checkpoints at the start / at its stop | 0 / 1 | 2 / 0 | 1 / 0 | 0 / 1 |
| Bytes written by the start: `pages`, `state`, the log | 1,614: 608, 780, 226 | 84,142: 83,136, 780, 226 | 51,070: 50,064, 780, 226 | 1,614: 608, 780, 226 |
| Bytes written by its clean stop | 82,224 | 0 | 0 | 49,456 |
| From the start to listening, untraced | 1.97 to 2.06 s | 2.06 to 2.31 s | 2.16 to 2.37 s | 2.22 to 2.47 s (at a load three times the others') |

Before, the start wrote little and its clean stop took the checkpoint of
the start's own `session` entry; round 1 took two at the start; round 2
took one at the start, and the stop, with nothing published since, took
none. Round 3 writes at the start what before round 1 wrote, and its stop
takes the one checkpoint.

## Reproduce

`tests/view_timings.rs`, `engines`, as
[store-engine-file.md](store-engine-file.md) says, with the server binary
of each build named by `OM_TIMING_SERVER`, `OM_TIMING_READS=none` for a
start alone, `OM_TIMING_STOP=clean` for a clean stop,
`OM_TIMING_KILL_AFTER` for a start killed part way, each step under the
same cap, with `uptime` and `free -g` checked first. Remove the generated
files and store folders afterwards.
