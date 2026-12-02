# pull

`diesel_kit::pull` reads an existing PostgreSQL database (`pg_catalog`) and writes its schema in Rust plus an initial
snapshot, so a project with no diesel-kit history can start using it. Three layers; the library never prints:

```rust
use diesel_kit::pull::{self, Options};

// 1. database -> Model (this is also what `push` diffs against the schema)
let model = pull::introspect(&mut client, &Options::default())?;
// 2. Model -> the text of a `schema!` definition
let source = pull::to_rust(&model);
// 3. both, and the files: `src/schema_def.rs` and `migrations/0000_pull/{migration.sql,snapshot.json}`
let pulled = pull::pull(&mut client, "src/schema_def.rs", "migrations", &Options::default())?;
```

`Options::schemas([..])` limits the read; the default is every schema that is not `pg_*`, `information_schema` or
`diesel_kit`, and does not belong to an extension (an unknown name is `PullError::UnknownSchema`). Objects owned by an
extension (its tables, types, functions) are never read: the extension itself is, as a raw object.

The read is one `REPEATABLE READ`, read-only transaction with `search_path = pg_catalog`, so the text PostgreSQL deparses
(defaults, checks, index expressions, function bodies) is schema-qualified and the same whatever the session was.

## What is read

| In the database | In the model |
| --- | --- |
| schemas (not `public`), enums (labels in order) | `schemas`, `Enum` |
| sequences, standalone and owned by a column | `Sequence`; only options that differ from `CREATE SEQUENCE`'s defaults (an `integer` sequence keeps its range as explicit bounds, its type is not modelled; `OWNED BY` is not modelled, so the rendered sequence is standalone) |
| tables, columns | `Table`, `Column`: `format_type()` types incl. arrays, `numeric(p,s)`, `varchar(n)`, `timestamptz(p)`; enums as `Enum`; anything else (domains, extension types, ranges) as `custom` |
| defaults | always `DefaultValue::Sql` (the snapshot stores SQL text anyway); generated (stored) columns; identity `ALWAYS` / `BY DEFAULT` (with default options only) |
| primary keys (composite too), unique constraints (`NULLS NOT DISTINCT` included), checks, foreign keys (actions, deferrable, composite) | `PrimaryKey`, `Unique`, `Check`, `ForeignKey` |
| indexes | `Index`: method, unique, partial (`where`), expressions, `INCLUDE`, opclass, `DESC`, `NULLS FIRST/LAST` |
| row level security enabled | `Table::rls_enabled` |

Names are PostgreSQL's, exactly: quoted identifiers, reserved words, unicode. `to_rust` writes bare words when it can
and strings otherwise, and leaves out a constraint name when PostgreSQL would choose the same one. Everything is sorted
(by name, byte order; columns by position), so the output is deterministic.

## What becomes raw SQL

Raw objects (`SqlObject`) hold the database's own definition (`pg_get_functiondef`, `pg_get_triggerdef`,
`pg_get_viewdef`, `pg_get_constraintdef`, `pg_get_indexdef`), with `drop` SQL and `depends_on` so `generate` orders and
recreates them:

- functions and procedures (`prokind` `f`, `p`); overloads are named `name(args)`
- triggers (a disabled or replica trigger gets its `ALTER TABLE .. DISABLE/ENABLE .. TRIGGER`), policies
- views, with their options (`security_barrier`, `check_option`...)
- extensions (`CREATE EXTENSION IF NOT EXISTS .. WITH SCHEMA ..`), domains (base type, `COLLATE`, default, `NOT NULL`, checks)
- privileges on tables and views that differ from the owner's default (`GRANT` / `REVOKE`)
- storage options of a primary key or unique constraint's index (`ALTER INDEX .. SET (fillfactor..)`; the constraint stays in the model)
- what the typed model cannot express: `FORCE ROW LEVEL SECURITY`, storage options (`ALTER TABLE .. SET (fillfactor..)`),
  `REPLICA IDENTITY NOTHING|FULL`, exclusion constraints, `NOT VALID` or `NO INHERIT` checks, `MATCH FULL` or
  `ON DELETE SET NULL (cols)` foreign keys, deferrable unique constraints, indexes with a storage option, a tablespace,
  a collation per column, `NULLS NOT DISTINCT` (unique index) or that are `INVALID`

