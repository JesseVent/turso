# PostgreSQL mode

`--dialect postgres` compares Turso's PostgreSQL frontend (tursopg) with a
real PostgreSQL server. The fuzzer runs the frontend in process through the
`turso_pg` crate, with foreign keys on. It needs a server URL in `PG_DSN` or
`--pg-dsn`; `with-postgres.sh` starts one in Docker:

```bash
postgres/conformance/with-postgres.sh cargo run -p differential-fuzzer --bin differential_fuzzer -- \
    --dialect postgres --seed 12345 --profile foreign-keys -n 1000
```

Each run creates and drops its own database (`dfz_<seed>_<pid>`) with the
schemas `public`, `auth` and `billing`. The oracle compares the outcome kind
(rows, command or error), the SQLSTATE (known gaps are allow-listed in
`fuzzer/pg/oracle.rs`), the rows as multisets, and the transaction state.
After writes and DDL it compares every table and checks that tursopg has no
orphan rows; after DDL it also compares the catalogs. There is no shrinker:
`simulator-output/test.sql` holds the full history, with the command that
reproduces the run and the setup statements, and `psql -f` replays it on an
empty database. After a divergence, the line after the failing statement is
`-- FAILED: the statement above diverged.`

The generator writes valid, type-correct PostgreSQL: PostgreSQL types,
schema-qualified tables (also tables of the same name in two schemas) and
typed expressions. `--profile foreign-keys` (or `--foreign-keys`) adds
cross-schema foreign keys, upserts and child values that hit parent keys; in
PostgreSQL mode that profile keeps to writes, upserts, transactions,
savepoints and DDL with simple conditions and SELECTs, which tursopg handles
like PostgreSQL.
