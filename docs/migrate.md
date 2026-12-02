# Applying migrations

`migrate::migrate(&mut postgres::Client, dir, &Options) -> Result<Report, MigrateError>` applies every pending
`<NNNN>_<slug>/migration.sql` of `dir`; `migrate::status(..)` only reads and returns `Status { applied, pending }`.
The library never prints (the CLI does: [`cli.md`](cli.md)). The client is the sync [`postgres`](https://crates.io/crates/postgres) crate,
without TLS: the caller builds the connection.

## Migrations table

Created `IF NOT EXISTS` by `migrate` (under the lock), never by `status`:

```sql
CREATE TABLE diesel_kit.migrations (
    name        text PRIMARY KEY,                       -- folder name, <NNNN>_<slug>
    sha256      text NOT NULL,                          -- lowercase hex of the bytes of migration.sql
    applied_at  timestamptz NOT NULL DEFAULT now(),
    duration_ms bigint NOT NULL
);
```

## Pending

A migration is pending when its **name is not in the table**, never by timestamp or number. An older migration merged
from a branch after newer ones were applied is applied on the next run, in folder (numeric) order.

## Hash check

Before anything runs, every applied migration is checked against its folder: a different sha256 is
`MigrateError::Edited { name }`, a folder that is gone is `MigrateError::Missing { name }`. Nothing is applied after
either error. To change an applied migration, add a new one.

## Recording a migration without running it

`migrate::mark_applied(&mut Client, dir, name) -> Result<(), MigrateError>` inserts the row of `name` (the file's sha256,
duration 0) and runs none of its SQL. It is for a database that already has what the migration creates: the baseline
`0000_pull` ([`pull.md`](pull.md)) on the database it was pulled from, staging or production. It takes the advisory lock
(released on every path), creates `diesel_kit.migrations` if missing, and verifies the applied ones like `migrate`.
Errors: `NotFound` (no folder with a `migration.sql`), `AlreadyApplied`, `EarlierUnapplied { unapplied }` (recording it
would skip older migrations). It does **not** check that the database matches the migration.

## Dropping a migration

`migrate::drop_migration(dir, name, Option<&mut Client>) -> Result<(), MigrateError>` deletes the folder of `name`
(everything in it), so the previous snapshot is the latest again and the next `generate` plans from it and reuses the
number. Only the **newest** migration (in folder order) can be dropped: the ones after it were planned on top of it
(`NotLatest { latest }`). `name` must be a folder name exactly as listed (`NotFound` otherwise, so no path tricks).

With a client it takes the advisory lock, refuses a migration recorded in `diesel_kit.migrations` (`AlreadyApplied`)
and deletes while holding the lock, so a concurrent `migrate` cannot apply it in between. A database without the table
has nothing applied; the table is never created. Without a client nothing checks the database: the CLI ([`cli.md`](cli.md)) passes
one whenever a database URL is configured. Nothing is deleted on error.

## Lock

Session advisory lock `pg_advisory_lock(0x6469657365_6c6b74)` (`migrate::LOCK_KEY`, the bytes of `dieselkt`), taken
before the table is read and released at the end, also on error. A second runner waits (the session `lock_timeout`
is set to 0 while it waits), then finds nothing pending.

## Files

- `migration.sql` must be UTF-8 (anything else is `MigrateError::Io`). A leading BOM is stripped before executing; the
  stored sha256 covers the raw bytes, BOM included.
- A `<NNNN>_<name>` folder without a regular `migration.sql` is an error (`Io`, naming it) in `migrate` and `status`.
  Plain files and other names are ignored.
- Transaction-control statements (`BEGIN`, `START TRANSACTION`, `COMMIT`, `END`, `ROLLBACK`, `ABORT`,
  `PREPARE TRANSACTION`, `COMMIT/ROLLBACK PREPARED`) are rejected in every pending migration, before anything runs:
  `MigrateError::TransactionControl { name, line }`. `SAVEPOINT`, `RELEASE` and `ROLLBACK TO` are fine. Detection is
  lexer-based, so text inside strings, comments and `$$` bodies does not count.
- Nothing guards against a migration that truncates or drops `diesel_kit.migrations`; don't.

## Session state

Before the first migration the caller's session-level settings (`pg_settings` with source `session`) are saved. After
every migration, successful or not, and at the end, `migrate` runs `RESET ALL` and re-applies them. So a session-level
`SET` in a migration (`search_path`, `role`...) does not carry over to the next one or to the caller: put it at the top
of each file that needs it (or use `SET LOCAL`).

## Transactions

Each migration runs in its own transaction, with `SET LOCAL lock_timeout`, and its row is inserted in the same
transaction: a failure rolls back both. Migrations applied before the failing one stay applied;
`MigrateError::Db { migration, sqlstate, message }` names the failing one.

### Opt-out: `-- diesel-kit: no-transaction`

For statements PostgreSQL refuses inside a transaction (`CREATE INDEX CONCURRENTLY`), put this comment as the first
non-blank line of `migration.sql` (anywhere else it is a lint `BadComment`). The statements then run one by one
(split with the same lexer as the linter, so `;` in strings, `E'..\'..'` strings and `$$` bodies is safe), outside a transaction, with a
session `lock_timeout` that is restored afterwards. The row is inserted only after all of them succeed. If one fails
the migration may be partially applied and has no row (the same if recording the row fails): `MigrateError::PartiallyApplied` says so. Write these
migrations to be idempotent (`CREATE INDEX CONCURRENTLY IF NOT EXISTS`) and drop the `INVALID` index a failed
`CONCURRENTLY` leaves behind before running it again.

## `lock_timeout`

`Options::lock_timeout` (default 5 s; only `Duration::ZERO` disables it, any smaller non-zero value rounds up to 1 ms, and values above PostgreSQL's maximum, `i32::MAX` ms, are clamped to it) applies to every statement of every migration: a
migration that waits longer for a lock fails with SQLSTATE `55P03` instead of queueing the application's queries
behind it. The failed migration is rolled back; run again when the lock is free.
