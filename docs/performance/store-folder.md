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
the newest checkpoint but the start's own.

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
  checkpoint lets the log go: 201 MB and 268 MB of segments here, kept for
  the two checkpoints on disk (server-storage-format.md 6.7).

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

- **The replay** is bounded by the checkpoints an import takes when the
  pages waiting reach their budget (16,384 pages): the 200,000-record
  import reached none in 8 or 12 s, so its open replayed every part from
  the store's creation (289 and 502 entries, 4.9 and 7.8 s); the
  1,000,000-record one replayed what followed its last checkpoint (10 and
  511 entries). At most about one budget of pages, 256 MiB, is replayed:
  about 6 s here for 511 entries.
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
  no page of the discarded import is kept. Its pages are given back to the
  free pages as checkpoints let them go, each examining 4,096 dying pages
  (`RECLAIM_AFTER_CHECKPOINT`), and each start says how many wait. At
  200,000 records they were free before the import ran again and were
  reused; at 1,000,000 records the discarded part, about 2,400 parts, was
  larger than what the import's checkpoints freed while it ran, the page
  file grew by 434 MB for the new import, and 26,446 pages still wait to be
  freed by later checkpoints. The page file does not shrink: what it frees
  it reuses.

## Reproduce

`tests/view_timings.rs`, `engines`, as
[store-engine-file.md](store-engine-file.md) says, with the server binary
of each build named by `OM_TIMING_SERVER`, `OM_TIMING_READS=none` for a
start alone, `OM_TIMING_STOP=clean` for a clean stop,
`OM_TIMING_KILL_AFTER` for a start killed part way, each step under the
same cap, with `uptime` and `free -g` checked first. Remove the generated
files and store folders afterwards.
