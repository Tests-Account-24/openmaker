# A commit's records through the operations' transaction

Baseline: `main` at `5ca7b1d33`, with the measurement harness
(`engine::commit_timings`, at `267e5b7c5`, which adds a test hook and nothing
else; for the index that disagrees, with its option `OM_COMMIT_DISAGREE` at
`9ebfe7542` cherry-picked). Changed: the branch of
[#1239](https://github.com/OpenMaker-Dev/openmaker/issues/1239), at the commit
that moved a commit's records onto the transaction (`e3cf4d630`, "move": every
index a commit changes is counted whole, in one walk, on each commit) and with
each index's counts kept by version (`0234edd4e`, "kept counts": a commit adds
its own changes to them, docs/server-storage.md 5, "The kept counts"; the
review's fixes in, a whole index read from the walk as it lends it), and
after the second review (`eba616d6f`, "round 2": the commit's upkeep
written in place, each entry a sweep reads decoded once, an index's check
begun on its number of entries). Measured 2026-11-29; round 2 the same day,
later, on the same files made again by the recipe (the same SHA-256 as
before), `main` not run again.

The question is what a commit costs inside the file engine, under the file's
write lock, once its records, record lists, index entries and counts are read
and written through the transaction rather than in place in the store's tree.

## Reproduce

```sh
cargo test --release --locked -j 4 -p om-server --lib --test view_timings --no-run
LIB=target/release/build/om-server/<hash>/out/om_server-<hash>
VT=target/release/build/om-server/<hash>/out/view_timings-<hash>
step() {  # $1: a or b
  dir=$1; shift
  systemd-run --user --scope -p MemoryMax=8G -p MemorySwapMax=0 \
    env OM_TIMING_FILE=$PWD/target/m/$dir/Tasks.fmp12 "$@" \
    "$VT" --ignored --nocapture --exact engines
}
commits() {
  systemd-run --user --scope -p MemoryMax=8G -p MemorySwapMax=0 \
    env OM_COMMIT_FILE=$PWD/target/m/$1/Tasks.fmp12 OM_COMMIT_RUNS=5 \
    "$LIB" --ignored --nocapture --exact engine::commit_timings::commit_timings
}
step a OM_TIMING_STEP=generate OM_TIMING_RECORDS=200000
step a OM_TIMING_STEP=index
commits a   # three times
step b OM_TIMING_STEP=generate OM_TIMING_RECORDS=1000000
step b OM_TIMING_STEP=index
commits b   # three times
rm -rf target/m
```

Each build ran the same harness on the same two files; the files the head's
build generated and indexed were byte for byte those of the baseline's.

## Method

- **The files** are those `tests/view_timings.rs`'s `engines` step generates
  and indexes ([store-engine-file.md](store-engine-file.md), "Hosting on the
  store engine"): the Tasks fixture with one table of 200,000 or 1,000,000
  records, eight 64-byte text cells each, Creator holding `Admin` in nine
  records of ten, and the value indexes of Name (a key for each record:
  200,000 and 1,000,000 keys) and Creator (20,001 and 100,001 keys) stored:
  131.2 MB and 655.8 MB.
- **The harness** loads a file as the file engine does (`Store::load`) and
  runs op70 commits through `engine::run` with Admin's privilege set, each
  timed from the operation's start until the save would write the file: the
  operation, the derived state settled and the accounts followed, and, on
  `main`, the record list, sweeps and counts its save wrote before the file
  (through the test hook). Nothing is saved; each commit is kept in memory,
  as a saved one is. One warm-up and five timed commits of each kind, each
  on a record of its own: one record's Name changed, one new record (its id
  reserved first, untimed), one record deleted. The warm-up of the edits is
  the first commit after the load, which checks Name's index against every
  record; that of the deletions checks Creator's. After the commits the
  harness prints a SHA-256 of the whole tree they left (every node in key
  order with its depth, key, kind and value), which was the same for the
  three builds: `03553acf…` for the first file, `e82d7a6b…` for the second.
- **The machine:** an Intel Xeon Gold 6134 (16 threads) virtual machine with
  50 GB of memory, shared with other work (load average 1.1 to 2.2 during the
  runs); release builds of Rust 1.100.1, one run at a time, under an 8 GB cap.

