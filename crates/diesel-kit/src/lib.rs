//! diesel-kit: schema-as-code migrations for Diesel.
//!
//! Pre-release: the design lives in `docs/design.md` and the work for 0.1 is tracked in the GitHub issues.
//!
//! # Defining a schema
//!
//! [`schema!`] compiles a declarative definition, close to Drizzle's `pgTable`, into a [`Model`]: plain data that
//! later stages turn into snapshots, Diesel's `schema.rs` and migrations. Mistakes that can be located in the source
//! (unknown type, duplicate column, foreign key to a missing column...) are compile errors pointing at the token;
//! [`Model::validate`] checks the same rules (and more) on a model however it was built, and returns every problem.
//!
//! ```
//! use diesel_kit::schema;
//!
//! let model = schema! {
//!     schema billing;
//!
//!     enum invoice_status { "draft", "issued", "paid" }
//!
//!     table organizations {
//!         id: uuid().primary_key().default_sql("gen_random_uuid()"),
//!         name: text().not_null(),
//!     }
//!
//!     table invoices {
//!         id: uuid().primary_key().default_sql("gen_random_uuid()"),
//!         organization_id: uuid().not_null().references(organizations.id).on_delete(cascade),
//!         number: varchar(32).not_null(),
//!         status: invoice_status().not_null().default("draft"),
//!         total_cents: bigint().not_null().default(0),
//!         tags: text().array().not_null().default_sql("'{}'"),
//!         created_at: timestamptz(3).not_null().default_sql("now()"),
//!         deleted_at: timestamptz(3),
//!
//!         unique([organization_id, number]).name("invoices_org_number_uq"),
//!         index("invoices_open_idx", [organization_id, created_at.desc()]).where_sql("deleted_at IS NULL"),
//!         check("invoices_total_positive", "total_cents >= 0"),
//!     }
//!
//!     raw bump_epoch {
//!         kind = function,
//!         create = "CREATE FUNCTION bump_epoch() RETURNS trigger AS $$ BEGIN RETURN NEW; END $$ LANGUAGE plpgsql",
//!         drop = "DROP FUNCTION bump_epoch()",
//!         depends_on = [organizations],
//!     }
//! };
//! assert!(model.validate().is_ok());
//! ```
//!
//! The same model can be built without the macro through the builders in [`model`].
//!
//! # DSL reference
//!
//! Items: `schema name;`, `type alias = "sql";` (a named custom type), `enum name { "a", "b" }`,
//! `sequence name { start = 1, increment = 1, min_value = 1, max_value = 9, cache = 1, cycle }`,
//! `columns name { ... }` (a reusable group such as `created_at`/`updated_at`, included in a table with `..name`),
//! `table name { ... }` and `raw name { kind = ..., create = "...", drop = "...", depends_on = [...] }`.
//! Names outside `public` are qualified: `billing.invoices`. `#[renamed_from = "old"]` goes on tables and enums,
//! `#[row_level_security]` on tables.
//!
//! Column types: `smallint integer bigint` (also `int2 int4 int8`), `numeric(p, s)`, `real`, `double`, `boolean`,
//! `text`, `varchar(n)`, `char(n)`, `uuid`, `date`, `time(p)`, `timetz(p)`, `timestamp(p)`, `timestamptz(p)`,
//! `interval(p)`, `bytea`, `json`, `jsonb`, `inet`, `cidr`, `custom("sql")`, a declared `type` alias or enum
//! (`billing.status()` when not in `public`). Column methods: `not_null`, `array` (once per dimension), `default(lit)`,
//! `default_sql("expr")`, `generated_always_as("expr")`, `identity_always`, `identity_by_default`, `primary_key`
//! (implies `not_null`), `unique`, `references(table.column)` followed by `on_delete(..)`, `on_update(..)`
//! (`no_action restrict cascade set_null set_default`), `deferrable`, `initially_deferred`, `fk_name("..")`, and
//! `renamed_from("old")`.
//!
//! Table entries: `primary_key([cols]).name(..)`, `unique([cols]).name(..).nulls_not_distinct()`,
//! `foreign_key([cols]).references(table, [cols])` with the foreign-key methods above plus `name(..)`,
//! `check("name", "expr")`, and `index("name", [cols])` with `unique`, `using(gin)`, `where_sql("..")`,
//! `include([cols])`. Index entries are columns with `asc`, `desc`, `nulls_first`, `nulls_last`, `opclass("..")`, or
//! `sql("expr")` for expressions.
//!
//! Unnamed primary keys, unique constraints and foreign keys get PostgreSQL's default names (`t_pkey`, `t_a_b_key`,
//! `t_a_fkey`). Indexes and checks are always named. A model is defined in **one** `schema!` invocation, so that
//! foreign keys can be checked at compile time.

#![forbid(unsafe_code)]

// Lets the macro's `::diesel_kit::...` paths resolve inside this crate too.
extern crate self as diesel_kit;

pub mod model;
mod validate;

pub use diesel_kit_macros::schema;
pub use model::Model;
pub use validate::{ValidationError, ValidationErrorKind};
