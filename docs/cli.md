# Command line

The CLI runs **inside your project**, so it has your schema compiled in: the same `diesel-kit` version as your crate,
no extra build per command. Add a binary once:

```rust
// src/bin/diesel-kit.rs
fn main() -> std::process::ExitCode {
    diesel_kit::cli::run(my_app::schema_def::schema)
}
```

and run it with `cargo run --bin diesel-kit -- <command>`. A cargo alias makes it shorter:

```toml
# .cargo/config.toml
[alias]
dk = "run --quiet --bin diesel-kit --"
```

`cargo dk generate add_invoices`. `cli::run` is behind the `cli` feature (on by default, it adds `clap` and `toml`);
`default-features = false` leaves only the library.

Starting from an existing database there is no schema yet: use `diesel_kit::cli::run(diesel_kit::Model::new)` for the
`pull`, then add the module it wrote (`mod schema_def;`) and point the binary at its `schema`. The schema function is
only called by the commands that need it.

## Commands

| Command | What it does | Database |
| --- | --- | --- |
| `generate <name> [--no-renames]` | Writes `migrations/<NNNN>_<name>/` ([`generate.md`](generate.md)) and `schema.rs`; prints dangerous statements as warnings | no |
| `schema-rs` | Writes Diesel's `schema.rs` ([`schema-rs.md`](schema-rs.md)) | no |
| `migrate` | Applies pending migrations ([`migrate.md`](migrate.md)) | yes |
| `status` | Lists applied and pending migrations (read only) | yes |
| `push [--yes] [--force] [--no-renames]` | Makes a development database match the schema ([`push.md`](push.md)) | yes + scratch |
| `pull [--schema S]...` | Writes the schema file and the `0000_pull` baseline ([`pull.md`](pull.md)) | yes (read only) |
| `check [--target]` | The CI gate ([`check.md`](check.md)); `--target` also verifies the applied files of the database | scratch (+ yes) |
| `drop <name>` | Removes the newest migration if it was never applied (checked when the database URL is set) | optional |
| `mark-applied <name>` | Records a migration as applied without running it (a pulled baseline) | yes |
| `import-drizzle [--schema S]... [--no-record]` | Continues a Drizzle project ([`import-drizzle.md`](import-drizzle.md)): checks the database against its migrations, writes the schema file and the `0000_drizzle` baseline, records it | scratch + optional |

`generate` and `push` ask whether an ambiguous created item is a rename of a dropped one (or pass `--no-renames`, or
write `renamed_from` in the schema). `push` asks before running statements that lose data (`--yes` skips the question).

## Non-interactive

Nothing is asked when `--non-interactive` is passed, `CI` is set (to anything but empty, `0` or `false`) or stdin is not a
terminal. A decision that would be asked is then an error with exit code 4, and nothing is written.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Success (including "nothing to do") |
| 1 | The command failed: database or file error, invalid schema, a migration that did not apply, an applied migration `drop` refused |
| 2 | Bad arguments or configuration: unknown key, missing database URL variable, `drop` of a migration that is not the newest, `pull` or `import-drizzle` into an existing project, an unreadable Drizzle journal |
| 3 | `check` found failures (printed one per line, with their id) |
| 4 | A decision is needed: an ambiguous rename, a push that loses data, a push to a database with migrations (`--force`), or the user declined |

## `diesel-kit.toml`

Read from the current folder (or `--config <file>`); every key is optional and paths are relative to the file's folder.
Unknown keys are errors.

```toml
migrations = "migrations"          # the migrations folder
schema_rs = "src/schema.rs"        # Diesel's schema.rs, written by generate and schema-rs
rust_enums = true                  # a Rust enum per PostgreSQL enum in schema.rs (as diesel print-schema)
schema_file = "src/schema_def.rs"  # where pull and import-drizzle write the schema
drizzle_dir = "drizzle"            # drizzle-kit's out folder, read by import-drizzle
database_url_env = "DATABASE_URL"  # the variable holding the database URL
scratch_url_env = "DATABASE_URL"   # a server where check and push may CREATE DATABASE (default: database_url_env)
lock_timeout_ms = 5000             # lock_timeout of migrate, check's replay and push (0 disables it)
```

URLs are `postgres://user:password@host:port/db` or `host=.. user=.. dbname=..`, without TLS.

## Secrets

The URL is read from the environment and never printed: errors name the variable (`cannot connect to the database in
DATABASE_URL: ..`), and an unparsable URL is reported without the parser's message, which could quote it.
