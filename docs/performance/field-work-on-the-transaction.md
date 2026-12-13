# op73's field work through the operations' transaction

Baseline: `main` at `0b2e50c83` with the measurement harness and the
field-work oracle (`engine::field_work_timings`, test code only; the harness
as at `a8f9d6d12`). Changed: the branch of
[#808](https://github.com/OpenMaker-Dev/openmaker/issues/808), op73's field
work and the deferred work at opening read and written through the
operations' transaction (`engine::field_work`), first at `6999a6d9b`, then at
`24b3e7c47`, which keeps the transaction's record of the paths it wrote from
growing with every record. Measured 2026-12-13, both builds interleaved, run
for run, but for the second build's rows at 200,000 records and on the
photos, measured alone after it.

The question is what op73 costs inside the file engine, under the file's
write lock, once its records are read in pages of a listing and each
changed record is written through the transaction, its container data read
from a loan of the library and stored from a savepoint per record, rather
than the store's tree edited in place.

## Reproduce

```sh
cargo test --locked --release -j 4 -p om-server --lib --test view_timings --no-run   # LIB, VT
cap() { systemd-run --user --scope -q -p MemoryMax=8G -p MemorySwapMax=0 "$@"; }
step() { cap env OM_TIMING_FILE=$PWD/target/m/$1/Tasks.fmp12 "${@:2}" "$VT" --ignored --nocapture --exact engines; }
work() { cap env OM_FIELD_WORK_FILE=$PWD/target/m/$1/Tasks.fmp12 "${@:2}" "$LIB" --ignored --nocapture --exact \
  engine::field_work_timings::field_work_timings; }
step a OM_TIMING_STEP=generate OM_TIMING_RECORDS=200000; step a OM_TIMING_STEP=index
work a; work a OM_FIELD_WORK_INDEXED=1                         # three times each, on each build
step b OM_TIMING_STEP=generate OM_TIMING_RECORDS=1000000; step b OM_TIMING_STEP=index
work b; work b OM_FIELD_WORK_INDEXED=1
work b OM_FIELD_WORK_INDEXED=1 OM_FIELD_WORK_TEXT=1 'OM_FIELD_WORK_FORMULA=Name & "!"'
work c OM_FIELD_WORK_PHOTOS=10000                              # writes its own file
rm -rf target/m
```

## Method

- **The files** are those `tests/view_timings.rs`'s `engines` step generates
  and indexes ([store-engine-file.md](store-engine-file.md), "Hosting on the
  store engine"): the Tasks fixture with one table of 200,000 or 1,000,000
  records, eight 64-byte text cells each, and the value indexes of Name and
  Creator stored (98.9 MB and 494.7 MB before their indexes); and, for
  container data, the Tasks fixture with 10,000 records, each with a photo
  of its own (a small PNG with the record's id after it, a member of Tasks'
  library each), which the harness writes itself
  (`OM_FIELD_WORK_PHOTOS`).
- **The harness** loads a file as the file engine does (`Store::load`), adds
  a stored calculation to Tasks by an upload of its field catalog (op13,
  untimed), and runs op73 through `engine::run`, timed from the
  transaction's start until its save would write the file: the operation,
  the derived state settled and the accounts followed. Nothing is saved.
  The peak resident memory is reset just before op73
  (`/proc/self/clear_refs`) and read after it (`VmHWM`). It prints a SHA-256
  of the whole tree op73 left (every node in key order with its depth, key,
  kind and value), its marks and its bases, which were the same on both
  builds in every row.
- **The calculations:** `Length ( Name )`, a number for every record; the
  same with a value index (one key, since every Name is 64 characters);
  `Name & "!"` with a value index of a key for each record; and, on the
  photos, `Length ( Photo )`, which reads each record's container data.
- **The machine:** an Intel Xeon Gold 6134 (16 threads) virtual machine with
  50 GB of memory, shared with other work; release builds of Rust 1.100.1,
  one run at a time, each a process of its own under an 8 GB cap.

## Results

Three runs a row, in ms, each a process of its own; the peak is the
resident memory during op73 above the resident memory before it (552 MB
with the 200,000-record file loaded, 2,715 MB with the 1,000,000-record one,
about 30 MB with the photos).

| op73 adding | records | `main` | `6999a6d9b` | `24b3e7c47` | peak: `main`, `6999a6d9b`, `24b3e7c47` |
|---|---:|---|---|---|---|
| `Length ( Name )` | 200,000 | 4,660, 4,587, 4,711 | 4,799, 4,637, 4,758 | 4,653, 4,898, 4,945 | +386, +419, +380 MB |
| the same, with a value index (one key) | 200,000 | 4,977, 4,758, 4,873 | 4,779, 4,851, 4,955 | 5,280, 4,891, 5,475 | +386, +419, +380 MB |
| `Length ( Photo )`, a photo of its own in every record | 10,000 | 148.0, 151.5, 179.8 | 169.4, 174.1, 154.3 | 198.4, 160.1, 153.1 | +2, +2, +2 MB |
| `Length ( Name )` | 1,000,000 | 23,389, 22,360, 22,492; again beside `24b3e7c47`: 23,436, 23,228, 24,326 | 23,229, 23,494, 23,147 | 22,918, 25,717, 23,404 | +1,921, +2,078, +1,888 MB |
| the same, with a value index (one key) | 1,000,000 | 23,927, 23,828, 23,930; again: 23,881, 23,822, 27,237 | 24,497, 24,477, 24,083 | 23,648, 23,705, 26,491 | +1,922, +2,079, +1,889 MB |
| `Name & "!"`, with a value index of a key for each record | 1,000,000 | 27,550, 26,718, 28,913 | 27,005, 27,325, 28,481 | 28,058, 26,877, 27,982 | +2,687, +2,842, +2,651 MB |

Load average (1 minute) 1.0 to 4.3 for the interleaved runs; 5.2 to 14.4 for
`24b3e7c47`'s runs alone, while another lane's tests ran on the machine.
The tree op73 left was the same on both builds in every run of a row
(`7a7109d6…`, `f8952464…`, `27139a83…`, `1994a19a…`, `8ea90e64…`,
`33630b71…`), the same as the baseline's of phase 1, with no marks and the
same bases.

## Where the time goes

No row is more than a fifth over `main`'s. Run for run, the time is
`main`'s within the noise of a shared machine (medians 0.99 to 1.02 of
`main`'s at 1,000,000 records; 1.05 to 1.08 at 200,000 and 1.06 on the
photos for runs made alone at a load twice as high). It goes, on both, to
the calculation itself and the record it rewrites, about 23 µs a record
here: the work of reading the records in pages of a listing and writing
each through the transaction is lost in it.

The peak was over `main`'s at `6999a6d9b`, by 33 MB at 200,000 records and
157 MB at 1,000,000, about 160 bytes a record written: the transaction
kept a path of each write for `View::changed_since`, where the store's work
had set one flag. Since `24b3e7c47` a path beneath one kept already adds
nothing and more than 64 beneath one parent are kept as the parent, and the
peak is at or under `main`'s in every row: 1 to 2 % under it, but on the
photos, where both rise 2 MB. What remains of it, on both,
is the journal's copy of each changed record (about 1.9 KB a record here),
the new cells, and, for an index of a key for each record, the index built
whole (about 730 MB at 1,000,000 records,
[#1525](https://github.com/OpenMaker-Dev/openmaker/issues/1525)).
