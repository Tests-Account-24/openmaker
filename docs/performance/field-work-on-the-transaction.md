# op73's field work through the operations' transaction

Baseline: `main` at `0ffc1a3ab` with the measurement harnesses and the
field-work oracle (`engine::field_work_timings`, `engine::commit_timings`,
test code only, as at the head). Changed: the branch of
[#808](https://github.com/OpenMaker-Dev/openmaker/issues/808), op73's field
work and the deferred work at opening read and written through the
operations' transaction (`engine::field_work`), at `f38e52013`, after the
transaction's record of the paths it wrote was made an ordered, bounded
structure (`b9b0c3276`, the review of
[#1513](https://github.com/OpenMaker-Dev/openmaker/pull/1513), P1); and,
for two rows, the branch before that change (`133f8f733`). Measured
2026-12-14, `main` and the head run for run.

The question is what op73 costs inside the file engine, under the file's
write lock, once its records are read in pages of a listing and each
changed record is written through the transaction, its container data read
from a loan of the library and stored from a savepoint per record, rather
than the store's tree edited in place; and what a commit, which records its
writes the same way, costs.

## Reproduce

```sh
cargo test --locked --release -j 4 -p om-server --lib --test view_timings --no-run   # LIB, VT
cap() { systemd-run --user --scope -q -p MemoryMax=8G -p MemorySwapMax=0 "$@"; }
step() { cap env OM_TIMING_FILE=$PWD/target/m/$1/Tasks.fmp12 "${@:2}" "$VT" --ignored --nocapture --exact engines; }
work() { cap env OM_FIELD_WORK_FILE=$PWD/target/m/$1/Tasks.fmp12 "${@:2}" "$LIB" --ignored --nocapture --exact \
  engine::field_work_timings::field_work_timings; }
counts() { cap env OM_FIELD_WORK_FILE=$PWD/target/m/p/Tasks.fmp12 OM_FIELD_WORK_COUNTS=$1 "$LIB" --ignored \
  --nocapture --exact engine::field_work_timings::member_count_timings; }
commits() { cap env OM_COMMIT_FILE=$PWD/target/m/$1/Tasks.fmp12 "${@:2}" "$LIB" --ignored --nocapture --exact \
  engine::commit_timings::commit_timings; }
# each three times, on each build in turn
work p OM_FIELD_WORK_PHOTOS=10000 OM_FIELD_WORK_TYPE=6 OM_FIELD_WORK_FORMULA=Photo OM_FIELD_WORK_DELETE=1
work p OM_FIELD_WORK_PHOTOS=30000 OM_FIELD_WORK_TYPE=6 OM_FIELD_WORK_FORMULA=Photo OM_FIELD_WORK_DELETE=1
counts 10000; counts 20000
work p OM_FIELD_WORK_PHOTOS=2000 OM_FIELD_WORK_TYPE=6 \
  'OM_FIELD_WORK_FORMULA=Base64Decode ( Base64Encode ( Name ) ; Name & ".txt" )'      # and 10000
work p OM_FIELD_WORK_PHOTOS=10000
step a OM_TIMING_STEP=generate OM_TIMING_RECORDS=200000; step a OM_TIMING_STEP=index
work a; work a OM_FIELD_WORK_INDEXED=1; work a OM_FIELD_WORK_BUILD=1,2,3,6,7; work a OM_FIELD_WORK_TO_DATE=1
work a OM_FIELD_WORK_INDEXED=1 OM_FIELD_WORK_AT_OPENING=1
commits a OM_COMMIT_RUNS=3 OM_COMMIT_BATCH=1000 OM_COMMIT_DELETIONS=50000
step b OM_TIMING_STEP=generate OM_TIMING_RECORDS=1000000; step b OM_TIMING_STEP=index
work b; work b OM_FIELD_WORK_INDEXED=1
work b OM_FIELD_WORK_INDEXED=1 OM_FIELD_WORK_TEXT=1 'OM_FIELD_WORK_FORMULA=Name & "!"'
rm -rf target/m
```

## Method

- **The files** are those `tests/view_timings.rs`'s `engines` step generates
  and indexes ([store-engine-file.md](store-engine-file.md), "Hosting on the
  store engine"): the Tasks fixture with one table of 200,000 or 1,000,000
  records, eight 64-byte text cells each, and the value indexes of Name and
  Creator stored; and, for container data, the Tasks fixture with 2,000 to
  30,000 records, each with a photo of its own (a small PNG with the
  record's id after it, a member of Tasks' library each), which the harness
  writes itself (`OM_FIELD_WORK_PHOTOS`).
- **The field-work harness** loads a file as the file engine does
  (`Store::load`), uploads a change of Tasks' field catalog as FileMaker Pro
  does (op13, untimed), and runs op73 through `engine::run`, timed from the
  transaction's start until its save would write the file: the operation,
  the derived state settled and the accounts followed. Nothing is saved.
  The changes: a stored calculation added, its result a number, text or
  container (`OM_FIELD_WORK_TYPE`), with a value index or not, and deleted
  again (`OM_FIELD_WORK_DELETE`, a second op73 timed); value and word
  indexes built for Name, Count, Due, Creator and Code
  (`OM_FIELD_WORK_BUILD`); Count converted to a date
  (`OM_FIELD_WORK_TO_DATE`); or the work finished as at opening,
  `FinishDeferredWork` in place of op73 (`OM_FIELD_WORK_AT_OPENING`).
  `member_count_timings` writes the reference and modification counts of
  every member of the photos' library, two leaves each, in one
  transaction, and times the writes alone.
- **The environment** op73 draws from was the host's in the first pass and
  is seeded since (a fixed clock, a counter for its random source), so that
  both builds store new container data under the same ids; the rows of
  container data a calculation makes were run again seeded.
- **The commit harness** runs op70 commits as `FileEngine::submit` runs
  them, timed the same way: one record's Name changed and one record
  deleted (the median of three), then one commit of 1,000 records' Names
  and one of 50,000 deletions, each once.
- Each run prints a SHA-256 of the whole tree it left (every node in key
  order with its depth, key, kind and value), its marks and its bases: the
  same on both builds in every run of every row, but the unseeded runs that
  stored new container data, whose ids the host drew.
- **The machine:** an Intel Xeon Gold 6134 (16 threads) virtual machine with
  50 GB of memory, shared with other work; release builds of Rust 1.100.1,
  one run at a time, each a process of its own under an 8 GB cap. The peak
  is the resident memory during the operation above the resident memory
  before it (`/proc/self/clear_refs`, `VmHWM`); each build's runs of a row
  vary by 1 MB at most.

## Results

Times in ms, three runs a row in the order run, `main`'s and the head's
alternating.

### What the review measured

| | records | before the change | `main` | head | peak `main` / head |
|---|---:|---:|---|---|---|
| op73 adding `Copy = Photo` (one more reference to each record's photo) | 10,000 | 18,522 | 355, 380, 366 | 397, 399, 382 | +39 / +38 MB |
| op73 deleting it | 10,000 | 20,749 | 228, 247, 240 | 264, 248, 258 | +3 / +3 MB |
| op73 adding `Copy = Photo` | 30,000 | | 1,207, 1,234, 1,185 | 1,221, 1,255, 1,237 | +123 / +121 MB |
| op73 deleting it | 30,000 | | 771, 805, 757 | 798, 802, 831 | +9 / +9 MB |
| members' counts written in one transaction, 20,000 leaves | 10,000 members | 14,918 | 71.2, 71.5, 75.2 | 72.9, 74.5, 72.1 | |
| the same, 40,000 leaves | 20,000 members | | 177, 159, 151 | 145, 170, 148 | |

"Before the change" is `133f8f733`, one run each, then 18,584 and 18,414
ms for the first row under the profiler. Load average 1.0 to 1.5.

### Container data a calculation makes, new for every record

| op73 adding `Base64Decode ( Base64Encode ( Name ) ; Name & ".txt" )` | records | `main` | head | peak `main` / head |
|---|---:|---|---|---|
| seeded | 2,000 | 3,499, 3,111, 3,360 | 144, 142, 144 | +2,026 / +15 MB |
| seeded | 10,000 | stopped by the 8 GB cap | 912 | / +65 MB |
| unseeded | 2,000 | 3,544, 3,192, 3,150 | 141, 141, 142 | +2,026 / +15 MB |
| unseeded | 10,000 | stopped by the 8 GB cap, three times | 1,044, 957, 947 | / +65 MB |

The seeded runs at 2,000 records left the same tree on both builds.

### The baseline's rows

| op73 adding | records | `main` | head | peak `main` / head |
|---|---:|---|---|---|
| `Length ( Name )` | 200,000 | 4,627, 4,394, 4,923 | 4,564, 4,536, 4,560 | +386 / +380 MB |
| the same, with a value index (one key) | 200,000 | 4,877, 4,764, 4,925 | 4,942, 4,756, 4,851 | +386 / +380 MB |
| `Length ( Photo )`, a photo of its own in every record | 10,000 | 151.2, 165.8, 161.5 | 174.5, 151.6, 157.4 | +2 / +2 MB |
| `Length ( Name )` | 1,000,000 | 24,688, 25,474, 25,933 | 27,579, 25,100, 26,443 | +1,921 / +1,888 MB |
| the same, with a value index (one key) | 1,000,000 | 28,703, 26,530, 26,837 | 30,239, 24,925, 25,907 | +1,922 / +1,889 MB |
| `Name & "!"`, with a value index of a key for each record | 1,000,000 | 28,416, 27,371, 28,432 | 27,389, 27,180, 25,977 | +2,687 / +2,651 MB |

Load average 1.1 to 1.6 at 200,000 records and on the photos; 2.4 to 14.0
at 1,000,000 records, while another lane's tests ran on the machine.

### Rows the review found a little over `main`'s

| | records | `main` | head | peak `main` / head |
|---|---:|---|---|---|
| op73, value and word indexes built for five fields (ten indexes) | 200,000 | 5,323, 5,355, 5,360 | 5,726, 5,493, 5,372 | +456 / +456 MB |
| op73, Count converted to a date | 200,000 | 5,232, 5,103, 5,092 | 5,594, 5,284, 5,296 | +371 / +364 MB |
| the deferred work at opening, a calculation with a value index added | 200,000 | 4,920, 4,765, 4,683 | 4,719, 4,728, 4,685 | +386 / +380 MB |

### Commits

On the file of 200,000 records, after its indexes were stored:

| | `main` | head |
|---|---|---|
| one record's Name changed (median of three, three runs) | 1.035, 1.030, 1.011 | 1.023, 1.038, 1.007 |
| one record deleted (the same) | 3.137, 3.220, 2.981 | 3.062, 3.022, 3.093 |
| 1,000 records' Names changed in one commit | 468, 450, 442 | 457, 477, 459 |
| 50,000 records deleted in one commit | 94,216, 94,378, 91,932 | 93,565, 92,881, 92,892 |

## Where the time goes

**The record of written paths.** Before `b9b0c3276` every write looked
through every path the transaction had kept, twice, once for a path above
it and once for its siblings, and a library member's two count leaves never
filled a parent, so the list grew with every member: op73 over 10,000
photos kept some 20,000 paths, and its time grew with their square. The
profile of that build (`perf`, op73 adding `Copy = Photo` over 10,000
photos, 18.4 s) put 95 % of the samples in `Transaction::wrote` and the
`memcmp` it calls to compare paths, and nothing else over 0.4 %. The
review's micro-benchmark wrote 10,000 leaves and found 3 s; this one wrote
20,000, four times the comparisons, and found 14.9 s; op73 wrote those and
the records besides. The change keeps the paths in path order with a count
of those beneath each ancestor: a write looks up its path's prefixes, and
at most 1,024 paths are kept. The build after it differs from the one
before in that alone, and its op73 takes `main`'s time again.

**What is left over `main`'s.** Run for run, op73 and the commits take
`main`'s time within a few percent, and the peak is at or under `main`'s in
every row. The rows where the head is a little slower, by 3 to 8 % of the
medians (`Copy = Photo` at 10,000 photos, the indexes built, Count
converted to a date), are those that read or rewrite every record: the head
reads each page of 512 records as owned copies of a listing, and writes
each changed record through the transaction, where `main` read the record
in the tree and changed it there, so it copies each record once more. The
store engine reads owned pages in any case, so this is the cost of the
shape it needs. The review's peak for ten indexes (+1,903 against +1,707
MB) is not reproduced by the indexes built here, whose peak is the same on
both builds; its own setup was not repeated. The deferred work at opening
took `main`'s time here; the review's +12 % was within its noise.

**Container data a calculation makes, much faster than on `main`.** For
each record whose result is new data, `main`'s store journaled a copy of
every library node the store would touch (`library::StorePlan::keys`): for
a new member, the library's whole header, with its list of members and its
index of MD5s, which grows with every member stored. So each record copied
a header as large as the members stored before it, and op73's time and
memory grew with the square of the records: 2 GB at 2,000 records, past the
8 GB cap at 10,000. The head writes, from each record's savepoint, the
entries a store changes (`library::store_changes`), and its journal keeps
only those. It does not do less: the seeded runs leave the same tree on
both builds, and the field-work oracle's aimed steps that store new data a
later record names and that draw a UUID per record while reading container
data are equal to `main`'s over 20,000 seeds.

**What remains in memory, on both:** the journal's copy of each changed
record (about 1.9 KB a record here), the new cells, and, for an index of a
key for each record, the index built whole (about 730 MB at 1,000,000
records, [#1525](https://github.com/OpenMaker-Dev/openmaker/issues/1525)).
A commit of 50,000 deletions takes 93 s on both builds, as each deletion
moves the table's record list
([#731](https://github.com/OpenMaker-Dev/openmaker/issues/731)).
