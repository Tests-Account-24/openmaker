# Authoring script load and schema benchmark

Baseline: `272e72b2b` (`origin/main` before [#1255](https://github.com/OpenMaker-Dev/openmaker/issues/1255)).

Previously, every `om-author` script command (`get_script`, `validate`, `plan`,
`apply`) opened a new connection with eager related-file loading, downloaded
every layout, theme, font and image catalog (`[4]`, `[THEMES]`, `[25]`, `[31]`),
downloaded the entire script catalog `[17]` once in `script_definitions()` and
a second time in `calc_schema()`, fetched `[19]`, `[20]` and `[21]` one round
trip each, and eagerly opened every external data source sequentially on the
shared connection - including unhosted data sources - even when the script
referenced no external occurrence.

The change:
- Enables on-demand related files and layout/theme indexes in `om-author`
  (`NativeProvider::with_related_on_demand(true)`), skipping `[31]` on
  metadata-only opens.
- Loads only the script catalog index `[17, 1]` and the single requested script
  member `[17, 5, S]` for `get_script`, `validate`, `plan`, `apply` and
  `apply`'s fresh-connection verification (falling back to `[17]` only when no
  index exists or a name match needs separator disambiguation), stashing the
  script download so `calc_schema` does not re-download `[17]`/`[17, 1]`.
- Batches `[CUSTOM_FUNCTIONS]`, `[VALUE_LISTS]` and `[DATA_SOURCES]` into one
  `op92` `download_list` round trip in `calc_schema_cached` (falling back to
  individual `op90` reads on a restricted-account status 200 refusal).
- Uses a `RecordingNames` `StepNames`/`Names` adapter plus text pre-seeding to
  demand-load only the external occurrences actually referenced by a script's
  steps, edited source, completion query or web-viewer formula.
- Reuses one reading connection across consecutive read-only `Service` commands
  (MCP sessions and multi-command callers), fetching target data fresh from the
  host and reopening automatically on any host change notification, connection
  error, or write command; write read-backs still use a brand-new connection.
- Computes script folder paths once per `inspect` call instead of once per
  script.

## Reproduce

```sh
cargo run --release --locked -p om-author --example script_perf
cargo run --release --locked -p om-author --example script_perf -- --one-way-ms 10
```

The example starts an ephemeral loopback `om-server` hosting a synthetic
multi-file solution:
- Root file (`Perf1255.fmp12`): 500 multi-step scripts (~2.5 MB script catalog
  with `[17, 1]` index), 40 layouts (with `[4, 1]` index), 2 themes, 40 extra
  fields on `Tasks`, and 45 external data sources (30 hosted on the same server
  and 15 unhosted/missing).
- With `--one-way-ms 10`, a loopback TCP proxy adds 10 ms per direction (20 ms
  RTT) and counts total bytes sent/received across the wire. No external server,
  fixture or customer file is used.

## Measurements

Synthetic loopback probe, release build (`--locked`), single run per latency
setting on an 8-core Linux VM.

### 10 ms one-way delay (20 ms RTT)

| Scenario | Baseline ms | Baseline recv KiB | After ms | After recv KiB | Speedup |
|---|---:|---:|---:|---:|---:|
| `1. Cold get_script (local)` | 8,859.22 | 4,738.2 | 532.20 | 40.2 | 16.6x |
| `2. Cold get_script (1 external occ)` | 8,674.38 | 4,738.2 | 748.37 | 41.9 | 11.6x |
| `3. 20x get_script on 1 Service (MCP)` | 178,332.34 | 94,763.8 | 2,365.11 | 649.5 | 75.4x |
| `4. Cold validate + plan (local)` | 26,672.36 | 14,214.5 | 1,574.05 | 120.4 | 16.9x |
| `5. Warm get + validate + plan (+ext)` | 26,102.08 | 14,214.4 | 872.87 | 97.8 | 29.9x |
| `6. Cold inspect (all parts)` | 8,731.16 | 4,748.3 | 1,141.94 | 2,379.3 | 7.6x |

### 0 ms one-way delay (pure loopback)

| Scenario | Baseline ms | Baseline recv KiB | After ms | After recv KiB | Speedup |
|---|---:|---:|---:|---:|---:|
| `1. Cold get_script (local)` | 225.06 | 4,738.2 | 57.54 | 40.2 | 3.9x |
| `2. Cold get_script (1 external occ)` | 262.05 | 4,738.2 | 53.66 | 41.9 | 4.9x |
| `3. 20x get_script on 1 Service (MCP)` | 4,553.40 | 94,763.8 | 93.52 | 649.5 | 48.7x |
| `4. Cold validate + plan (local)` | 764.08 | 14,214.4 | 156.00 | 120.5 | 4.9x |
| `5. Warm get + validate + plan (+ext)` | 637.80 | 14,214.4 | 60.02 | 97.8 | 10.6x |
| `6. Cold inspect (all parts)` | 264.50 | 4,748.3 | 179.96 | 2,379.3 | 1.5x |

## Bulk source (#1256)

Scenarios 7 to 10 of the same example, on the same file (500 scripts of
ten steps, a 2.3 MiB script catalog), compare reading every script one
`get_script` at a time with `get_source` and `search_source`
([authoring.md](../authoring.md#bulk-source)). Scenario 7 lists the
scripts with `inspect` and calls `get_script` by reference for each, on
one `Service`; scenario 8 is one `get_source` of scripts with `max_bytes`
50,000,000; scenario 9 pages through them at the default `max_bytes`
(100,000) on one `Service`; scenario 10 is one `search_source` over every
kind. The example asserts that 7 and 8 give the same texts, in the same
order.

| Scenario | 20 ms RTT ms | 0 ms ms | recv KiB | JSON out |
|---|---:|---:|---:|---:|
| `7. 500x get_script on 1 Service (MCP)` | 43,228.19 | 556.18 | 18,436.9 | 3,471.2 KiB in 500 responses |
| `8. 1x get_source (all scripts, one page)` | 1,137.92 | 153.44 | 2,343.6 | 1,382.2 KiB |
| `9. get_source in default pages (1 Service)` | 7,606.44 | 522.76 | 34,954.8 | 15 pages |
| `10. 1x search_source (all kinds)` | 1,209.38 | 144.10 | 2,377.1 | |

Release build, single run per setting, on a shared 24-core Linux machine
under other builds' load. Texts are written into the page's byte budget,
and the search folds case a character at a time. Each `get_source` page
downloads the whole script catalog again, which is most of scenario 9's
time and bytes.

## Limits

- FileMaker Pro and FileMaker Server timings on this workload are unmeasured
  (FileMaker Pro has no `om-author` CLI/MCP interface; the benchmark runs
  against an ephemeral local `om-server`).
- `inspect` with `scripts` included still downloads `[17]` whole because it
  reports per-script `steps` counts and `revision` hashes for every script in
  the file.
- If a related file is hosted on a separate server (not sharing the root
  connection) and edited by another client between consecutive read-only MCP
  calls while no notification arrives on that connection, a reused reader would
  not detect the remote schema change until a write or reconnect clears it.
