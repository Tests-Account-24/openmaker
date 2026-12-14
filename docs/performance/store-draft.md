# What a draft costs

A draft (`om_store::draft`, server-storage-format.md 6.7) is what an
operation of the store engine will read while it runs, and its net edits
are the entry that stores it. The question is whether the cost the design
counts on holds: a commit costing its share of two flushes and the pages
on its path, not a whole-file save; and what work of op73's shape costs.

## Reproduction

```sh
cargo build --release --locked -j 4 -p om-store --example draft_cost
# The documented files: view_timings' engines step (store-engine-file.md).
OM_TIMING_FILE=$PWD/target/m/r/Tasks.fmp12 OM_TIMING_STEP=generate OM_TIMING_RECORDS=200000 \
  <view_timings binary> --ignored --nocapture --exact engines      # then OM_TIMING_STEP=index
systemd-run --user --scope -p MemoryMax=8G -p MemorySwapMax=0 env OM_DRAFT_OP73=1 \
  target/release/examples/draft_cost target/m/r/Tasks.fmp12 target/m/store
```

`OM_DRAFT_OP73=cell` runs op73's shape with the changed cell alone put.
Remove `target/m` afterwards.

## Method

- **The files** are those of
  [store-engine-file.md](store-engine-file.md), "Hosting on the store
  engine": the Tasks fixture with one table of 200,000 or 1,000,000
  records, eight 64-byte text cells each, Name's and Creator's value
  indexes stored: 131.2 MB (2,240,221 nodes) and 655.8 MB (11,200,625
  nodes).
- **The store**: `om_store::store::Store` on the file system with its
  default settings (64 MiB segments, 16 MiB payloads, a 256 MiB page cache
  and 16,384 pages waiting for a checkpoint). Each file is imported as a
  change entry per batch of at most 4,096 nodes and 4 MiB (the server's
  import's batches), each flushed, then a checkpoint.
- **A commit's shape.** Each draft is of the published version, and takes
  the writes of a commit (`engine::records`):
  - the record put whole, its Name cell changed;
  - its posting moved in Name's value index: an entry deleted and put
    again under another key;
  - both counts leaves;
  - the record list put again as it is.

  They are not a commit's exact writes: the index key is not computed from
  the text. They are its pages: a record's leaf, two places in an index,
  the counts, and the record list. Timed:
  - the reads before the batches;
  - the batches applied to the draft;
  - the draft's pages;
  - the net edits' walk;
  - the entry's append (which applies it again, extending its reservation
    as often as it runs short) and its flush.

  One record: a warm-up and five timed, each appended and flushed before
  the next. 1,000 records: one draft.
- **op73's shape**: every record read from the view in pages of 512 and
  put whole with its eighth cell changed, a batch per page; or, with
  `cell`, only the changed cell put. Measured:
  - the time and the slowest batch;
  - the draft's pages and the process's resident and peak memory;
  - the net edits' walk against one entry's bounds (refused) and
    unbounded.
- **The machine**:
  - the 16-thread Xeon Gold 6134 VM of the other notes, with 50 GB of
    memory, ext4, shared with other work;
  - load averages 2.1 to 6.6 at the starts;
  - release builds, Rust 1.100.1, each run a process of its own under an
    8 GB cap;
  - two runs at 200,000 records, the second with `cell` and the
    reservation's extensions printed; one run at 1,000,000.

## Results

| | 200,000 records | 1,000,000 records |
|---|---:|---:|
| Import (entries, then a checkpoint) | 37.4 s, 35.0 s | 193.2 s |
| **One record: the batches** | 1.35 to 1.65 ms | 3.72 to 3.89 ms (warm-up 4.71) |
| One record: the reads before them | 0.09 to 0.17 ms | 0.39 to 0.76 ms |
| One record: the draft's pages | 11 to 13 (176 to 208 KB) | 20 to 21 (320 to 336 KB) |
| One record: the net edits' walk | 0.06 to 0.08 ms (4 edits, 567 bytes) | 0.13 to 0.17 ms (4 edits, 567 bytes) |
| One record: the append, reservation not extended | 0.40 to 0.61 ms | 0.50 to 0.53 ms (warm-up 1.33) |
| One record: the flush | 0.79 to 0.96 ms; 4 to 30 ms in 5 of 12 | 0.91 to 1.06 ms; 6 to 20 ms in 3 of 6 |
| 1,000 records: the reads and batches | 360, 365 ms | 682 ms |
| 1,000 records: the draft's pages | 3,661 (57 MB) | 8,081 (126 MB) |
| 1,000 records: the net edits' walk | 16.9 ms (1,585 edits, 180,570 bytes) | 33.9 ms (3,982 edits, 539,325 bytes) |
| 1,000 records: the append | 486, 504 ms (reservation extended 8 times) | 1,115 ms (extensions not counted in that run) |
| 1,000 records: the flush | 33, 39 ms | 40 ms |
| op73's shape, each record put whole | 24.3 s (slowest batch 98 ms) | |
| op73's shape, the changed cell alone | 4.4 s (slowest batch 22 ms) | |
| op73's shape: the draft's pages | 10,833 and 10,822 (169 MB) | |
| op73's shape: memory, resident and peak | 268 MB before, 409 MB after | |
| op73's shape: the net edits against one entry's bounds | refused at 16,777,296 bytes, 627 and 764 ms | |
| op73's shape: the net edits unbounded | 200,000 edits, 17,183,388 bytes, 591 and 621 ms | |

