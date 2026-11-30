# schema.rs generation

`Model::schema_rs` turns a [`Model`](../crates/diesel-kit/src/model.rs) into the text of Diesel's `schema.rs`, offline
and deterministically (the same model always gives the same bytes).

```rust
use diesel_kit::schema_rs::SchemaRsOptions;

let out = model.schema_rs(&SchemaRsOptions::default())?;
std::fs::write("src/schema.rs", &out.source)?;
if let Some(feature) = out.column_feature.cargo_feature() {
    println!("enable the `{feature}` feature of diesel ({} columns)", out.max_columns);
}
```

## What it is equivalent to

Equivalence is to `diesel print-schema` run with rustfmt's default configuration. `schema_rs` does its own layout (it
emulates the wrapping rustfmt applies), so the output does not depend on the user's `rustfmt` or `rustfmt.toml`.

The output matches what `diesel print-schema` prints, with default options, for a database migrated from the same
model. Reference: `diesel_cli` **2.4.0** (`print_schema.rs`, `infer_schema_internals/*`), the output formatted by the
`rustfmt` it pipes the schema through. A differential run against a PostgreSQL 16 database (88-column table, enums in
two schemas, arrays, composite keys, several foreign keys to one table, odd names) was byte-identical.

- `public` tables come first at the top level; every other schema with tables follows as `pub mod <schema> { .. }`
  (the same text as one `diesel print-schema --schema <schema>` run). Foreign keys across schemas give no `joinable!`
  (each schema is its own run).
- Tables are sorted by name (byte order). Tables starting with `__` are skipped, as print-schema does.
- Names: characters outside `[A-Za-z0-9_]` collapse to `_`, a leading digit gets `table_`/`column_`/`Type`/`Variant`,
  Rust keywords and `table`, `columns`, `is_nullable`, `__x` get a trailing `_`, a column named like its table too;
  `#[sql_name = ".."]` appears whenever the Rust name differs.
- Types: PostgreSQL's `udt_name` in UpperCamelCase (`int4` -> `Int4`, `bpchar` -> `Bpchar`, `timestamptz` ->
  `Timestamptz`). Types Diesel has no SQL type for (`timetz`, `tsvector`, enums, ...) become `pub mod sql_types` structs
  with `postgres_type(name = .., schema = ..)` (the schema is omitted for `public`), imported per table with
  `use super::sql_types::X;`. `varchar(n)` and `char(n)` add `#[max_length = n]` (not for arrays); arrays are
  `Array<Nullable<T>>`; nullable columns `Nullable<..>`; primary-key and `not_null` columns are not nullable.
- `joinable!` only for a foreign key of **one** column to the **single-column** primary key of another table, and only
  when it is the only foreign key between those two tables in either direction (several keys to one table, reciprocal
  keys, self references and compound keys are skipped).
- `allow_tables_to_appear_in_same_query!` lists all the tables of the schema (print-schema's default), one line when
  `rustfmt` keeps it on one; otherwise, when every name has at most 10 characters, rustfmt packs the names on shared lines
  (up to 100 columns), and one name per line when some is longer.
- No doc comments: print-schema writes them only with `--with-docs`, and the model has no database comments.
- Tables without a primary key are an error (`SchemaRsError::NoPrimaryKey`): print-schema fails the same way.

## Rust enums

Diesel 2.4 has a native derive, `diesel::deserialize`-style `diesel::types::Enum`, and `diesel print-schema` **does**
emit a Rust enum per PostgreSQL enum by default (`pub mod rust_types`, variants renamed with `#[diesel(rename = ..)]`).
So they are part of the equivalent output and on by default. `SchemaRsOptions::rust_enums(false)` is
`--no-generate-rust-enum-types`. Enums without labels stay plain custom types, as in print-schema.

## Column count

Diesel's `table!` supports 32 columns by default. `SchemaRs::column_feature` says what the widest table needs:
`64-column-tables` or `128-column-tables` (`ColumnCountFeature::cargo_feature` returns the name).

- More than 128 columns is an error (`SchemaRsError::TooManyColumns`): Diesel 2.4.0's `custom-count-column-tables`
  does not build (`recursion limit reached in impl_sql_type!`), so there is no feature to report.
- Tables of roughly 100 to 128 columns also need `#![recursion_limit = "256"]` at the root of the user's crate (rustc
  reports `overflow evaluating the requirement ... ValidGrouping`). 256 is enough for 128 columns; the test suite uses
  512. `schema.rs` itself cannot set it.

## Known differences from print-schema

- Per-schema modules are ordered by the byte order of the schema name, after the `public` items.
- print-schema misreads an enum named `_x` (it takes it for an array of `x`) and an array of an enum whose name has 63
  bytes (the array type's name is cut and no longer found). `schema_rs` keeps the correct output.
- Names that cannot be generated as valid Rust are errors, where print-schema emits code that does not compile:
  names that map to no identifier (`InvalidName`: a label or type like `🦀`, `-` or `_`, which becomes `_`), non-ASCII type
  names (`diesel::sql_types::SqlType`'s derive panics on them), a table with more than 128 columns (`TooManyColumns`),
  and items of one module with one name (`ModuleNameClash`): schemas `a b` and `a_b`, a table named like a schema
  module, a table or schema named `sql_types` or `rust_types` next to the generated modules. A column named like the
  type of a column of the same table (`ColumnNameClash`) is refused too.
- Bidirectional control characters (`U+202A..U+202E`, `U+2066..U+2069`) in names and labels are written escaped
  (`\u{202e}`), because rustc denies them in literals; print-schema writes them raw.
- `rust_enums(false)` skips the variant checks (no variants are emitted), so labels such as `A` and `a` do not clash.
- Custom types spelled `character`, `char` or `bit` without a length get `#[max_length = 1]`, as print-schema does
  (`information_schema` reports the length); the `bpchar` udt name on its own has none. `bit(3)` and `varchar(10)` give
  their length too, and precision modifiers inside a name (`timestamp(3) with time zone`) are ignored.

- Two PostgreSQL types with the same Rust name in one module (`a.status`, `b.status`) are an error; print-schema keeps
  one silently and the output does not compile.
- Two enum labels with the same Rust variant name are an error (print-schema emits duplicate variants).
- Two columns of a table that get the same Rust name (`a b` and `a_b`), a column named like something `diesel::table!`
  (2.4) defines itself (`q`, `star`, `diesel`, `dsl`, `all_columns`, `SqlType`, `AllColumns`, `BoxedQuery`,
  `BoxedCloneQuery`; `table`, `columns` and `__x` already get a trailing `_`), and two tables of one schema with the
  same Rust name (`a b` and `a_b`) are errors (`ColumnNameClash`, `TableNameClash`); print-schema emits code that does
  not compile. The list of macro names is read from `diesel_derives` 2.4.0 and may grow in later Diesel versions.
- Enum labels (and names) containing a backslash or control character are written as an escaped literal; print-schema
  writes them raw, which means something else (or does not parse).
- A `Custom(sql)` type is read as `[schema.]name[(..)][[]]`; the common `format_type()` spellings (`integer`, `double
  precision`, ...) are mapped to their `udt_name`. A schema-qualified type keeps its schema (`extensions.ltree` becomes
  `schema = "extensions"`; Diesel's own types such as `citext` get no definition at all). A custom type with no schema is assumed to live in `public`, except
  the built-in `pg_catalog` ones that Diesel has no type for (`tsvector`, `timetz`, ...), which print-schema reports as
  `schema = "pg_catalog"`. 
- Views are not modelled, so `--include-views` has no counterpart. Domains are never custom types (the default).