Raw objects are named `<table>.<name>` for what hangs off a table (clipped to 63 bytes with a hash when longer), and the
object's own name otherwise. Functions, views and domains depend on every extension; dependencies PostgreSQL records
(`pg_depend`: views, `BEGIN ATOMIC` functions, policies, a domain's checks and default, so a function a domain calls is created first) and the table a trigger or policy is on are listed in
`depends_on`. A function's body is not parsed: a `LANGUAGE sql` function that reads a table the model creates later is
not ordered after it (plpgsql is checked at run time, so it does not matter).

## What is an error (`PullError::Unsupported { object, reason }`)

Never dropped silently. Partitioned tables and partitions, table inheritance, unlogged tables, materialized views,
foreign tables, composite, range and base (including shell) types, a column whose type is a table's row type, aggregate
and window functions, rules, event triggers, statistics objects, user collations, operators, operator classes and
families, text search configurations, dictionaries, parsers and templates, conversions, casts, virtual generated columns,
columns with their own collation, identity columns with non-default sequence options, a primary key that is deferrable
or has `INCLUDE`, `REPLICA IDENTITY USING INDEX`, privileges granted by a role that is not the owner, an enum named like
a built-in type of the macro (`text`, `int`...).

With `Options::schemas` the pulled schemas must be self-contained: anything a pulled object uses that lives in a schema
that is not pulled (an enum, a domain, a function or sequence in a default, a foreign-key target...; found through
`pg_depend`, not through function bodies) is `Unsupported`, as is an extension installed in such a schema. Extension
members, `pg_catalog` and `public` extensions are fine.

## Concurrent DDL

The `pg_get_*` functions read the live catalog, not the transaction's snapshot, so DDL running during the read can make
it fail halfway ("cache lookup failed", a NULL where there never is one). `introspect` repeats the whole read up to three
times, each on a fresh snapshot, and then returns `PullError::ConcurrentDdl`: rerun when no DDL is running. It never
panics and never returns a half-read model.

## Not read

Comments, ownership (the pulled schema is created by whoever runs it; roles in `GRANT` must exist), tablespaces of tables,
column storage and statistics targets, privileges on schemas, sequences, functions, types and columns, default privileges,
publications and subscriptions, and data (sequence values included). `pull` validates the model
([`Model::validate`](../crates/diesel-kit/src/validate.rs)) before writing, so a database `generate` would refuse is an
error here (`PullError::Invalid`).

## The files and the baseline

`pull(client, schema_file, migrations_dir, options)` writes (the source database is only read):

```
src/schema_def.rs                        pub fn schema() -> diesel_kit::Model { diesel_kit::schema! { .. } }
migrations/0000_pull/snapshot.json       the schema as it is now
migrations/0000_pull/migration.sql       a header comment + the SQL that creates the whole schema from empty
```

It refuses to run when `schema_file` exists or `migrations_dir` has any entry (`SchemaFileExists`, `HasHistory`): it
starts a project, it never overwrites or joins one. Nothing is written when introspection or validation fails.

`0000_pull` is a **baseline**: its SQL is what `generate` would write for the pulled schema against an empty one. So a
**fresh** database (a developer's, CI) gets the schema from a plain `migrate`, and `check` replays it without drift.

A database that **already has** the schema (the one pulled from, staging, production) must not run it. Record it once
instead, without running anything:

```rust
diesel_kit::migrate::mark_applied(&mut client, "migrations", "0000_pull")?;
```

`mark_applied` does **not** verify that the database matches the baseline: compare it yourself (`check` with a
`target`, or a catalog diff) before relying on it. See [`migrate.md`](migrate.md). The CLI exposes it as `diesel-kit mark-applied 0000_pull` ([`cli.md`](cli.md)).

## Round trip

The contract tested (`tests/pull.rs`, PostgreSQL 15, 16 and 17) for a database with enums in two schemas, a domain,
sequences, identity and generated columns, composite keys, partial / expression / `INCLUDE` / opclass indexes, checks,
deferrable foreign keys, odd names, RLS, policies, triggers, a view, extensions and grants:

1. `introspect` -> `to_rust` -> compiled by the macro is an equal `Model`;
2. `plan(snapshot of the model, that model)` is empty, so `generate` right after `pull` writes nothing;
3. rendering the model into an empty database gives the same `catalog::dump` (column order and identity sequence names
   aside, as in `check`) and introspecting it gives the same model.

Known differences of the rendered database: owners (the role that runs it), and a `serial` column's sequence is
standalone (no `OWNED BY`), so the catalog has one more `sequence` line.
