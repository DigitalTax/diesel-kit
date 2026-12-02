# diesel-kit

Schema-as-code migrations for [Diesel](https://diesel.rs): define the schema once in Rust, generate SQL migrations by
diffing snapshots, apply them safely, and keep Diesel's `schema.rs` in sync. What drizzle-kit is to Drizzle ORM,
for Diesel. PostgreSQL first.

> **Status: 0.1.** PostgreSQL 15+ only. The design is in [docs/design.md](docs/design.md); changes are in the
> [CHANGELOG](CHANGELOG.md).

diesel-kit is a community tool by [DigitalTax](https://github.com/DigitalTax); it is not part of the Diesel project.

## Quick start

In a crate that uses Diesel with PostgreSQL:

```sh
cargo add diesel-kit
```

Define the schema (`src/schema_def.rs`, declared with `pub mod schema_def;` in `src/lib.rs`):

```rust
pub fn schema() -> diesel_kit::Model {
    diesel_kit::schema! {
        table users {
            id: bigint().primary_key().identity_always(),
            email: text().not_null().unique(),
            created_at: timestamptz(3).not_null().default_sql("now()"),
        }
    }
}
```

Add the command line as a binary of your crate, so it has the schema compiled in (`my_app` is your crate's name):

```rust
// src/bin/diesel-kit.rs
fn main() -> std::process::ExitCode {
    diesel_kit::cli::run(my_app::schema_def::schema)
}
```

Then:

```sh
cargo run --bin diesel-kit -- generate init             # migrations/0001_init/ and src/schema.rs
DATABASE_URL=postgres://user:pass@localhost/app \
  cargo run --bin diesel-kit -- migrate                  # apply it
cargo run --bin diesel-kit -- --help                     # every command, with examples
```

Already have a database or a Drizzle project? Start with `pull` ([docs/pull.md](docs/pull.md)) or `import-drizzle`
([docs/import-drizzle.md](docs/import-drizzle.md)).

## Commands

`generate` · `migrate` · `status` · `push` · `pull` · `import-drizzle` · `check` · `drop` · `mark-applied` ·
`schema-rs`. All optional settings live in `diesel-kit.toml`.

See [docs/cli.md](docs/cli.md) (commands, `diesel-kit.toml`, exit codes) and [docs/design.md](docs/design.md);
dangerous-migration rules are in [docs/lint.md](docs/lint.md); applying migrations is in
[docs/migrate.md](docs/migrate.md); the CI gate is in [docs/check.md](docs/check.md); starting from an existing database
is in [docs/pull.md](docs/pull.md); syncing a development database is in [docs/push.md](docs/push.md); moving from Drizzle is in
[docs/import-drizzle.md](docs/import-drizzle.md).

## Defining the schema

The schema is written once, in Rust, with a declarative macro close to Drizzle's `pgTable`; it compiles into a plain
data model (`diesel_kit::Model`) that the other commands consume. Errors point at the offending token.

```rust
let model = diesel_kit::schema! {
    columns timestamps {
        created_at: timestamptz(3).not_null().default_sql("now()"),
        updated_at: timestamptz(3).not_null().default_sql("now()"),
    }

    table organizations {
        id: uuid().primary_key().default_sql("gen_random_uuid()"),
        name: text().not_null(),
        ..timestamps,
    }

    table invoices {
        id: uuid().primary_key().default_sql("gen_random_uuid()"),
        organization_id: uuid().not_null().references(organizations.id).on_delete(cascade),
        number: text(),
        unique([organization_id, number]).nulls_not_distinct(),
        index("invoices_open_idx", [organization_id]).where_sql("number IS NULL"),
    }
};
model.validate().expect("valid schema");
```

See the crate documentation for the full syntax.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option.
