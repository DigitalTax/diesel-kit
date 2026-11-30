# diesel-kit design

diesel-kit is to [Diesel](https://diesel.rs) what drizzle-kit is to Drizzle ORM. Diesel keeps doing queries; diesel-kit
owns the schema and its migrations. PostgreSQL first.

## Commands (0.1)

| Command | What it does |
|---|---|
| `generate` | Diffs the schema defined in Rust against the last snapshot and writes the SQL migration. Asks rename-or-drop locally; fails in CI unless the schema says `renamed_from`. |
| `migrate` | Applies pending migrations with `lock_timeout`, an advisory lock and one transaction per migration. |
| `push` | Development: applies the schema to a database without writing a migration. |
| `pull` | Introspects an existing database and writes the schema in Rust. |
| `import-drizzle` | Reads a Drizzle project (`drizzle/` folder, journal, snapshots, `drizzle.__drizzle_migrations`) and continues from it without breaking history. |
| `check` | CI: schema and migrations agree (replayed in a scratch database), applied files were not edited, no dangerous migration. |
| `drop` | Removes a migration that was never applied, and its snapshot. |
| `schema.rs` | Diesel's `schema.rs` is always generated from the schema definition, offline. |

`studio` (a local web UI for the data) is planned after 0.1.

## Decisions

1. **Schema definition.** A declarative macro, close to Drizzle's `pgTable`: columns with defaults, indexes, checks,
   foreign keys with actions, enums, and named raw-SQL objects (triggers, functions, RLS policies). It compiles to the
   snapshot and to Diesel's `schema.rs` without a database. Diesel's `table!` cannot be the source of truth: it has no
   defaults, indexes, checks or FK actions.
2. **Snapshot format.** Our own, versioned. Importers for Drizzle's Postgres v7 format now and v8 when it is stable, so
   we are not tied to a format that is changing.
3. **Diffing.** `generate` diffs snapshots (fast, deterministic, offline). `check` replays every migration into a scratch
   database and compares it with the schema, which also catches hand-written SQL the snapshots cannot see.
4. **Renames.** `renamed_from = "old_name"` in the schema, visible and reviewable in the pull request. Interactive prompt
   locally; in CI missing information is an error, never a guess. Nothing infers renames by similarity.
5. **Migrations table.** Our own (seeded from `__drizzle_migrations` on import). A migration is pending when its **name**
   is not applied (not by timestamp, which silently skips older migrations merged from a branch); hashes of applied
   files are verified; an advisory lock prevents two runners; one transaction per migration with a per-file opt-out for
   `CREATE INDEX CONCURRENTLY`.

## Safety

Dangerous changes (adding `NOT NULL` without a default, drops, type changes that rewrite a table, locking index builds)
are detected with [`squawk_linter`](https://crates.io/crates/squawk-linter) rules and need an explicit acknowledgement
in the migration. `migrate` sets `lock_timeout` so a migration waiting for a lock fails instead of queueing the whole
application behind it.

## Testing

Tests are written by someone other than the author of the change and try to break it. The main check is differential:
for the same schema change, the database produced by diesel-kit's migration must match the one produced by
drizzle-kit's.
