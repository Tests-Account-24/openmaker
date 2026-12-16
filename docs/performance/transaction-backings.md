# The operations' transaction over a backing

[#1600](https://github.com/OpenMaker-Dev/openmaker/issues/1600)'s second
step puts the operations' transaction (`engine::Transaction`) over a backing
(`engine::backing`): the file engine's store and journal, or the store
engine's draft over a version of a page store (`engine::backing::store`). Two
questions: does the file engine cost what it cost before, and what does the
store engine's backing cost for the same operations. And, for the tests, what
running every operation again on the store engine's backing (the shadow,
`engine::shadow`) costs a suite.

## The file engine before and after

`main` at `c9d11ca5c` against the branch at `becaebff0` (that `main` merged
in), release builds of each, run in turn, twice, on the same two files.

```sh
cargo test --release --locked -j 4 -p om-server --lib --test view_timings --no-run   # on each side
LIB=target/release/build/om-server/<hash>/out/om_server-<hash>                       # copied aside per side
VT=target/release/build/om-server/<hash>/out/view_timings-<hash>
cap() { systemd-run --user --scope -q -p MemoryMax=8G -p MemorySwapMax=0 "$@"; }
for dir in a:200000 b:1000000; do                      # the files, once
  cap env OM_TIMING_FILE=$PWD/target/m/${dir%%:*}/Tasks.fmp12 OM_TIMING_STEP=generate \
    OM_TIMING_RECORDS=${dir##*:} "$VT" --ignored --nocapture --exact engines   # then OM_TIMING_STEP=index
done
cap /usr/bin/time -f "maxrss %M KB" env OM_COMMIT_FILE=$PWD/target/m/a/Tasks.fmp12 OM_COMMIT_RUNS=5 \
  OM_COMMIT_BATCH=1000 "$LIB" --ignored --nocapture --exact engine::commit_timings::commit_timings
cap /usr/bin/time -f "maxrss %M KB" env OM_FIELD_WORK_FILE=$PWD/target/m/a/Tasks.fmp12 \
  "$LIB" --ignored --nocapture --exact engine::field_work_timings::field_work_timings
# and the same with target/m/b; main's and the branch's in turn, twice
rm -rf target/m
```

- **The files** are those of
  [commit-records-on-the-transaction.md](commit-records-on-the-transaction.md):
  the Tasks fixture with one table of 200,000 or 1,000,000 records, eight
  64-byte text cells each, Creator holding `Admin` in nine records of ten,
  Name's and Creator's value indexes stored: 131.2 MB and 655.8 MB.
