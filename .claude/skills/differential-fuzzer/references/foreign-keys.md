# Foreign key mode

```bash
cargo run --bin differential_fuzzer -- --seed 12345 --profile foreign-keys   # implies --foreign-keys
cargo run --bin differential_fuzzer -- --seed 12345 --profile ddl --foreign-keys
```

`--foreign-keys` runs both engines with `PRAGMA foreign_keys=ON`, generates
foreign keys (column and table constraints, composite keys, self-references,
all five actions, `DEFERRABLE INITIALLY DEFERRED`, cross-type columns),
upserts, `PRAGMA defer_foreign_keys` (set ON or OFF, or read), and child
values that hit existing parent keys. After every statement it compares
`PRAGMA foreign_key_check` on both engines, and after DDL it compares the
foreign keys of every table. `--profile foreign-keys`
turns the mode on by itself. The state dumps and `minimized.sql` carry the
mode as `PRAGMA foreign_keys=...` lines, so the probe and the shrinker replay
them with foreign keys on.

The generator also builds the foreign key shapes in `sql_gen::FkShape`
(composite keys, composite primary key parents, cascade chains, RESTRICT and
CASCADE siblings, self and mutual references, SET DEFAULT children,
cross-type keys, deferred keys, cross-schema keys, triggers on key tables):
while the schema lacks a shape that applies to the dialect, it favors the
statement that builds the shape (CREATE TABLE, or CREATE TRIGGER for a
trigger) and builds one. At the end of the run the results table shows, per
shape, how many statements wrote to a table of it. `--require-fk-shapes`
fails a run that completes without a write to a table of every shape that
applies; a run that stops on an oracle failure reports that failure.
