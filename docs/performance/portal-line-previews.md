# Saved portal line previews during a script

In a local desktop loop over 200 saved lines, reusing unchanged previews
reduced calls to `compute_pending` from 40,198 to 200. The loop took
4.99 seconds, down from 57.41 seconds. With the calculation field removed
it took 4.60 seconds. These are single runs of an unoptimized build.
They measure this loop only. FileMaker Pro timings are unmeasured.

## Method

Compare OpenMaker at `272e72b2b` with the same source plus saved line
preview reuse ([#1592](https://github.com/OpenMaker-Dev/openmaker/issues/1592)).
Both runs used the macOS desktop test harness, the Cargo test profile
with `CARGO_PROFILE_DEV_DEBUG=0` and three build jobs.

1. Use the local Tasks and Notes fixture from
   [local_files.rs](../../crates/om-gui/tests/local_files.rs). Match
   Tasks::Name to Notes::Task by unindexed text equality with creation
   allowed. Show Body, Amount, Units and Extended in a scrolling portal
   with three visible rows. Extended is a stored Number calculation of
   Amount times Units. Give the current task N saved notes, each with
   Amount 10, Units 1 and Extended 10.
2. Start with `$i = 1`. While `$i` is at most N, run Go to Portal Row
   [Select, by calculation `$i`], Set Field [Notes::Units, `$i + 1`] and
   increment `$i`. Leave the changes uncommitted. Check for 20 on the
   first line with Extended visible.
3. Repeat with Freeze Window at the start. This defers previews until
   the script ends. In a separate frozen run, Revert Record inside the
   script removes all changes before the window thaws. For the last
   control, remove just the Extended object and run without freezing.
4. Count and time calls to `NativeProvider::compute_pending` with a
   temporary forwarding provider. Start the wall clock at the Scripts
   menu click, step the app until the script stops and sleep 1 ms
   between steps. Exclude opening the file and reverting between runs.

## Measurements

Pending time is the sum of time inside the provider calls, in milliseconds.
Wall time includes navigation, draft handling and display work.

| Lines | Run | Calls before | Calls after | Pending before (ms) | Pending after (ms) | Wall before (ms) | Wall after (ms) |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 10 | Normal | 108 | 10 | 101.04 | 9.62 | 151.88 | 50.16 |
| 10 | Frozen | 10 | 10 | 9.45 | 9.17 | 51.81 | 34.35 |
| 10 | Frozen, revert | 0 | 0 | 0.00 | 0.00 | 25.26 | 24.82 |
| 10 | No object | 0 | 0 | 0.00 | 0.00 | 33.97 | 34.01 |
| 50 | Normal | 2,548 | 50 | 2216.13 | 46.87 | 2836.09 | 355.61 |
| 50 | Frozen | 50 | 50 | 35.14 | 40.60 | 313.23 | 323.96 |
| 50 | Frozen, revert | 0 | 0 | 0.00 | 0.00 | 273.97 | 275.16 |
| 50 | No object | 0 | 0 | 0.00 | 0.00 | 290.63 | 277.92 |
| 100 | Normal | 10,098 | 100 | 8742.38 | 85.38 | 12231.99 | 1144.87 |
| 100 | Frozen | 100 | 100 | 69.56 | 68.27 | 1110.92 | 1070.06 |
| 100 | Frozen, revert | 0 | 0 | 0.00 | 0.00 | 938.73 | 967.55 |
| 100 | No object | 0 | 0 | 0.00 | 0.00 | 996.43 | 985.26 |
| 200 | Normal | 40,198 | 200 | 34349.20 | 160.45 | 57405.74 | 4987.94 |
| 200 | Frozen | 200 | 200 | 141.41 | 138.22 | 4815.57 | 4807.56 |
| 200 | Frozen, revert | 0 | 0 | 0.00 | 0.00 | 4570.41 | 4564.54 |
| 200 | No object | 0 | 0 | 0.00 | 0.00 | 4595.60 | 4595.25 |

## Where the time goes

Moving to the next row and assigning its quantity both update the
window. Each update visits all edited lines. The previous single-result
cache kept only the last pending write, so consecutive passes over two
or more lines evicted one another's results. Including the final update,
this fixture made N² + N - 2 calls for each tested N.

OpenMaker now keeps a copy of each eligible saved draft and its complete
display values for the most recent window in each file. Each update still
walks the drafts. In this loop only one line changes per assignment, so
there is one provider call per line. The controls show substantial
remaining cost as the row count grows, even with no provider calls.