- **The harnesses**: `engine::commit_timings` (one record's Name changed,
  one new record, one record deleted, each a warm-up and five timed, the
  median reported; then 1,000 records' Names in one commit) and
  `engine::field_work_timings` (a stored calculation `Length ( Name )`
  added by op13, untimed, then op73 computing it, timed, with the peak
  memory during it above the resident memory before). Peak memory of the
  whole process from `time -f %M`.
- **The machine**: the 16-thread Xeon Gold 6134 VM of the other notes,
  50 GB of memory, ext4, shared with other work; load averages 1.1 to 1.9
  at the starts; each run a process of its own under an 8 GB cap.

Each cell is main's two runs, then the branch's two runs; the ratio is of
the means.

| | main | branch | branch/main |
|---|---:|---:|---:|
| 200,000: one record's Name changed (median of 5) | 0.960, 1.030 ms | 0.945, 0.968 ms | 0.96 |
| 200,000: one new record | 1.280, 1.293 ms | 1.171, 1.243 ms | 0.94 |
| 200,000: one record deleted | 2.801, 3.225 ms | 2.865, 2.948 ms | 0.97 |
| 200,000: 1,000 records' Names in one commit | 464.2, 507.4 ms | 472.7, 497.0 ms | 1.00 |
| 200,000: the commit harness's peak memory | 697.7, 696.7 MB | 698.4, 697.8 MB | 1.00 |
| 200,000: op73 | 4,712.0, 4,708.5 ms | 4,649.5, 4,575.9 ms | 0.98 |
| 200,000: op73's peak above before | 380, 379 MB | 379, 380 MB | 1.00 |
| 1,000,000: one record's Name changed | 6.741, 7.797 ms | 6.988, 7.725 ms | 1.01 |
| 1,000,000: one new record | 6.198, 6.431 ms | 6.026, 6.148 ms | 0.96 |
| 1,000,000: one record deleted | 7.368, 7.155 ms | 7.097, 7.234 ms | 0.99 |
| 1,000,000: 1,000 records' Names in one commit | 3,338.1, 3,837.6 ms | 3,432.7, 3,891.4 ms | 1.02 |
| 1,000,000: the commit harness's peak memory | 3,464.3, 3,463.8 MB | 3,464.3, 3,463.8 MB | 1.00 |
| 1,000,000: op73 | 23,519.6, 23,870.0 ms | 25,117.1, 24,071.8 ms | 1.04 |
| 1,000,000: op73's peak above before | 1,888, 1,888 MB | 1,888, 1,888 MB | 1.00 |

Both builds left the same tree, marks and bases in every run (the
harnesses' SHA-256s: `b7c31b68` and `90795c66` after the commits,
`7a7109d6` and `1994a19a` after op73, four runs each). The largest
difference, op73 at 1,000,000 records, is 6.8% in the first round and
0.8% in the second. A release build holds the file engine's backing alone:
the store engine's backing and the shadow are compiled in tests and debug
builds only.

## The file engine after the refusal before logging

[#1600](https://github.com/OpenMaker-Dev/openmaker/issues/1600)'s third step
([#1838](https://github.com/OpenMaker-Dev/openmaker/pull/1838)) changes the file engine's path in three
places: every read of the transaction notes a read that failed, a write's
error is a `WriteError`, and an operation's end asks whether its
transaction met a failed read. The same harnesses and files as above,
`main` at `5802470c8` against the branch at `4ede3da27`, release builds,
main and the branch in turn, twice, at load averages of 13 to 23 (the
machine shared with other work), so the timings are noisier than above:

| | main | branch | branch/main |
|---|---:|---:|---:|
| 200,000: one record's Name changed (median of 5) | 0.997, 1.085 ms | 1.084, 1.299 ms | 1.14 |
| 200,000: one new record | 1.184, 1.198 ms | 1.272, 1.203 ms | 1.04 |
| 200,000: one record deleted | 3.409, 3.716 ms | 4.271, 4.135 ms | 1.18 |
| 200,000: 1,000 records' Names in one commit | 513.8, 530.5 ms | 650.6, 555.5 ms | 1.15 |
| 200,000: the commit harness's peak memory | 698.2, 698.2 MB | 698.4, 698.6 MB | 1.00 |
| 200,000: op73 | 4,770.8, 5,310.4 ms | 4,931.2, 5,363.1 ms | 1.02 |
| 200,000: op73's peak above before | 380.0, 380.0 MB | 381.0, 380.0 MB | 1.00 |
| 1,000,000: one record's Name changed (median of 5) | 10.736, 10.122 ms | 8.837, 9.609 ms | 0.88 |
| 1,000,000: one new record | 6.273, 6.359 ms | 5.999, 6.303 ms | 0.97 |
| 1,000,000: one record deleted | 8.136, 7.962 ms | 8.108, 10.045 ms | 1.13 |
| 1,000,000: 1,000 records' Names in one commit | 5,767.6, 5,137.9 ms | 5,025.4, 5,304.8 ms | 0.95 |
| 1,000,000: the commit harness's peak memory | 3,464.4, 3,464.4 MB | 3,464.7, 3,464.5 MB | 1.00 |
| 1,000,000: op73 | 29,355.4, 25,014.1 ms | 25,578.0, 26,276.6 ms | 0.95 |
| 1,000,000: op73's peak above before | 1,889.0, 1,889.0 MB | 1,889.0, 1,888.0 MB | 1.00 |

Both builds left the same trees, marks and bases in every run (the same
SHA-256s as above: `b7c31b68` and `90795c66` after the commits,
`7a7109d6` and `1994a19a` after op73). The 200,000-record commit rows
were run again four times each, in turn, at load averages of 13 to 16: one
record's Name 1.225 ms on main against 1.088 ms (0.89), one new record
1.189 against 1.216 ms (1.02), one record deleted 3.410 against 3.593 ms
(1.05), 1,000 records' Names 552.3 against 523.6 ms (0.95). None of the
differences holds from one round to the next.

## The store engine's backing against the file engine's

`engine::backing_timings`, a release build of
[#1838](https://github.com/OpenMaker-Dev/openmaker/pull/1838) with the
harness's intervals separated
([#1849](https://github.com/OpenMaker-Dev/openmaker/issues/1849)), on the
200,000-record file above, each run a process of its own under an 8 GB
cap, load averages 5.4 to 8.9 at the starts.

```sh
cap /usr/bin/time -f "maxrss %M KB" env OM_BACKING_FILE=$PWD/target/m/a/Tasks.fmp12 \
  OM_BACKING_FOLDER=$PWD/target/m/store OM_BACKING_BATCH=1000 \
  "$LIB" --ignored --nocapture --exact engine::backing_timings::backing_timings
rm -rf target/m/store   # then OM_BACKING_BATCH=50000 OM_BACKING_DELETIONS=50000, then OM_BACKING_OP73=1
```

- **The store**: the file imported into a store folder on disk as the store
  engine hosts a file (`StoreFolder::hold`, a 256 MiB page cache): 224 MB
  on disk, 5.5 s. The store backing's draft reads beneath its own pages
  from that page file.
- **Each operation** runs on the store backing, then on the file backing,
  as `FileEngine::submit` runs it to the point its save would write,
  nothing saved. Each store run starts from the imported version with the
  state beside the tree its last run left (its verified-index marks and
  kept counts), as the file engine keeps its own; the file engine keeps
  each change in memory. So each store run measures its operation, not a
  sequence of stored changes.
- **Reported** for the store backing: the batches applied to its draft
  during the run and how many a read made, the time in them, the time its
  writes took finding their edits (the reads of the nodes they replace;
  the batches those reads made apart), the rest of the run, and then the
  net edits (`Draft::edits`), timed apart. The writes still waiting when
  the run ends are applied by the net edits, as one batch: its time is
  counted in the net edits alone, and given beside them.
- **The 1,000,000-record file** was not measured on the store backing: its
  page file would be about 1.1 GB, past the 1 GB a measurement here may
  write.

| 200,000 records | File backing | Store backing | Batches in the run (by reads) | In those batches | Writes' edits | Rest | Net edits, the batch they apply among them |
|---|---:|---:|---:|---:|---:|---:|---:|
| One record's Name, 5 timed, two runs | 0.95 to 1.50 ms | 1.11 to 1.49 ms | 0 | 0 | 0.06 to 0.08 ms | 1.04 to 1.41 ms | 0.74 to 0.82 ms, its batch of 5 edits 0.55 to 0.61 ms; 5 edits, 411 to 416 bytes |
| One record, the warm-up (each index checked against every record), two runs | 674, 684 ms | 2,095, 2,162 ms | 0 | 0 | 0.09 ms | 2,094, 2,162 ms | 0.84, 0.86 ms, its batch 0.64, 0.66 ms |
| 1,000 records' Names | 602 ms | 630 ms | 2 (2) | 1.04 ms | 23 ms | 606 ms | 280 ms, its batch of 4,990 edits 206 ms; 5,000 edits, 386,401 bytes |
| 50,000 records' Names | 33.1 s | 51.7 s | 106 (91) | 3.80 s | 1.74 s | 46.2 s | 0.86 s, its batch of 3,785 edits 0.14 s; 250,000 edits, 19.8 MB |
| 50,000 records deleted | 122.5 s | 135.2 s | 45,022 (45,022) | 25.95 s | 6.23 s | 103.0 s | 0.53 s, its batch of 56 edits 1.5 ms; 105,104 edits, 8.8 MB |
| op73, `Length ( Name )` added | 4.79 s | 14.59 s | 391 (390) | 4.29 s | 2.60 s | 7.69 s | 0.80 s, no batch left to apply; 400,007 edits, 9.2 MB |

Peak memory above the resident memory before: none to 29 MB on the file
backing for the commits, on the store backing 89 MB for the first
record's checks and 223 MB for the 50,000 records' Names; op73 173 MB on
the file backing and 260 MB on the store backing.

What the numbers say:

- **One record** costs the store backing what it costs the file engine,
  about 1 ms, with no batch in the run: its one batch of 5 edits, 0.55 to
  0.61 ms, is applied by the net edits, which take 0.74 to 0.82 ms with
  it; then come an entry's append and flush (PR 1's
  [store-draft.md](store-draft.md): about 0.5 and 1 to 1.6 ms).
- **The batches do not dominate.** Counted where they are applied, the
  net edits' own included, they are 23% of the 1,000-record commit with
  its net edits, 7% of the 50,000-record one, 19% of the deletions and 28%
  of op73. The largest share is the rest: the operation's own reads, through
  pages, of records and index entries the file engine reads from its tree
  in memory. Deferring the pages' hashes (a draft page named by its
  number alone, hashed only if an entry ever had to name it, since nothing
  but the draft reads its pages) would take the SHA-256 of each 16 KiB
  page a batch writes out of the batches, about 40 µs a page on this
  machine (it has no SHA instructions); a one-edit batch here writes the
  four or five pages from the root to the leaf. It needs `tree::apply` and
  `om_store::page` to build a page with a hash given to them, and the
  draft's page lookups and the net edits' walk to tell a draft's pages by
  number. Not built.
- **The deletions** make a batch for nearly every record: each record's
  deletion moves it out of Creator's index entry `Admin`, which nine
  records of ten share, and reads that entry while the previous
  deletion's rewrite of it waits.
- **op73** makes a batch for each page of 512 records it reads, as its
  writes of the page before wait beneath the records node it lists.
- **One entry's bounds**: the 50,000 records' Names make 19.8 MB of net
  edits, past one entry's 16 MiB payload, which the store engine will
  have to refuse before it logs, or split (#1600's next steps).

## The shadow's cost to a suite

`cargo test --locked -j 4 --no-fail-fast -p om-server`, the test binaries
built first, three pairs of runs, each pair on the same binaries of one
head, with the shadow on (while it was on by default in om-server's own
tests) and off (`OM_STORE_SHADOW=0`), on the same machine, load averages
1.1 to 6.4 at the ends:

| Head | Shadow on | Shadow off | Ratio |
|---|---:|---:|---:|
| `fefd33701` (the twin's tree compared whole after each operation) | 279 s | 139 s | 2.0 |
| `4d4a2916a` (compared where either backing changed it; made again only when the file engine's tree changed) | 293 s | 140 s | 2.1 |
| the lock table's calls replayed rather than the table copied, before the three reads answered above waiting writes | 266 s | 141 s | 1.9 |

The extra time is in two places:
- `tests/session.rs`, 39 s off and 133 s on, all of it in one test
  (`bounds_the_notifications_waiting_for_a_quiet_client`): one server
  script's commit of 50,000 new records on a table of a few. Each record's
  check before its write (`records::record_refusal`, whose
  `derived::value_on_path` asks whether the table's records node holds a
  value in pieces) reads the records node's first page of children while
  the records before it wait to be applied, and the page is not full, so
  each record's write is applied alone: 50,100 batches of one edit, 42 to
  46 s of the twin's 94 to 134 s in a debug build.
- The unit tests, 68 s off and 97 to 118 s on: the field-work fault tests
  run every failed read on both backings.

Past the 1.5 times it was to stay within to be on by default, the shadow is
on only with `OM_STORE_SHADOW` set, in every suite.
