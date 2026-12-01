# check

`diesel_kit::check::check(scratch, dir, schema, target, options)` is the CI gate: it runs **every** check and reports
every failure (a `CheckReport`; empty `failures` = pass). The library never prints; the CLI (#13) prints each failure's
message and exits non-zero when there is any. `CheckError` (exit as a tool error, not a check failure) means a check
could not run: unreadable folder, invalid schema, scratch server unreachable.

## Requirements

- `scratch`: a `postgres::Config` (no TLS) of a server where the role can `CREATE DATABASE` and `DROP DATABASE`.
  Nothing else is needed. `check` creates two databases named `dk_check_<pid>_<time>_<n>` and always drops them
  (`WITH (FORCE)`), also after errors and panics. Use the **same PostgreSQL major version as production**, with the
  extensions your migrations use available.
- `target` (optional): a connection to a real database; it is only read (`migrate::status`).

## Failures

| id | meaning | fix |
| --- | --- | --- |
| `schema-not-generated` | `plan(last snapshot, schema)` is not empty. Lists each pending change. | Run `diesel-kit generate` and commit the migration. |
| `dangerous-migration` | Statements flagged by `docs/lint.md` without an `allow` comment: `<migration>:<line>: <rule>: <message>`. | Make them safe (the help text says how) or add `-- diesel-kit: allow <rule> -- <reason>` on the line before. |
| `lint-invalid` | A `-- diesel-kit:` comment is malformed or names an unknown rule, so the migration cannot be linted. | Fix the comment. |
| `replay-failed` | A migration does not apply to an empty database (replayed with `migrate`, same transactions). Names the migration and PostgreSQL's error. `replay-drift` is skipped (a note says so). | Fix the migration so that it works after the previous ones. |
| `replay-drift` | Replaying all migrations and rendering the schema from empty give different catalogs: hand-written SQL the snapshots cannot see. Grouped per object, with `only after migrations` / `only in schema` lines. | Declare the change in the schema and `generate`, or revert it in a new migration. Column order and identity sequence names are not compared. |
| `applied-edited` | `target` has the migration applied but its file's sha256 differs. | Restore the file; put the change in a new migration. |
| `applied-missing` | `target` has the migration applied but its folder is gone. | Restore it from version control. |

`applied-*` stop at the first migration found (as `migrate` does). The catalog compared is `diesel_kit::catalog`
(schemas, enums, sequences, tables, columns, constraints, indexes, functions, triggers, policies, views, extensions);
the `diesel_kit` schema is excluded.
