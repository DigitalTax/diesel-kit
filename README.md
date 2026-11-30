# diesel-kit

Schema-as-code migrations for [Diesel](https://diesel.rs): define the schema once in Rust, generate SQL migrations by
diffing snapshots, apply them safely, and keep Diesel's `schema.rs` in sync. What drizzle-kit is to Drizzle ORM,
for Diesel. PostgreSQL first.

> **Status: pre-release.** Nothing is published yet. The design is in [docs/design.md](docs/design.md) and the work
> for 0.1 is tracked in the [issues](https://github.com/DigitalTax/diesel-kit/issues).

diesel-kit is a community tool by [DigitalTax](https://github.com/DigitalTax); it is not part of the Diesel project.

## Planned commands (0.1)

`generate` · `migrate` · `push` · `pull` · `import-drizzle` · `check` · `drop`, and Diesel's `schema.rs` generated from
the schema. See [docs/design.md](docs/design.md).

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option.
