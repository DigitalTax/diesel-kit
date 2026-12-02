# generate

`diesel_kit::generate` turns "last snapshot -> schema in Rust" into a PostgreSQL migration. Three layers: `diff(old, new,
resolver) -> Vec<Change>` (pure, deterministic), `render(&[Change]) -> String`, and the thin file layer
(`plan`, `generate`, `write_migration`, `latest_snapshot`). The CLI ([`cli.md`](cli.md)) calls `plan` and `write_migration` (so an unanswered rename prompt writes nothing); `generate` returns `Option<Generated { path, lint }>`: the new folder and the
dangerous-statement report of its SQL (`docs/lint.md`); `migrate` (#7) reads the folders.

## Output layout

```
migrations/
  0001_initial_schema/
    migration.sql
    snapshot.json
```

The folder is `<NNNN>_<slug>`: `NNNN` is one more than the highest number among the folders of `migrations/` (zero
padded to at least four digits, so names sort as text and as numbers; a gap or a hand-written folder without a snapshot
still counts), the slug is the user's name lowercased, with runs of anything but ASCII letters and digits turned into
one `_` (60 characters at most). `generate` never overwrites a folder. The snapshot's `prev_id` is the `id` of the
newest folder that has a `snapshot.json`. Nothing changed means no folder (`None`).

`migration.sql` has no `--> statement-breakpoint` markers: every statement ends with `;` and blocks are separated by a
blank line. **#7 must run the file as one script (one transaction)**; `CREATE INDEX CONCURRENTLY` is never emitted.
Every table, enum, sequence and index is named schema-qualified and quoted, `public` included (`"public"."mood"`,
also in column types, `SET DATA TYPE` and `USING`), so a migration does not depend on the runner's `search_path`.
Snapshots and `schema.rs` keep the canonical spelling. Raw SQL is emitted as written.

A label added with `ALTER TYPE .. ADD VALUE` cannot be used before commit. If the same migration also uses it in a
column default, check, index predicate or raw object that mentions the quoted label, `generate` fails with
`EnumValueUsed`: generate the enum change on its own first (two migrations). The detection is textual (the quoted label
inside new or changed items of tables that have a column of that enum, and raw objects that `depends_on` it).

## Ordering

One list per phase, concatenated in this order (inside a phase: sorted by name, the model is canonical):

1. drop raw objects that were removed or must be recreated and depend on tables (triggers, policies, views, grants), in
   reverse dependency order; 2. create schemas; 3. renames (enums, tables, sequences, columns, constraints, indexes);
4. create enums, add labels, begin enum recreation; 5. create/alter sequences; 6. create raw objects that depend on no
   table (extensions, functions: column defaults and checks may use them); 7. drop foreign keys that are removed,
changed, touched (below) or between dropped tables; 8. drop checks, unique constraints, primary keys, indexes; 8b. `DROP EXPRESSION` of generated columns that become plain next to a changed base;
9. drop columns; 10. create tables (columns, primary key, unique, checks); 11. alter columns (default, identity,
expression, type, nullability, in an order that keeps each step valid); 12. add columns; 13. add primary keys, unique
constraints, checks; 14. create indexes; 15. add foreign keys (after everything they point at exists, so cycles are
fine); 16. row level security; 17. create raw objects that depend on tables; 18. drop tables; 19. drop removed raw
objects that depend on no table; 20. drop enums (including `<name>__dk_old`); 21. drop sequences; 22. drop schemas.

Exceptions to the numbering, each only when the migration needs it: *reused names* (a dropped table, sequence, enum or
index whose name another object of the migration takes) are dropped right after the renames of tables, enums,
sequences and columns (with the foreign keys that point at a dropped table), before the renames of constraints and
indexes; and a raw object that a column default, check, index or generated column calls is dropped and created in the
middle, after the columns were altered (see below).

Rules behind it: a foreign key is dropped and re-added when it changed, when a column it uses changes type, or when the
referenced table loses or changes a primary key / unique key / unique index. When a column's generated expression
changes it is dropped and added (PostgreSQL cannot alter it), and every constraint and index of that table is rebuilt.
Raw objects that depend on a recreated enum, or on a table that loses or retypes a column, are recreated too, if they
have `drop` SQL. A raw object whose `create`, `kind` or `drop` changed is dropped and created again; one that must be
dropped without `drop` SQL is an error (`MissingDropSql`); a `depends_on` loop is `DependencyCycle`.

## Enums

Labels only inserted (the old order is a subsequence of the new one): `ADD VALUE .. BEFORE|AFTER ..`. Anything else
(label removed or reordered) is the recreate path: rename the type to `<name>__dk_old`, create the new type, and for
every column using it: drop default, `SET DATA TYPE new USING col::text::new` (arrays: `col::text[]::new[]`), set the
default again; checks and expression/partial indexes of those tables are dropped and re-added around it (PostgreSQL
would deparse them against the old type); the old type is dropped last. Rows holding a removed label make the cast
fail: that is data loss for #6 to flag.

## Renames

Only from `renamed_from` (read from the *new* model: snapshots never store it) or an injected `RenameResolver`.
`renamed_from` means "in the same schema, this old name"; if the old name is not among the dropped items it is ignored
(the attribute may stay after the rename was generated). Tables, enums and columns: created and dropped items of the
same kind (and table, for columns) left after the hints are ambiguous; with no resolver `generate` fails with
`AmbiguousRenames` listing every created item and its candidates (`AlwaysCreate` answers "create" to all, for
`--no-renames`). Moving a table or enum to another schema is a rename the resolver must answer (`SET SCHEMA`).
Sequences, indexes and constraints have no hint: a created and a dropped one with an identical definition are offered
to the resolver; with none they are dropped and created. The exception: when a table was renamed, such pairs inside it
are renamed without asking (so `t_pkey` becomes `t2_pkey` instead of rebuilding the key). Renames are applied to the old
model first, and the rest of the diff runs on the result, so a renamed table or column is compared with its new
definition.

## Known limits

- Column order drift: columns are added at the end, so a new column in the middle, or a changed generated expression
  (drop + add), leaves the database with a different column order than a fresh one. The snapshot keeps declaration
  order. **`check` (#8) must compare columns by name, not by position.**
- Check, index and generated expressions that mention a renamed column are compared after renaming the column in the
  old text the way PostgreSQL does (`sqlnorm::rename_column`: quoting aware, bare identifiers only; qualified names
  such as `t.col`, calls, cast targets and typed-literal prefixes are left alone). An expression that still differs is
  rebuilt, which is correct but churns.
- Renames that need a temporary name (swapping two names, or `renamed_from` onto a name that is dropped in the same
  migration) fail with `RenameConflict`; split them into two migrations.
- Types without an assignment cast get `USING col::new`; `custom` types always do.
- Nothing is emitted as `NOT VALID`: the model has no such flag.

## Dependent objects

- **Raw objects.** A raw object whose `create`, `kind` or `drop` changed is dropped and created again, and so is every
  raw object that `depends_on` it. If either has no `drop` SQL the result is `MissingDropSql` (as for any object that
  must be dropped). Objects that depend on a rebuilt enum or on a table that loses or retypes a column are recreated
  only when they have `drop` SQL; without it PostgreSQL refuses the `ALTER`/`DROP` when the migration runs (for
  instance dropping a column used by a view): that fails loudly and is allowed.
- **Functions used by table items.** When a recreated raw object is *called* by a column default, check, index
  predicate or expression, or generated column (matched by the object's name with the sqlnorm tokens: `name(` in
  `public`, `schema.name(` anywhere; quoting aware), those items are dropped first and added again after the object
  exists (the object is dropped and created in the middle of the list, after the column alterations). Anything
  `diesel-kit` cannot see (a function used inside another function, a new table whose default calls it) is not
  rewritten: `DROP FUNCTION` runs without `CASCADE` and fails when the migration runs. **Nothing is ever dropped with
  `CASCADE`.**
- **Generated columns** are derived data. When a column they read is dropped, retyped (or its enum recreated), or when
  their own type or expression changes, the generated column is dropped before and added again after; a generated
  column that becomes a plain column in such a change keeps its values: `ALTER COLUMN .. DROP EXPRESSION` runs first, in
  its own phase between dropping constraints/indexes (8) and dropping columns (9), before the base column is dropped,
  retyped or its enum recreated.
- **Sequences.** `ALTER SEQUENCE` lists every option; PostgreSQL checks the current value against new bounds, so the
  statement is a `DO` block that adds `RESTART` (at the new start, like a fresh sequence) only when the sequence was never
  called (`is_called`); a sequence in use keeps its value and the statement fails loudly if it falls outside the new
  range.
- **Reused names.** A table, sequence, enum or index that is dropped while another object takes its name (a lookup
  table replaced by an enum of the same name, an index name of a dropped table, a constraint renamed onto the name of a
  dropped index) is dropped before the create or rename, together with the foreign keys that pointed at it, when
  nothing that survives depends on it (a default that mentions the sequence, a column of the enum, a unique index or
  key). Otherwise `RenameConflict`: split the change into two migrations. This is deliberately conservative: a sequence
  whose name is reused while a surviving default that mentioned it is removed in the same migration is also a
  `RenameConflict`. `RenameConflict` also covers swaps (`a -> b`,
  `b -> a`) and `renamed_from` onto a name that is still in use.
- **Duplicate unique constraints.** `CREATE TABLE` silently drops a unique constraint on the same columns as the primary
  key or as an earlier unique constraint (same `NULLS NOT DISTINCT`); `ADD CONSTRAINT` keeps it. Generated SQL keeps
  every constraint of the model: `CREATE TABLE` carries the non-redundant ones and the rest are added with
  `ADD CONSTRAINT` right after, so a fresh table and a migrated one agree.
- **Type changes with no cast.** A type change with no assignment cast emits `USING col::newtype`; when PostgreSQL has no
  cast either (`integer` -> `uuid`) the migration fails loudly when it runs. It is never silently skipped.
