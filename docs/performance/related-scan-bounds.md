# Related-table scan bounds benchmark

Baseline: `49642d80` (`origin/main` before [#1299](https://github.com/OpenMaker-Dev/openmaker/issues/1299)).

Previously, `NativeSource::related` answered a relationship path from the
host's value index only when every hop was pure `x` or had a usable `=`
predicate without mixed `x` predicates. Any hop with a range or inequality
predicate (`≠`, `<`, `≤`, `>`, `≥`), a mixed `x` predicate, an unindexed
target, or a missing index fell back to `related_by_scan` for the whole path,
prefetching every row of the target table in 500-row `DownloadList` (op92)
batches even when only the first related record was needed. Between script
steps (`calc_data_without_scans`), relationship sorts and eager
`CalcNeed::Related` reads over `x` relationships also downloaded the whole
target table.

The change:
- Answers `=`, `≠`, `<`, `≤`, `>`, `≥` on value-indexed `Number`, `Date`,
  `Time` and `Timestamp` target fields (and `=` on English `Text`, including
  mixed `x` predicates) in one checked op86 program (`checked_related_program`)
  returning definite matches without downloading their rows and verifying only
  borderline candidates (rounding/sub-microsecond strips, invalid keys `fe ff`,
  text `=`, or unindexed companion predicates).
- Resolves multi-hop paths per hop so an unindexed later hop scans only that
  hop while keeping earlier indexed hops narrowed.
- Adds `CalcNeed::RelatedFirst` / `CalcSource::related_first` for first-record
  reads (`Rel::field`, `Lookup`, `GetNthRecord(Rel::field; 1)`), stopping at
  the first creation-order match on unsorted final hops with progressive scan
  chunks (`16, 64, 256`, then `500`).
- Guards table-wide (pure `x`, range/inequality-only, or scanned) relationship
  sorts, multi-hop reads, and eager `CalcNeed::Related` body fetches with
  `may_read_hop_records` during `calc_data_without_scans`, allowing up to 8
  uncached records without deferring while keeping sets narrowed by a
  value-indexed `=` predicate answered between script steps.

## Reproduce

```sh
cargo run --release --locked -p om-provider --example related_scan_perf
cargo run --release --locked -p om-provider --example related_scan_perf -- --one-way-ms 10
```

The example starts an ephemeral loopback `om-server` hosting a synthetic
in-memory file with 12,000 target rows in `Notes` and 20 rows in a third table
`Tags`, warms the value indexes once, and measures each scenario on a fresh
`NativeProvider` (no pre-populated record cache). With `--one-way-ms 10`, a
loopback TCP proxy adds 10 ms per direction (20 ms RTT) to simulate WAN
latency. No external service, fixture or FileMaker Server is used.

## Measurements

Synthetic loopback probe, 12,000 target rows, release build (`--locked`).

### 10 ms one-way delay (20 ms RTT)

| Scenario | Baseline ms | Baseline op92 / rows | After ms | After op92 / rows |
| --- | ---: | ---: | ---: | ---: |
| `S1: num ≠ (1/12k match) [first val]` | 792.44 | 24 / 12,000 | 84.63 | 1 / 1 |
| `S2: num ≠ (11999/12k match) [first val]` | 762.13 | 24 / 12,000 | 94.88 | 1 / 1 |
| `S3: num < (1/12k match) [first val]` | 734.12 | 24 / 12,000 | 85.24 | 1 / 1 |
| `S4: date < (100/12k match) [first val]` | 734.34 | 24 / 12,000 | 84.85 | 1 / 1 |
| `S5: text ≠ (11999/12k match) [first val]` | 765.07 | 24 / 12,000 | 105.09 | 1 / 16 |
| `S6: calc src < num (1/12k) [first val]` | 741.39 | 24 / 12,000 | 85.53 | 1 / 1 |
| `S7: unindexed calc target [first val]` | 767.44 | 24 / 12,000 | 106.28 | 1 / 16 |
| `S8: mixed x + = (1/12k) [first val]` | 703.80 | 24 / 12,000 | 85.17 | 1 / 1 |
| `S9: 2-hop (= 12k->2, then ≠ 20) [first val]` | 816.99 | 25 / 12,000 | 124.92 | 1 / 2 |
| `S1-ids: num ≠ (1/12k) [RelatedIds]` | 692.14 | 24 / 12,000 | 42.75 | 0 / 0 |
| `S2-ids: num ≠ (11999/12k) [RelatedIds]` | 685.17 | 24 / 12,000 | 51.88 | 0 / 0 |
| `S3-ids: num < (1/12k) [RelatedIds]` | 672.97 | 24 / 12,000 | 41.92 | 0 / 0 |
| `S4-ids: date < (100/12k) [RelatedIds]` | 687.48 | 24 / 12,000 | 41.89 | 0 / 0 |
| `S6-ids: calc src < num (1/12k) [Ids]` | 685.19 | 24 / 12,000 | 41.83 | 0 / 0 |
| `S8-ids: mixed x + = (1/12k) [Ids]` | 682.13 | 24 / 12,000 | 41.98 | 0 / 0 |
| `S9-ids: 2-hop (= 12k->2, ≠ 20) [Ids]` | 763.94 | 25 / 12,000 | 105.66 | 1 / 2 |
| `S10a: sorted x [without_scans]` | 626.92 | 24 / 12,000 | 21.57 | 0 / 0 (deferred) |
| `S10b: eager Related x [without_scans]` | 614.88 | 24 / 12,000 | 21.31 | 0 / 0 (deferred) |

### 0 ms one-way delay (pure loopback)

| Scenario | Baseline ms | Baseline op92 / rows | After ms | After op92 / rows |
| --- | ---: | ---: | ---: | ---: |
| `S1: num ≠ (1/12k match) [first val]` | 131.19 | 24 / 12,000 | 1.53 | 1 / 1 |
| `S2: num ≠ (11999/12k match) [first val]` | 119.69 | 24 / 12,000 | 12.73 | 1 / 1 |
| `S3: num < (1/12k match) [first val]` | 109.66 | 24 / 12,000 | 1.14 | 1 / 1 |
| `S4: date < (100/12k match) [first val]` | 105.55 | 24 / 12,000 | 0.79 | 1 / 1 |
| `S5: text ≠ (11999/12k match) [first val]` | 119.94 | 24 / 12,000 | 0.91 | 1 / 16 |
| `S6: calc src < num (1/12k) [first val]` | 111.23 | 24 / 12,000 | 1.09 | 1 / 1 |
| `S7: unindexed calc target [first val]` | 131.22 | 24 / 12,000 | 0.83 | 1 / 16 |
| `S8: mixed x + = (1/12k) [first val]` | 191.92 | 24 / 12,000 | 0.82 | 1 / 1 |
| `S9: 2-hop (= 12k->2, then ≠ 20) [first val]` | 120.96 | 25 / 12,000 | 1.02 | 1 / 2 |
| `S1-ids: num ≠ (1/12k) [RelatedIds]` | 111.79 | 24 / 12,000 | 0.69 | 0 / 0 |
| `S2-ids: num ≠ (11999/12k) [RelatedIds]` | 112.14 | 24 / 12,000 | 13.44 | 0 / 0 |
| `S3-ids: num < (1/12k) [RelatedIds]` | 106.05 | 24 / 12,000 | 0.57 | 0 / 0 |
| `S4-ids: date < (100/12k) [RelatedIds]` | 114.66 | 24 / 12,000 | 0.63 | 0 / 0 |
| `S6-ids: calc src < num (1/12k) [Ids]` | 119.72 | 24 / 12,000 | 0.65 | 0 / 0 |
| `S8-ids: mixed x + = (1/12k) [Ids]` | 119.65 | 24 / 12,000 | 0.62 | 0 / 0 |
| `S9-ids: 2-hop (= 12k->2, ≠ 20) [Ids]` | 107.87 | 25 / 12,000 | 0.96 | 1 / 2 |
| `S10a: sorted x [without_scans]` | 112.63 | 24 / 12,000 | 0.84 | 0 / 0 (deferred) |
| `S10b: eager Related x [without_scans]` | 98.04 | 24 / 12,000 | 0.79 | 0 / 0 (deferred) |

## Limits

- FileMaker Pro and FileMaker Server behavior on these relationships was not
  measured here.
- Text inequalities and ranges (`Text ≠`, `Text <`, etc.) cannot safely use
  the value index against `om-calc`'s grapheme-by-grapheme collation or skip
  `EMPTY_TEXT_KEY` (control-only strings key to `01` while remaining non-empty),
  so full `RelatedIds` sets on text inequalities/ranges and unindexed target
  fields still scan. `RelatedFirst` bounds them on unsorted hops when a match
  appears early, but an absent match still scans the target table.
- Sorted relationships over an unindexed scan hop still resolve and sort the
  full matching set before returning the first record.
