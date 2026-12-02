# Changelog

All notable changes to this project are documented here. Versions follow [Semantic Versioning](https://semver.org).

## [0.1.0] - 2026-12-02

First release. PostgreSQL 15 and later.

### Added

- `schema!`: the schema as code (tables, columns, keys, indexes, checks, foreign keys with actions, enums, sequences,
  identity and generated columns, raw SQL objects with dependencies), validated at compile time and by
  `Model::validate`.
- `generate`: diffs the last snapshot against the schema and writes the SQL migration; renames from `renamed_from` or
  an interactive prompt, never guessed.
- `schema-rs`: Diesel's `schema.rs` from the schema, offline, matching `diesel print-schema`.
- `migrate` / `status` / `mark-applied`: pending by name, applied files verified by hash, an advisory lock, one
  transaction per migration (opt-out for `CREATE INDEX CONCURRENTLY`), `lock_timeout`.
- Dangerous-migration lint (squawk rules) with `-- diesel-kit: allow <rule> -- <reason>` acknowledgements.
- `check`: the CI gate; replays the migrations in a scratch database and compares them with the schema.
- `pull`: an existing database into the schema and a baseline migration.
- `push`: syncs a development database without writing a migration.
- `drop`: removes the newest migration if it was never applied.
- `import-drizzle`: continues a Drizzle project from a verified baseline, seed data included.
- The command line (`diesel_kit::cli::run`) and `diesel-kit.toml`.

[0.1.0]: https://github.com/DigitalTax/diesel-kit/releases/tag/v0.1.0