The 1,000-record drafts reused 201 and 1,004 sampled index entries, so
their net edits are fewer than 3,000: what one entry stores of a commit
that moves several records through the same index entries.

## What the numbers say

- **A commit's cost holds.** One changed record at 1,000,000 records costs
  about 5 to 6 ms in all:
  - about 4.4 ms for the reads, the batches and the net edits;
  - 0.5 ms for the append;
  - about 1 ms for the flush, whose occasional 6 to 30 ms outliers are
    the shared disk's.

  The pages written are about 20 for the draft and as many for the entry.
  The file engine takes 6.5 ms inside the engine
  ([commit-records-on-the-transaction.md](commit-records-on-the-transaction.md)),
  and about 3 s with its save of the 655.8 MB file (#1600's baseline). The
  cost grows with the tree's height (11 pages at 200,000 records, 20 at
  1,000,000), not with the file.
- **The net edits are cheap where they are small.** The walk over the
  touched ranges takes 0.06 to 0.17 ms for a commit and 17 to 34 ms for
  1,000 records. It is about 3 µs a net edit in op73's shape: 0.6 s for
  200,000.
- **A large entry is applied many times by the store.** `Store::append`
  begins an entry's reservation at 8 pages and doubles it each time the
  unit runs short, applying the entry again. The 1,000-record entry was
  applied 9 times: 486 ms against 360 ms for the draft's own 1,000
  batches. The draft knows the pages its batches wrote, and the net
  edits' `entry_bound`, either of which could be the first reservation.
  That is outside the draft:
  [#1614](https://github.com/OpenMaker-Dev/openmaker/issues/1614).
- **Putting a record whole costs five times what changes.** op73's shape
  with each record put whole took 24.3 s for 200,000 records. With the
  changed cell alone it took 4.4 s: the same net edits, 200,000 puts. A
  put of a record replaces its subtree and puts its nine nodes again
  through `tree::apply`, at about 20 µs a put. So the store engine's
  transaction will have to put, of a subtree an operation replaces whole
  (a commit's record, field work's record), only the nodes that differ
  from the draft's. That is for the pull request that runs operations on
  a draft.
- **op73's shape at 200,000 records**: 4.4 s for the draft's batches. The
  file engine's whole op73 of `Length ( Name )` at 200,000 records takes
  4.6 s ([field-work-on-the-transaction.md](field-work-on-the-transaction.md)).
  The store engine will add that op73's calculations and the entry's
  application, about the draft's batches again once its reservation is
  sized. It saves the file engine's save. That is about twice the file
  engine's time, not the 1.2 times #1600 expected.
- **The entry's bound is reached at 200,000 records.** One entry's
  16 MiB is passed at about 195,000 changed cells of this file: op73 on a
  table of that size needs PR 7's groups. The walk refuses as it passes
  the bound (0.6 to 0.8 s here); a caller with a lower bound refuses
  before the work (`Bounds::check`).
- **Memory** is the draft's pages: 57 to 169 MB above (16 KiB each).
  Nothing of the file is held beyond the page cache. The process stayed
  at 409 to 563 MB, the page cache and the pages waiting for a checkpoint
  included.

## Limits

- The writes are a commit's and op73's shape, not their exact writes; no
  operation of the server runs on a draft yet.
- No profiler was available (the kernel's `perf_event_paranoid` is 4).
  The cost of a put is inferred from the two variants of op73's shape, not
  measured inside `tree::apply`.
- One run at 1,000,000 records, two at 200,000; flush outliers are the
  shared disk's and were not studied.
