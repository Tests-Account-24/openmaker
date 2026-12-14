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

`OM_DRAFT_OP73=cell` runs op73's shape with the changed cell alone put,
`OM_DRAFT_OP73=savepoint` with a savepoint per record, and
`OM_DRAFT_SCATTERED=1000,2050` k one-cell changes spread over the table.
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

At the head of review round 1 (`c764f066f`): pages released when no live
version reaches them, and the net edits found by a walk that skips what
the two versions share and compares items where their pages hold them.
Release builds, Rust 1.100.1, each run a process under an 8 GB cap, load 1.5
to 8.3 at the starts; one run of each file, and a second at 200,000 for
op73's cell shape.

| | 200,000 records | 1,000,000 records |
|---|---:|---:|
| Import (entries, then a checkpoint) | 36.9, 45.5 s | 283.8 s |
| **One record: the batches** | 1.34 to 1.73 ms | 3.41 to 3.61 ms (warm-up 4.37) |
| One record: the reads before them | 0.09 to 0.22 ms | 0.38 to 0.54 ms |
| One record: the draft's pages | 9 to 11 (144 to 176 KB) | 18 to 19 (288 to 304 KB) |
| One record: the net edits' walk | 0.21 to 0.25 ms (4 edits, 567 bytes) | 0.26 to 0.32 ms (4 edits, 567 bytes) |
| One record: the append, reservation not extended | 0.39 to 0.50 ms | 0.49 to 0.53 ms (warm-up 1.42, extended once) |
| One record: the flush | 1.46 to 1.64 ms; 6.5 to 22.7 ms in 8 of 12, warm-ups included | 0.94 to 1.38 ms; 6.7 and 29 ms in 2 of 6, the warm-up included |
| 1,000 records: the reads and batches | 347, 366 ms | 685 ms |
| 1,000 records: the draft's pages | 1,325 (20 MB) | 2,286 (35 MB) |
| 1,000 records: the net edits' walk | 49, 55 ms (1,585 edits, 180,570 bytes) | 78 ms (3,982 edits, 539,325 bytes) |
| 1,000 records: the append | 506, 553 ms (reservation extended 8 times) | 1,052 ms (extended 9 times) |
| 1,000 records: the flush | 34, 38 ms | 62 ms |
| op73's shape, the changed cell alone, batches of 512 | 4.3 s (slowest batch 20 ms), 9,652 pages (150 MB) | |
| op73's shape, a savepoint per record (a mark, one batch, the mark dropped) | 39.7 s, 199 µs a record; 7,862 pages held at the end and at most; resident 371 MB before and after | |
| op73's shape: its net edits | 787 ms (200,000 edits); against one entry's bounds refused at 16,777,296 bytes | |

The 1,000-record rows do not do the same index work at the two sizes. The
example moves each record between two of Name's index entries, taken from a
sample of every 997th entry: 1,003 entries at 1,000,000 records, a fresh one
for each of the 1,000 records, but 201 at 200,000, so from the 202nd record
on it comes back to an entry it has already moved and no posting moves (1,585
net edits against 3,982). At 200,000 records those rows therefore measure
about a fifth of a 1,000-record commit's index moves; the one-record rows and
the scattered changes below are not affected.

**Scattered changes**: k batches of one cell each, spread evenly over the
table; the net edits unbounded.

| k | 200,000 records: a batch | pages held | net edits | items compared | 1,000,000 records: a batch | pages held | net edits | items compared |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1,000 | 215 µs | 1,047 | 41 ms | 461,392 | 277 µs | 1,168 | 56 ms | 460,962 |
| 2,050 | 214 µs | 2,097 | 89 ms | 945,850 | 266 µs | 2,220 | 99 ms | 946,176 |
| 10,000 | 211 µs | 7,840 | 305 ms | 3,595,134 | 274 µs | 10,170 | 416 ms | 4,613,064 |
| 40,000 / 50,000 | 197 µs | 7,862 | 387 ms | 3,600,094 | 287 µs | 39,174 | 3,674 ms | 17,995,286 |

