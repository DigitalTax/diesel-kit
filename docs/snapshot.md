# Snapshot format v1

A snapshot is the picture of the schema (`Model`) that `generate` diffs against and `migrate`/`check` rely on. It is our
own format (see "Decisions" in `design.md`), implemented in `diesel_kit::snapshot`.

## Where it lives

One folder per migration, the snapshot next to its SQL:

```
migrations/
  0003_add_invoices/
    migration.sql
    snapshot.json      <- the schema AFTER this migration (`snapshot::SNAPSHOT_FILE_NAME`)
```

The snapshot of a migration describes the schema once that migration is applied; the next `generate` reads the one of
the newest migration as the "before" state. `drop` removes the folder, so the snapshot goes with the migration. The
chain is `prev_id` -> `id`; two snapshots with the same `prev_id` are two branches generated in parallel and `check`
reports them. (`migrate` #7 should use this layout; the folder name is its concern, the file name is `snapshot.json`.)

## Document

UTF-8 JSON, two-space pretty-printed, one trailing newline, keys always in the order below, no timestamps, paths or
machine data.

```json
{
  "version": 1,
  "id": "<64 lowercase hex>",
  "prev_id": null,
  "schema": { "schemas": [], "enums": [], "sequences": [], "tables": [], "objects": [] }
}
```

Every item of `enums`, `sequences`, `tables`, `objects` is one object with `schema` and `name` (no `public` default:
it is always written). Optional keys are omitted when empty/false/absent. Column `type` is structured, not a string
(`"integer"`, `{"varchar": 32}`, `{"numeric": {"precision": 10, "scale": 2}}`, `{"enum": {"schema", "name"}}`,
`{"array": <type>}`); defaults are `{"sql": "now()"}` (always SQL text); an index key is
`{"column": "a"}` or `{"expression": "lower(a)"}`. Unknown keys are rejected on read.

### Ordering

Declaration order never leaks into the file:

- **Sorted** (byte order of the name): schemas, enums, sequences, tables, objects (and each object's `depends_on`),
  and inside a table its unique constraints, indexes, checks and foreign keys.
- **Kept, because the order means something**: a table's columns (ordinal position), the columns of a key, unique,
  index or foreign key, `include`, and enum labels (their sort order in PostgreSQL).

### `id` and `prev_id`

`id = hex(SHA-256("diesel-kit snapshot v1" NUL prev_id-or-"" NUL compact-JSON(schema)))`; `prev_id` is `null` for the
first snapshot. Why a hash and not a random UUID (drizzle's choice): regenerating the same schema on a parent
produces the same file, so CI can run `generate` and require no diff, and two machines agree. Hashing the parent
in makes it a chain: a schema that returns to an earlier state still gets a new id. The id covers the file's content as
stored, not a re-normalization, so improving the normalizer later does not invalidate old ids. Reading verifies the
id: a hand-edited snapshot is rejected (`BadId`).

### Versions

`version` is an integer read first, before anything else. The reader dispatches on it (`Snapshot::from_json`); an
unknown version is `UnsupportedVersion`, never a guess. A future v2 adds its own wire types and an upgrade function to
the current model, so the reader keeps accepting v1 files; the writer only writes `CURRENT_VERSION`. A new version is
needed only for a change that older readers would misread; additions that old readers reject (unknown keys are errors)
are also a new version.

## Round trip and what is not stored

`model -> snapshot -> model` equals the canonical model (normalized SQL, literal defaults as SQL, sorted collections)
minus `renamed_from` hints: those are instructions for `generate`, not schema state, so they are never written
(otherwise removing the attribute would change the id of an unchanged schema). Column order is declaration order, the
ordinal position in PostgreSQL, so reordering columns changes the snapshot. `Snapshot::new` does not run
`Model::validate`; callers such as `generate` validate first.

## SQL normalization

Applied to defaults (`sql` kind), generated-column expressions, check expressions, index predicates and index
expressions, so that **spellings of the same SQL compare equal**. A small lexer (no dependency), idempotent:

- whitespace runs and comments (`--`, nested `/* */`) are dropped; tokens are re-spaced canonically (no space around
  `.`, `::`, before `,` `)` `]` or after `(` `[`; none between a word and `(`: `in('a')`, `now()`, `array[1]`);
- unquoted words (keywords, identifiers, casts) are lowercased, as PostgreSQL folds them; `"quoted"` identifiers lose
  their quotes when PostgreSQL would not need them (`"status"` -> `status`) and keep them otherwise (`"Total"`);
- string literals (`'..'`, `$tag$..$tag$`) and their case are untouched; prefixed ones (`B'..'`, `X'..'`, `N'..'`,
  `E'..'`, `U&'..'`) are one token and their prefix is uppercased (`e'..'` -> `E'..'`); two literals separated by
  whitespace with a newline are one literal in SQL and are joined into one; numbers are lowercased;
- operators follow PostgreSQL's lexer, so `a=-1` and `a = -1` both become `a = - 1` (a multi-character operator
  cannot end in `+`/`-` unless it contains one of `~!@#%^&|`?`);
- parentheses around the whole expression are removed (repeatedly, in linear time), since `pg_get_constraintdef` wraps,
  but only when they hold one expression: `(1, 2)` (a row) keeps them.

Not normalized, on purpose: **semantic** equivalence. `x IN ('a','b')` vs `x = ANY (ARRAY['a'::text, 'b'::text])`,
`'draft'` vs `'draft'::status`, inner redundant parentheses, `a + b` vs `b + a`, qualified vs unqualified columns,
constant folding. PostgreSQL rewrites expressions when it stores them (`pg_get_expr`), so no purely textual
normalizer, and no parser that does not know the catalog, can make them equal. `check` therefore does not compare text
against `pg_get_expr`: it replays the migrations in a scratch database and compares the catalog produced by the
schema with the one produced by the migrations (design decision 3), where both sides were rewritten by the same
PostgreSQL. Normalization is what keeps snapshots free of spurious diffs between spellings written by humans.
Typed literal defaults are first turned into SQL text (`0`, `true`, `'it''s'`), so `default(0)`, `default_sql("0")` and `default_sql(" 0 ")` give the same snapshot.
Raw object SQL (`create`/`drop`) and `custom` types are stored verbatim.

### Why not `pg_query`

`pg_query` (libpg_query, PostgreSQL's real parser) would normalize more (it gives a parse tree), but: it builds
PostgreSQL's C sources (needs a C toolchain, adds minutes to every CI build and to users' `cargo install`), it
tracks one PostgreSQL major version's grammar, and, decisively, a tree of what the user wrote still differs from the
tree of what PostgreSQL stores (implicit casts, `IN` -> `ANY`), so it would not give the goal "compare with
`pg_get_expr`" either. As an optional feature it would make snapshot bytes depend on how diesel-kit was built, which
breaks determinism. Revisit if hand-written spelling noise still causes diffs in practice.

## Reading, canonical form and contract details

- A leading UTF-8 BOM is accepted and ignored; `\r\n` line ends are accepted (git `autocrlf`).
- Reading rejects any file that is not byte-for-byte what `to_json` writes (reordered keys, other indentation,
  minified, missing trailing newline): the error says the file is not in canonical form. Edit the schema and run
  `generate`, not the snapshot.
- Reading also canonicalizes the parsed model exactly as `Snapshot::new` does and rejects the file (same error) if that
  changes anything, so a hand-made file with a valid id cannot carry unsorted collections or unnormalized SQL.
- Nested array types collapse to one level (`integer[][]` is `integer[]`; PostgreSQL ignores dimensions).
- `Literal::Number` `NaN`, `Infinity`, `-Infinity` become `'NaN'`, `'Infinity'`, `'-Infinity'`; a text literal with a NUL
  byte is an error (`InvalidSql`) when the snapshot is created.
- Index methods are lowercased and known names map to their variant (`Other("GIN")` is `gin`).
- Type objects omit unset keys: `{"varchar": 32}`, `"varchar_unbounded"`, `{"char": 2}`, `"char_default"`,
  `{"timestamp": {"precision": 3, "with_time_zone": true}}`.

## Errors

`SnapshotError { file, json_path, kind }` names the file and the JSON path (`schema.tables[3].checks[0].expression`):
`Io`, `Malformed` (bad JSON, wrong shape, unknown key or enum value), `UnsupportedVersion`, `BadId`, `InvalidSql`
(unterminated string, quote or comment).
