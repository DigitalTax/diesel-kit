# import-drizzle

`diesel_kit::drizzle::import_drizzle` (CLI: `diesel-kit import-drizzle`) moves a Drizzle project to diesel-kit without
breaking its history: the database it runs on keeps every row and records one baseline, `generate` has nothing to
write and `migrate` nothing to run.

```rust
let imported = diesel_kit::drizzle::import_drizzle(
    "drizzle",                // drizzle-kit's `out` folder: meta/_journal.json and <tag>.sql
    &scratch_config,          // a server where the role may CREATE DATABASE
    Some(&mut live_client),   // the database the project ran Drizzle on (None: files only)
    "src/schema_def.rs",
    "migrations",
    &diesel_kit::drizzle::Options::default(),
)?;
```

## How

1. **Journal.** `meta/_journal.json` (PostgreSQL dialect) gives the migrations in order. Each one is `<tag>.sql`.
   Drizzle's snapshots are **not** read. They miss hand-written migrations, raw SQL and data changes, and the replay
   below sees all of them.
2. **Applied.** With `live`, every journal entry must have a row in `drizzle.__drizzle_migrations`, matched by
   `created_at` = the journal's `when` as Drizzle's migrator does (`Options::migrations_schema` /
   `migrations_table` for a custom `migrationsSchema` / `migrationsTable`; one in `public` is not supported).
   Missing ones are `NotApplied`: run `drizzle-kit migrate` first. An applied migration whose file hash changed is
   reported in `Imported::edited` (the database is still compared below).
3. **Replay.** The migrations run, one transaction each, in a scratch database (`dk_import_*`, dropped on every path).
   A migration that fails there is `Replay { migration }`.
4. **Model.** The replay is read with `pull::introspect` ([`pull.md`](pull.md)): tables, enums, sequences, functions,
   triggers, policies, views, RLS, grants. What `pull` refuses, `import_drizzle` refuses.
5. **Drift.** With `live`, the real database (without Drizzle's migrations schema) is read the same way and diffed
   against the replay. Any difference is `Drift { changes }`: the statements that would make it match the migrations.
   Fix the database or the migrations; nothing is guessed.
6. **Files.** `schema_file` (the `schema!` definition) and `migrations/0000_drizzle/` with the snapshot and a
   `migration.sql` that creates the schema from empty, **plus the data the migrations left**. Rows in the replay can
   only come from the migrations (seed data such as tax rates). They are inserted table by table in foreign-key order
   (`INSERT .. OVERRIDING SYSTEM VALUE SELECT .. FROM json_populate_recordset(..)`, without generated columns), and
   used sequences are `setval`'d. Tables in a foreign-key loop that both have rows are `DataCycle`. As for `pull`,
   `schema_file` must not exist and `migrations` must be empty.
7. **Record.** With `live` and `Options::record` (default), `0000_drizzle` is recorded as applied there
   (`migrate::mark_applied`), without running it. If that fails the files are already written: run
   `diesel-kit mark-applied 0000_drizzle`.

The `drizzle/` folder and `drizzle.__drizzle_migrations` are left alone. Delete them once the move is done.

## Other databases

Every other database the project runs on (staging, each developer's) records the baseline too, after checking it is
up to date with Drizzle: run `import-drizzle --no-record` against it to check (it writes files, so do it in a scratch
checkout), then `diesel-kit mark-applied 0000_drizzle`. A fresh database just runs `migrate`.

## Limits

- Volatile defaults in seed rows (`gen_random_uuid()`, `now()`) take the replay's values: a fresh database's seed rows
  have different ids and timestamps from production's (they would with Drizzle too).
- Row triggers run when the baseline inserts the seed data, as they did when the migrations inserted it.
- Data changes against existing rows (`UPDATE`, `DELETE`) only matter for the replay, which starts empty.
