# Related-table scan bounds and round-trip latency

Baseline: `49642d80` before [#1299](https://github.com/OpenMaker-Dev/openmaker/issues/1299), and `a3425a535` before [#1714](https://github.com/OpenMaker-Dev/openmaker/issues/1714).

Previously ([#1299](https://github.com/OpenMaker-Dev/openmaker/issues/1299)), `NativeSource::related` answered a relationship path from the
host's value index only when every hop was pure `x` or had a usable `=`
predicate without mixed `x` predicates. Any hop with a range or inequality
predicate (`≠`, `<`, `≤`, `>`, `≥`), a mixed `x` predicate, an unindexed
target, or a missing index fell back to `related_by_scan` for the whole path,
prefetching every row of the target table in 500-row `DownloadList` (op92)
batches even when only the first related record was needed.

After [#1299](https://github.com/OpenMaker-Dev/openmaker/issues/1299) bounded the target rows, warm related reads still spent 4-6 round trips ([#1714](https://github.com/OpenMaker-Dev/openmaker/issues/1714)):
- `Recorder::fetch` answered `CalcNeed::RelatedFirst` with only the target record ID, forcing a second `calc_data` call to fetch that 1 row body.
- `NativeProvider::read_calc_data_for` sent an upfront `HostTimeStamp` (op82) before every `calc_data` batch whenever `self.calc.page` was non-empty, adding 1-2 extra round trips even when `op86`/`op90`/`op92` already returned any waiting notifications on their `PerformReply` backchannel (`docs/re/write-path.md` 6.4).
- `scan_hop_impl` unconditionally fetched `source.globals(...)` for both tables even when no predicate used a global field.
- Broad `Number ≠` scanned every distinct index key via two range scans `(01, lo)` and `(hi, fe ff)` and materialized `BTreeSet`s in `indexed_hop_first` just to take the lowest record ID.
- A sorted indexed read deferred by `calc_data_without_scans` discarded its `op86` result and ran the same `op86` a second time in the follow-up `calc_data`.

Current behavior:
- Answers `=`, `≠`, `<`, `≤`, `>`, `≥` on value-indexed `Number`, `Date`,
  `Time` and `Timestamp` target fields (and `=` on English `Text`, including
  mixed `x` predicates) in one checked op86 program (`checked_related_program`)
  returning definite matches without downloading their rows and verifying only
  borderline candidates. Single-repetition `Number ≠` with one exact source
  value uses `InvertRidList` (op 8) over `empty ∪ eq` instead of two full-index
  range scans, and `indexed_hop_first` takes the lowest definite ID directly
  from `RidList`.
- `CalcNeed::RelatedFirst` fetches the first matching target record body in the
  same `calc_data` call, stopping at the first creation-order match on unsorted
  final hops with progressive scan chunks (`16, 64, 256`, then `500`), and
  `scan_hop_impl` reads table globals only when a predicate references a global.
- `read_calc_data_for` runs `read_calc_batch` first and sends `op82 HostTimeStamp`
  only for connections not contacted on the wire during that batch (preserving
  cache-hit and multi-file freshness while eliminating upfront `op82` on
  wire-contacted reads).
- A deferred `calc_data_without_scans` carries its bounded `op86` query results
  (stamped with `calc.generation`) into the follow-up `calc_data` so sorted or
  borderline reads do not repeat `op86`.
- Guards table-wide (pure `x`, range/inequality-only, or scanned) relationship
  sorts, multi-hop reads, and eager `CalcNeed::Related` body fetches with
  `may_read_hop_records` during `calc_data_without_scans`.

## Reproduce

```sh
cargo run --release --locked -p om-provider --example related_scan_perf
cargo run --release --locked -p om-provider --example related_scan_perf -- --one-way-ms 8
cargo run --release --locked -p om-provider --example related_scan_perf -- --one-way-ms 10
```

The example starts an ephemeral loopback `om-server` hosting a synthetic
in-memory file with 12,000 target rows in `Notes` and 20 rows in `Tags`, warms
the value indexes once, preloads the parent row into `provider.calc.page`
(matching desktop browsing), and measures each scenario on a fresh
`NativeProvider`. With `--one-way-ms 8` (16 ms RTT) or `--one-way-ms 10`
(20 ms RTT), a loopback TCP proxy adds fixed symmetric delay to simulate WAN
latency. No external service, fixture or FileMaker Server is used.

## Measurements (#1714: before `a3425a535` vs after)

Synthetic loopback probe, 12,000 target rows, warm parent row, release build (`--locked`), single run per latency.

### 8 ms one-way delay (16 ms RTT)

| Scenario | Before ms | Before reqs (op82) | After ms | After reqs (op82) | Speedup |
| --- | ---: | ---: | ---: | ---: | ---: |
| `S1: num ≠ (1/12k match) [first val]` | 67.26 | 4 (2) | 34.09 | 2 (0) | 2.0x |
| `S2: num ≠ (11999/12k match) [first val]` | 76.15 | 4 (2) | 33.80 | 2 (0) | 2.3x |
| `S3: num < (1/12k match) [first val]` | 67.26 | 4 (2) | 33.65 | 2 (0) | 2.0x |
| `S4: date < (100/12k match) [first val]` | 75.95 | 4 (2) | 33.41 | 2 (0) | 2.3x |
| `S5: text ≠ (11999/12k match) [first val]` | 82.78 | 5 (2) | 33.45 | 2 (0) | 2.5x |
| `S6: calc src < num (1/12k) [first val]` | 68.92 | 4 (2) | 34.04 | 2 (0) | 2.0x |
| `S7: unindexed calc target [first val]` | 84.56 | 5 (2) | 33.93 | 2 (0) | 2.5x |
| `S8: mixed x + = (1/12k) [first val]` | 69.55 | 4 (2) | 33.74 | 2 (0) | 2.1x |
| `S9: 2-hop (= 12k->2, then ≠ 20)` | 104.92 | 6 (2) | 67.51 | 4 (0) | 1.6x |
| `S10b: plain x [first val]` | 69.22 | 4 (2) | 33.38 | 2 (0) | 2.1x |
| `S11: sorted < (100/12k) [first val]` | 69.12 | 4 (2) | 34.96 | 2 (0) | 2.0x |
| `S1-ids: num ≠ (1/12k) [RelatedIds]` | 34.22 | 2 (1) | 17.36 | 1 (0) | 2.0x |
| `S2-ids: num ≠ (11999/12k) [RelatedIds]` | 43.86 | 2 (1) | 18.91 | 1 (0) | 2.3x |
| `S3-ids: num < (1/12k) [RelatedIds]` | 33.88 | 2 (1) | 17.90 | 1 (0) | 1.9x |
| `S4-ids: date < (100/12k) [RelatedIds]` | 34.25 | 2 (1) | 17.28 | 1 (0) | 2.0x |
| `S6-ids: calc src < num (1/12k) [Ids]` | 34.19 | 2 (1) | 17.20 | 1 (0) | 2.0x |
| `S8-ids: mixed x + = (1/12k) [Ids]` | 33.81 | 2 (1) | 17.36 | 1 (0) | 1.9x |
| `S9-ids: 2-hop (= 12k->2, ≠ 20) [Ids]` | 90.83 | 5 (1) | 67.40 | 4 (0) | 1.3x |
| `S10b-ids: plain x [RelatedIds]` | 39.25 | 2 (1) | 17.59 | 1 (0) | 2.2x |
| `S11-ids: sorted < (100/12k) [Ids]` | 52.17 | 3 (1) | 34.93 | 2 (0) | 1.5x |
| `S11-defer: sorted < (without_scans+calc)` | 86.65 | 5 (2; 2 op86) | 34.85 | 2 (0; 1 op86) | 2.5x |

### 10 ms one-way delay (20 ms RTT)

| Scenario | Before ms | Before reqs (op82) | After ms | After reqs (op82) | Speedup |
| --- | ---: | ---: | ---: | ---: | ---: |
| `S1: num ≠ (1/12k match) [first val]` | 84.76 | 4 (2) | 42.15 | 2 (0) | 2.0x |
| `S2: num ≠ (11999/12k match) [first val]` | 104.41 | 4 (2) | 42.00 | 2 (0) | 2.5x |
| `S3: num < (1/12k match) [first val]` | 83.10 | 4 (2) | 41.80 | 2 (0) | 2.0x |
| `S5: text ≠ (11999/12k match) [first val]` | 104.23 | 5 (2) | 42.02 | 2 (0) | 2.5x |
| `S7: unindexed calc target [first val]` | 104.38 | 5 (2) | 41.88 | 2 (0) | 2.5x |
| `S9: 2-hop (= 12k->2, then ≠ 20)` | 125.66 | 6 (2) | 83.78 | 4 (0) | 1.5x |
| `S10b: plain x [first val]` | 87.22 | 4 (2) | 42.20 | 2 (0) | 2.1x |
| `S11: sorted < (100/12k) [first val]` | 84.12 | 4 (2) | 43.70 | 2 (0) | 1.9x |
| `S1-ids: num ≠ (1/12k) [RelatedIds]` | 42.02 | 2 (1) | 21.33 | 1 (0) | 2.0x |
| `S2-ids: num ≠ (11999/12k) [RelatedIds]` | 59.22 | 2 (1) | 23.75 | 1 (0) | 2.5x |
| `S11-defer: sorted < (without_scans+calc)` | 105.69 | 5 (2; 2 op86) | 44.07 | 2 (0; 1 op86) | 2.4x |

### 0 ms one-way delay (pure loopback)

| Scenario | Before ms | After ms | Speedup |
| --- | ---: | ---: | ---: |
| `S1: num ≠ (1/12k match) [first val]` | 0.99 | 0.93 | 1.1x |
| `S2: num ≠ (11999/12k match) [first val]` | 13.63 | 0.71 | 19.2x |
| `S2-ids: num ≠ (11999/12k) [RelatedIds]` | 14.40 | 1.89 | 7.6x |
| `S11-defer: sorted < (without_scans+calc)` | 2.20 | 1.48 | 1.5x |

## Limits

- Live FileMaker Server 26.0.3 / FileMaker Pro 26.1.1 timings after [#1714](https://github.com/OpenMaker-Dev/openmaker/issues/1714) are unmeasured here (synthetic loopback `om-server` only).
- Single-hop `RelatedIds` now takes 1 round trip (matching FileMaker Pro's ~16.8 ms Count on a 16 ms link), but a cold single-hop first related field still takes 2 round trips (~33-35 ms at 16 ms RTT vs FileMaker Pro's ~16.6 ms in #1493): in the documented RCFMP12 protocol (`docs/re/query-program.md`, `docs/re/network-protocol.md`), `op86 QueryProgram` returns record IDs rather than record bodies and `op92 DownloadList` requires known record IDs. How FileMaker Pro answers a cold related field in ~1 round trip is unmeasured and requires a wire capture.
- Text inequalities and ranges (`Text ≠`, `Text <`, etc.) cannot safely use
  the value index against `om-calc`'s grapheme-by-grapheme collation or skip
  `EMPTY_TEXT_KEY` (control-only strings key to `01` while remaining non-empty),
  so full `RelatedIds` sets on text inequalities/ranges and unindexed target
  fields still scan. `RelatedFirst` bounds them on unsorted hops when a match
  appears early, but an absent match still scans the target table.
- Sorted relationships over an unindexed scan hop still resolve and sort the
  full matching set before returning the first record.