## Results

Medians of five commits, one per run, three runs each, in ms:

| | `main` | Move | Kept counts | Round 2 |
|---|---:|---:|---:|---:|
| **200,000 records** | | | | |
| One record's Name changed | 12.96, 12.53, 12.52 | 24.06, 25.83, 23.34 | 0.87, 0.88, 0.89 | 0.92, 0.91, 0.88 |
| One new record | 14.51, 14.09, 14.07 | 26.89, 29.32, 26.07 | 1.22, 1.22, 1.23 | 1.34, 1.30, 1.28 |
| One record deleted | 16.47, 15.82, 15.87 | 28.75, 31.62, 28.26 | 2.57, 2.54, 2.62 | 3.21, 2.75, 2.58 |
| First edit after the load (checks Name's index) | 727, 741, 711 | 711, 734, 688 | 645, 638, 640 | 773, 682, 679 |
| First deletion (checks Creator's index) | 271, 265, 254 | 267, 291, 254 | 223, 222, 223 | 277, 229, 225 |
| **1,000,000 records** | | | | |
| One record's Name changed | 60.44, 60.69, 61.52 | 134.96, 119.07, 136.36 | 6.49, 8.24, 6.40 | 6.62, 6.48, 6.50 |
| One new record | 67.00, 67.20, 68.06 | 149.22, 131.34, 150.68 | 6.34, 6.38, 6.32 | 6.60, 6.59, 6.60 |
| One record deleted | 68.46, 68.60, 69.70 | 151.05, 137.91, 152.81 | 7.46, 7.70, 7.46 | 7.79, 7.68, 7.69 |
| First edit after the load (checks Name's index) | 3,475, 3,491, 3,498 | 3,722, 3,477, 3,830 | 3,222, 3,584, 3,220 | 3,815, 3,448, 3,417 |
| First deletion (checks Creator's index) | 1,247, 1,257, 1,261 | 1,463, 1,410, 1,476 | 1,124, 1,327, 1,112 | 1,235, 1,171, 1,156 |

Round 2 makes the same writes, without the check of what the file can
hold there: the record's own check has already asked it. Its times are
those of the kept counts within the noise of a shared machine (load
average 1.2 to 3.1 during its runs, against 1.1 to 2.2 before).

On `main`, recounting Name's index (every entry's records) was 54.6 ms of a
61 ms edit at 1,000,000 records and Creator's 7.5 ms; moving the record
between index keys about 5 ms, and the record list 2 ms (a throwaway
instrumented build). With the counts kept, a commit counts an index whole
only when the version does not know its counts: the first new record after
the load (21.5 to 22.3 ms at 1,000,000 records) walks Creator's index, which
no check had counted; the first edit's check of Name's index counts it on
its way.

## While an index disagrees

An index that holds a membership the current rules would not write (one
another rule wrote, as FileMaker's keys can, or an upload) disagrees, and
every commit that changes or deletes a record sweeps it: it reads every
entry once to take the changed records out of the entries their new values
do not give (`engine::records::sweep_index`;
[#1243](https://github.com/OpenMaker-Dev/openmaker/issues/1243) tracks that
this reads the whole index on every such commit, `main` too). The same
harness with `OM_COMMIT_DISAGREE=1`, which puts record 1 under a key of
Name's index no rule of OpenMaker gives, both builds on the same files,
medians of five, three runs (load average 1.3 to 2.2; round 2, 1.2 to 3.0):

| | `main` | Kept counts | Round 2 |
|---|---:|---:|---:|
| **200,000 records** | | | |
| One record's Name changed (a sweep) | 84.61, 80.28, 85.23 | 90.04, 86.20, 90.28 | 86.80, 92.16, 85.08 |
| One record deleted (a sweep) | 87.11, 82.77, 87.74 | 91.33, 86.72, 89.71 | 87.00, 88.69, 97.27 |
| One new record (no sweep) | 16.39, 13.10, 16.53 | 1.22, 1.22, 1.25 | 1.27, 1.30, 1.23 |
| First edit (checks Name's index, which disagrees, then sweeps) | 693, 634, 709 | 846, 746, 744 | 676, 709, 653 |
| **1,000,000 records** | | | |
| One record's Name changed (a sweep) | 402.27, 431.03, 402.57 | 447.43, 432.05, 430.94 | 442.84, 444.62, 445.33 |
| One record deleted (a sweep) | 403.79, 404.36, 403.91 | 428.36, 438.77, 442.15 | 447.45, 444.99, 440.74 |
| One new record (no sweep) | 66.59, 85.21, 64.95 | 6.50, 6.77, 6.35 | 6.60, 6.63, 6.63 |
| First edit (checks Name's index, which disagrees, then sweeps) | 3,195, 3,479, 3,163 | 4,038, 3,742, 3,635 | 3,371, 3,379, 3,361 |

The sweep was 1.25 to 1.34 times `main`'s when the review measured it (`main`
80 and 418 ms, the branch 103 to 109 and 520 to 539 ms): it built every entry
as an owned tree from the walk and decoded each entry twice. It reads them as
the walk lends them now and costs 1.02 to 1.08 times `main`'s at 200,000
records and 1.09 to 1.14 at 1,000,000 (the review's re-check: `main` 406 to
420 ms, the branch 451 to 463 ms); what is left is the walk itself against
reading the index in place. Until the second round an entry without a value
of its own whose runs are not in OpenMaker's form, or do not decode, was
decoded a second time for the count; each entry is decoded once now, which
the table does not measure (the file's entries are all plain). Its count
of the index comes from that same walk: a sweep never walks twice.

The first edit of an index that disagrees checks it against its records
first. Until round 2 that check walked the index to the first entry that
differs (here the stray key sorts last: the whole index), where `main`'s
stopped at once on the number of entries: 1.09 to 1.26 times `main`'s in
the review's re-check, 1.05 to 1.26 here, run by run. Round 2 compares the number of
entries first, as `main` did, and the first edit costs what `main`'s does
(its runs from the first round, on the same machine and files, not
interleaved with round 2's).

## The first commit after the counts are not known

A commit walks each index it changes whose counts the version does not keep:
after a load, after an upload into the index, after anything that forgets
them (docs/server-storage.md 5, "The kept counts"). That commit costs more
than `main`'s, which read the index in place, once; later ones cost far less.
The review's measurements (release, the same files, `main` and the branch
interleaved, three rounds, load average 0.2 to 1.1):

| | Records | `main` | Kept counts |
|---|---:|---|---|
| The first new record after the load, no index's counts known | 200,000 | 21.5, 21.9, 21.4 ms | 35.7, 35.7, 33.6 ms |
| | 1,000,000 | 75.2, 73.2, 86.5 ms | 138.6, 140.4, 140.6 ms |
| The first new record after an op13 into Name's index forgot its counts | 200,000 | 13.4, 13.9, 13.6 ms | 26.3, 27.3, 27.6 ms |
| | 1,000,000 | 69.6, 79.0, 68.0 ms | 130.7, 137.8, 132.8 ms |
| New records after it (median of 5) | 1,000,000 | 65.7, 64.3, 77.8 ms | 6.4, 6.6, 6.5 ms |

So the first commit is about twice `main`'s (1.6 to 2.0 times here, 1.50
to 2.06 in the review's re-check of the first round), once per index and
load or forgetting, and each commit after it about a tenth.

## The reads behind it

A whole pass over an index, at 1,000,000 records (release, the file engine's
tree, a throwaway timing): Name's index read whole, as `main` did, 59.5 ms;
one walk of it (`View::walk`) 122 ms; listing its keys and reading each entry
by its key (`om_query::upkeep::entries`) 624 ms. Creator's: 7.6, 13 and 60 ms.
So a commit reads every whole index in one walk, and only when it must.

## Limits

One table, two value indexes, one record a commit, on the file engine. Not
measured here: a commit of many records (each moves its own entries, and the
record list and counts are written once a commit, as before; the review
measured an op70 of 1,000 records at 0.89 to 1.04 times `main`'s, and a
server script deleting 50,000 at 1.03 to 1.07), and the store engine, which
takes no commit yet. The first edit after a load compares Name's index with
one built from the records in one walk; it costs about what `main`'s does. The debug builds' checking transaction checks every commit's writes:
`cargo test -p om-server` took 1 min 20 s against 1 min 4 s (the session
tests, whose script deletes 50,100 records in one commit, 37 s against
23 s).
