# CodSpeed allocation tracking in CI

`.github/workflows/codspeed-memory.yml` runs every profile in both journal modes under CodSpeed's memory instrument. Benchmarks are in `perf/memory/codspeed/` and named `<mode>/<workload>/<total-ops>`, at 1x/2x/4x scale plus an 8x `-checkpoint` variant that lowers `mvcc_checkpoint_threshold` to 16 KiB and ends with `PRAGMA wal_checkpoint(TRUNCATE)`. WAL auto-checkpoints at 1000 frames.

The `footprint` bench keeps 1, 8 or 32 databases (`databases[N]`, each opened with one connection that reads its table), connections (`connections[N]`) or prepared statements (`statements[N]`) open at the same time. The WAL database files are made before the measurement. Its peak grows with the memory that one database, connection or statement keeps. `sorted_rows[N]` sorts a table of 1,000 or 10,000 rows by a column that has no index, so its peak grows with the memory of one sorted row. `spilled_sorted_rows[100000]` does the same sort with the smallest page cache, so the sorter writes three sorted runs to a file. `joined_rows[10000]` joins two tables of 10,000 rows on a column that has no index, so the join keeps the rows of one table in a hash table and probes it for each row of the other table. `written_pages[N]` writes 1,500 or 6,000 pages in one transaction (the larger one does not fit in the page cache), and `large_row_writes[1000000]` inserts and updates a row with a BLOB of 1 MB; their peaks show how many copies of the pages and of the row a write keeps. `schema_tables[200]` opens a database that has 200 tables with ten columns and three indexes each, so its peak shows the memory of the schema. `value_lists[1000]` prepares an `INSERT` of 1,000 rows and a `SELECT` with an `IN` list of 1,000 values, so its peak shows the memory of one value while the engine compiles a statement. `pushed_rows[10000]` and `pushed_blob[1000000]` push 10,000 new rows, and one new row with a BLOB of 1 MB, from a synced database to a stub of the remote, so their peaks show how many copies of the changed rows the sync engine keeps. The workloads are in `perf/memory/src/footprint.rs` and `perf/memory/src/sync_push.rs`.

The bench crate has no `[[bin]]` targets. Cargo builds bins (panic=abort in release) next to benches (panic=unwind), and the duplicated `turso_sdk_kit` units then collide on output filenames.

```bash
cargo bench -p memory-benchmark-codspeed --bench memory_profiles -- --test   # one pass of each benchmark
cargo codspeed build -m memory -p memory-benchmark-codspeed --features codspeed   # what CI runs
```

Plain `cargo bench` samples each full workload, which is slow; add `-- --test` for one pass.
