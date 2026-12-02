# diesel-kit design

diesel-kit is to [Diesel](https://diesel.rs) what drizzle-kit is to Drizzle ORM. Diesel keeps doing queries; diesel-kit
owns the schema and its migrations. PostgreSQL first.

## Commands (0.1)

| Command | What it does |
|---|---|
| `generate` | Diffs the schema defined in Rust against the last snapshot and writes the SQL migration. Asks rename-or-drop locally; fails in CI unless the schema says `renamed_from`. |
| `migrate` | Applies pending migrations ([`migrate.md`](migrate.md)) with `lock_timeout`, an advisory lock and one transaction per migration. |
| `push` | Development: applies the schema to a database without writing a migration. |
| `pull` ([docs/pull.md](pull.md)) | Introspects an existing database and writes the schema in Rust plus a baseline snapshot. |
| `import-drizzle` ([docs/import-drizzle.md](import-drizzle.md)) | Replays a Drizzle project's migrations (`drizzle/` folder, journal), checks the database against them and `drizzle.__drizzle_migrations`, and continues from a baseline without breaking history. |
| `check` ([docs/check.md](check.md)) | CI: schema and migrations agree (replayed in a scratch database), applied files were not edited, no dangerous migration. |
| `drop` | Removes a migration that was never applied, and its snapshot. |
| `schema.rs` | Diesel's `schema.rs` is always generated from the schema definition, offline ([`schema-rs.md`](schema-rs.md)). |

`studio` (a local web UI for the data) is planned after 0.1.

## Decisions

1. **Schema definition.** A declarative macro, close to Drizzle's `pgTable`: columns with defaults, indexes, checks,
   foreign keys with actions, enums, and named raw-SQL objects (triggers, functions, RLS policies). It compiles to the
   snapshot and to Diesel's `schema.rs` without a database. Diesel's `table!` cannot be the source of truth: it has no
   defaults, indexes, checks or FK actions.
2. **Snapshot format.** Our own, versioned. Importers for Drizzle's Postgres v7 format now and v8 when it is stable, so
   we are not tied to a format that is changing. Specified in [`snapshot.md`](snapshot.md).
3. **Diffing.** `generate` diffs snapshots (fast, deterministic, offline). `check` replays every migration into a scratch
   database and compares it with the schema, which also catches hand-written SQL the snapshots cannot see.
4. **Renames.** `renamed_from = "old_name"` in the schema, visible and reviewable in the pull request. Interactive prompt
   locally; in CI missing information is an error, never a guess. Nothing infers renames by similarity.
5. **Migrations table.** Our own (seeded from `__drizzle_migrations` on import). A migration is pending when its **name**
   is not applied (not by timestamp, which silently skips older migrations merged from a branch); hashes of applied
   files are verified; an advisory lock prevents two runners; one transaction per migration with a per-file opt-out for
   `CREATE INDEX CONCURRENTLY`.

## Schema definition contract

Minimum supported PostgreSQL: 15. Where PostgreSQL's behaviour differs between versions, the rule says which is used.

- **Types.** The canonical spelling of a type (`SqlType`'s `Display`, used in snapshots and migrations) is what
  PostgreSQL's `format_type()` prints: `character varying(n)`, `character(n)`, `numeric(p,s)` (`numeric(p,0)` without a
  scale), `timestamp(3) without time zone`, `time with time zone`, `integer[]` (array dimensions are not part of a
  type). Enum names are schema-qualified outside `public` and quoted only when PostgreSQL's `quote_identifier` would
  quote them (uppercase, special characters, non-unreserved keywords; the union of PostgreSQL 15-17 keywords).
- **Identifiers.** Names are kept exactly as written and generated SQL always quotes identifiers. Validation enforces
  PostgreSQL's rules for every identifier, including enum labels and raw-object names: at most 63 **bytes**, no NUL
  byte. `public` is never declared as a schema.
- **Default names.** Unnamed primary keys, unique constraints and foreign keys get the names PostgreSQL gives them
  (`ChooseRelationName` / `ChooseConstraintName` / `makeObjectName`): `t_pkey`, `t_a_b_key`, `t_a_b_fkey`, clipped to 63
  bytes on a character boundary (the longer of table and columns first), and numbered (`_key1`, `_fkey1`) when the name
  is taken by another object of the same table. The name is chosen when the key is added to its `Table`. `validate()`
  never rejects a schema because of the length of a default name.
- **Primary keys.** The `schema!` macro makes the columns of a table-level `primary_key([...])` `NOT NULL`, as PostgreSQL
  does. A model built by hand must say `not_null()` itself; `validate()` reports the column otherwise
  (`NullablePrimaryKey`).
- **Validation** rejects what PostgreSQL rejects: constraint names shared inside a table (checks, foreign keys, primary
  and unique keys), enum defaults that are not labels, literal defaults the column type cannot read, foreign keys between
  incompatible types (PostgreSQL's btree operator families and implicit casts, for the built-in types; `custom` types are
  never rejected), impossible sequences, more than 1600 columns in a table, more than 32 columns in an index (with
  `INCLUDE`), unique constraint or foreign key, and `renamed_from` pointing at a name another table, enum or sequence
  of the schema uses, or shared by two items.
- **Macro.** Items of one `schema!` can come in any order, including `schema billing;` after its first use. The macro
  reports every semantic error it finds, but a *syntax* error stops at the first one (`syn` stops parsing), so it can
  hide the errors that follow it; fix it and the rest appear.
- **Size.** The expansion is a sequence of statements, one function per table, not one chained expression, so rustc's
  time and memory grow linearly with the schema and building the model uses constant stack. A 230-table schema with
  60 columns per table compiles in 2 s in debug (14 s in release), 500 x 60 in 4 s (30 s), and builds on a 2 MiB
  thread. `validate()` is linear in the size of the model.

### Known differences from PostgreSQL

- Default names are made unique among the objects of their own table only; a table, sequence or index of another
  table that already has the name PostgreSQL would pick is reported as `DuplicateName` instead of being numbered.
- Keyword quoting uses the union of PostgreSQL 15-17 keywords (`json` is quoted although 15 does not quote it).

See [`generate.md`](generate.md) for how `generate` orders statements, renames and lays out files.

## Safety

Dangerous changes (adding `NOT NULL` without a default, drops, type changes that rewrite a table, locking index builds)
are detected with [`squawk_linter`](https://crates.io/crates/squawk-linter) rules and need an explicit acknowledgement
in the migration (rules and syntax in [`lint.md`](lint.md)). `migrate` sets `lock_timeout` so a migration waiting for a lock fails instead of queueing the whole
application behind it.

## Testing

Tests are written by someone other than the author of the change and try to break it. The main check is differential:
for the same schema change, the database produced by diesel-kit's migration must match the one produced by
drizzle-kit's.
