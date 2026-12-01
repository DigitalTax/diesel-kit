# Dangerous-migration lint

`generate` and `check` flag statements that lock a table or lose data in production. The rules are
[`squawk_linter`](https://crates.io/crates/squawk-linter) rules (pinned `=2.40.1`, the newest release whose MSRV
matches this workspace), run over the **SQL text**, so hand-edited migrations are covered like generated ones.

## API

- `lint::lint_sql(sql) -> Result<Report, LintError>`: one migration.
- `lint::lint_migrations(dir) -> Result<Vec<MigrationReport>, LintError>`: every `<NNNN>_<name>/migration.sql`.
- `generate::plan` fills `Migration::lint` with the report of the SQL it renders, and `generate::generate` returns it
  in `Generated { path, lint }`. The migration is written anyway; the caller prints `lint.unacknowledged` as warnings.
  Nothing is printed from the library.
- `check` (#8) fails when any report has `unacknowledged` findings. `acknowledged` ones are reported separately, with
  their reason.

A malformed `allow` comment is a `LintError`, not a finding. SQL that squawk cannot parse is a finding
(`unparsable-statement`), so `plan` and `generate` never fail on it and `check` fails closed. squawk's own
`squawk-ignore` comments are ignored: only `diesel-kit: allow` acknowledges.

## Rules

The rule id is the squawk rule name. The SQL is assumed to run in a transaction, so a table created earlier in the same
migration is not an existing table: no index, constraint, foreign key, default or required-column finding on it (it
has no rows yet). Names are compared qualified: `a.n` is not `b.n`, and an unqualified name only matches an
unqualified one.

| Id | Flags |
| --- | --- |
| `adding-required-field` | `ADD COLUMN .. NOT NULL` without a default (`DEFAULT NULL` is no default) |
| `adding-not-nullable-field` | `ALTER COLUMN .. SET NOT NULL` (scans the table under lock) |
| `ban-drop-column` | `DROP COLUMN` |
| `ban-drop-table` | `DROP TABLE` |
| `changing-column-type` | `ALTER COLUMN .. TYPE` (may rewrite the table) |
| `adding-field-with-default` | `ADD COLUMN` with a volatile default (rewrites the table) |
| `require-concurrent-index-creation` | `CREATE INDEX` without `CONCURRENTLY` on an existing table |
| `constraint-missing-not-valid` | `ADD CONSTRAINT` (check) validated under lock; add it `NOT VALID`, then `VALIDATE` in a separate migration (in the same transaction the lock is kept) |
| `adding-foreign-key-constraint` | `ADD FOREIGN KEY` validated under lock |
| `unparsable-statement` | A statement squawk cannot parse, so it was not checked (raw SQL, new syntax) |

The rules come from squawk 2.40.1 (`squawk-linter`, pinned).

`CREATE INDEX CONCURRENTLY` cannot run inside a transaction: when the migration runs as one script in a transaction,
acknowledge `require-concurrent-index-creation` with the reason (for example "table is empty").

## Limits

A statement with more than `lint::MAX_NESTING` (100) nested parentheses or brackets, or more than
`lint::MAX_STATEMENT_TOKENS` (100,000) tokens, is not parsed: it is an `unparsable-statement` finding. Parsing runs on
a thread with a large stack, so hostile input cannot abort the process.

## Acknowledging a finding

A line comment in the run of `--` lines immediately above the statement (no blank line in between):

```sql
-- diesel-kit: allow ban-drop-column -- unused since release 2.3, data archived
ALTER TABLE "public"."users" DROP COLUMN "legacy_id";
```

- Form: `-- diesel-kit: allow <rule-id> -- <reason>` (the prefix and `allow` are case-insensitive, spaces around the
  `:` are free). Only real `--` comments count, never text inside strings, dollar quotes or `/* */`; `\r`, `\n` and
  `\r\n` all end the comment; one rule per line, several lines for several rules.
- The reason is required. An empty reason leaves the finding unacknowledged, with a message saying so.
- It covers only that rule, in the next statement.
- An unknown rule id, or a `-- diesel-kit:` comment of another shape, is an error.
- It attaches to exactly the next statement, even with several statements on one line.
- A leading UTF-8 BOM is ignored. `lint_migrations` reads only `<NNNN>_<name>` folders, in numeric order, and wraps
  an error in `LintError::InFile` with the file.