The same on the head of review round 0 (`641b759fc`), where the walk read
the key ranges the batches touched and joined neighbouring ranges past
4,096 (the review's figures, on a synthetic table of the same shape):
2,040 changes at 1,000,000 records 30.8 ms, 2,050 changes 4,280 ms. On the
first head of round 1 (`a5c999403`), which read every item of a changed
leaf whole: one record 0.68 to 0.85 ms, 1,000 records 176 and 340 ms,
scattered 1,000 / 2,050 / 10,000 / 50,000 at 1,000,000 records 131 / 255 /
1,163 / 6,542 ms.

## What the numbers say

- **A commit's cost holds.** One changed record at 1,000,000 records costs
  about 5 to 6 ms in all:
  - about 4 ms for the reads, the batches and the net edits;
  - 0.5 ms for the append;
  - about 1 to 1.6 ms for the flush, with frequent outliers of 6 to
    29 ms on this shared disk, not studied.

  The pages written are 18 to 19 for the draft and as many for the entry.
  The file engine takes 6.5 ms inside the engine
  ([commit-records-on-the-transaction.md](commit-records-on-the-transaction.md)),
  and about 3 s with its save of the 655.8 MB file (#1600's baseline).
  The cost grows with the tree's height, not with the file.
- **The net edits cost what changed, with no cliff.** The walk compares
  the items of every leaf the draft changed against those of the leaf of V
  it replaced, about 460 items a changed leaf here, at 0.09 µs an item at
  200,000 records and 0.12 to 0.2 µs at 1,000,000. It grows linearly with
  the changed leaves until every leaf has changed, and then stays at both
  versions' leaves (10,000 and 40,000 changes at 200,000 records). There
  is no step at 2,048, nor anywhere else. For a few scattered changes it
  costs more than the round-0 walk did below its cliff (99 against 31 ms
  for about 2,050 at 1,000,000 records), since it compares whole leaves
  where that one compared touched keys; past that cliff it costs a
  fortieth.
- **A draft holds what its live versions reach.** op73's shape with a
  savepoint per record keeps 7,862 pages at most, the leaves the present
  version changed and their index pages, at flat resident memory. Before
  round 1 the reviewer's run of it passed 7.2 GB at 140,000 records and
  was stopped by the 8 GB cap. 40,000 scattered batches hold 7,862 pages
  at 200,000 records, as 10,000 do: what the last version reaches.
- **A batch of one edit costs 197 to 221 µs at 200,000 records and 265 to
  287 µs at 1,000,000.** It writes and hashes one page path, three or four
  pages. A savepoint per record of op73's shape costs about that a record:
  39.7 s for 200,000 records, against 4.3 s in batches of 512. What it
  means for a commit's transaction, and why deferring the hashes is not a
  small change, is on #1600.
- **A large entry is applied many times by the store.** `Store::append`
  begins an entry's reservation at 8 pages and doubles it each time the
  unit runs short, applying the entry again: 9 or 10 times for the
  1,000-record entries, 506 to 1,052 ms against 347 to 685 ms for the
  draft's own 1,000 batches. That is outside the draft:
  [#1614](https://github.com/OpenMaker-Dev/openmaker/issues/1614).
- **Putting a record whole costs five times what changes** (round 0:
  24.3 s for op73's shape with each record put whole, 4.4 s with the
  changed cell alone, the same net edits). So the store engine's
  transaction will have to put, of a subtree an operation replaces whole,
  only the nodes that differ from the draft's (#1600).
- **The entry's bound is reached at 200,000 records.** One entry's
  16 MiB is passed at about 195,000 changed cells of this file: op73 on a
  table of that size needs PR 7's groups. The walk refuses as it passes
  the bound; a caller with a lower bound refuses before the work
  (`Bounds::check`).

## Limits

- The writes are a commit's and op73's shape, not their exact writes; no
  operation of the server runs on a draft yet.
- No profiler was available (the kernel's `perf_event_paranoid` is 4).
  The cost of a put is inferred from the variants of op73's shape, not
  measured inside `tree::apply`, and how much of a batch's cost is hashing
  is not measured.
- One run at 1,000,000 records, two at 200,000 for each head; flush
  outliers are the shared disk's and were not studied.
