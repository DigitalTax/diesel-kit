# push

`diesel_kit::push::push` makes a development database match the schema without writing a migration (like
`drizzle-kit push`). The library never prints and never asks; the CLI ([`cli.md`](cli.md)) shows what it returns and confirms.

```rust
use diesel_kit::push::{self, Options, PushError};

match push::push(&mut client, &scratch_config, &schema, None, &Options::default()) {
    Ok(None) => {}                       // already matches
    Ok(Some(pushed)) => { /* pushed.sql ran, in one transaction */ }
    Err(PushError::Destructive { statements, .. }) => {
        // show `statements`, ask, then call again with Options::default().allow_destructive(true)
    }
    Err(e) => return Err(e.into()),
}
```

## How it compares

Both sides are compared as PostgreSQL stores them. The schema is rendered (`generate::plan` from empty) into a
scratch database on the server of `scratch` (the role needs `CREATE DATABASE`). The database is named
`dk_push_<pid hex>_<nanoseconds hex>_<n>` and dropped `WITH (FORCE)` on every path. Then the scratch database and the
target are both read with `pull::introspect` ([`pull.md`](pull.md)) and diffed with `generate::diff`. So a default,
check or index predicate written differently from PostgreSQL's own text (`default("draft")` against
`'draft'::status`) is not a change, and **a second push finds nothing to do**.

Everything `introspect` reads is compared: every schema except `pg_*`, `information_schema`, `diesel_kit` and those
owned by extensions. What is in the target but not in the schema is dropped. What `introspect` refuses (partitioned
tables, rules...; see `pull.md`) makes the push fail with `PushError::Pull`.

Renames: the `renamed_from` hints of the schema are kept on the tables, enums and columns of the same name.
`resolver` (the same `RenameResolver` as `generate`) settles the remaining ambiguous renames. Without one they are
`PushError::Generate(Ambiguous..)`.

## Safeguards

- **Migrations applied**: a database with rows in `diesel_kit.migrations` is managed by `migrate`, so the push is
  `HasMigrations { applied }`. `Options::force(true)` pushes anyway; the table itself is never touched.
- **Data loss**: `DROP TABLE`, `DROP COLUMN`, `DROP SEQUENCE`, a column type change and an enum whose labels are
  removed or reordered (it is recreated and the columns are cast) come back as `Destructive { sql, statements }`
  (the first line of each), and nothing runs. `Options::allow_destructive(true)` runs them. The lint rules about locks
  (`CREATE INDEX` without `CONCURRENTLY`...) do not apply: this is a development database.
- **One transaction**: the SQL runs in one transaction with `SET LOCAL lock_timeout` (`Options::lock_timeout`, default
  5 s). A failure (`PushError::Db { sqlstate, .. }`, e.g. `23502` when `SET NOT NULL` meets a `NULL`) rolls
  everything back.
- **Lock**: it holds `migrate`'s advisory lock, so it never runs at the same time as `migrate`, `mark_applied` or
  `drop_migration`. The caller's session settings are restored afterwards.
