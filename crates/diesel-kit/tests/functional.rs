//! Every documented DSL construct expands to the documented model, built here independently with the public builders,
//! and `SqlType` renders the way PostgreSQL spells each type (`format_type()` output, checked on PostgreSQL 17).
#![allow(clippy::unwrap_used, clippy::too_many_lines, reason = "tests")]

mod common;

use common::known_failure;
use diesel_kit::model::{
    Check, Column, Deferral, Enum, ForeignKey, IdentityKind, Index, IndexColumn, IndexMethod,
    Literal, Model, NullsOrder, ObjectName, PrimaryKey, ReferentialAction, Sequence, SqlObject,
    SqlObjectKind, SqlType, Table, Unique,
};
use diesel_kit::schema;

fn public(name: &str) -> ObjectName {
    ObjectName::public(name)
}

#[test]
fn crate_doc_example_expands_to_the_documented_model() {
    let model = schema! {
        schema billing;

        enum invoice_status { "draft", "issued", "paid" }

        table organizations {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            name: text().not_null(),
        }

        table invoices {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            organization_id: uuid().not_null().references(organizations.id).on_delete(cascade),
            number: varchar(32).not_null(),
            status: invoice_status().not_null().default("draft"),
            total_cents: bigint().not_null().default(0),
            tags: text().array().not_null().default_sql("'{}'"),
            created_at: timestamptz(3).not_null().default_sql("now()"),
            deleted_at: timestamptz(3),

            unique([organization_id, number]).name("invoices_org_number_uq"),
            index("invoices_open_idx", [organization_id, created_at.desc()]).where_sql("deleted_at IS NULL"),
            check("invoices_total_positive", "total_cents >= 0"),
        }

        raw bump_epoch {
            kind = function,
            create = "CREATE FUNCTION bump_epoch() RETURNS trigger AS $$ BEGIN RETURN NEW; END $$ LANGUAGE plpgsql",
            drop = "DROP FUNCTION bump_epoch()",
            depends_on = [organizations],
        }
    };
    let tstz = SqlType::Timestamp {
        precision: Some(3),
        with_time_zone: true,
    };
    let expected = Model::new()
        .with_schema("billing")
        .with_enum(Enum::new(public("invoice_status"), ["draft", "issued", "paid"]))
        .with_table(
            Table::new(public("organizations"))
                .column(Column::new("id", SqlType::Uuid).not_null().default_sql("gen_random_uuid()"))
                .column(Column::new("name", SqlType::Text).not_null())
                .primary_key(PrimaryKey::new(["id"])),
        )
        .with_table(
            Table::new(public("invoices"))
                .column(Column::new("id", SqlType::Uuid).not_null().default_sql("gen_random_uuid()"))
                .column(Column::new("organization_id", SqlType::Uuid).not_null())
                .column(Column::new("number", SqlType::Varchar(Some(32))).not_null())
                .column(
                    Column::new("status", SqlType::Enum(public("invoice_status")))
                        .not_null()
                        .default_literal("draft"),
                )
                .column(Column::new("total_cents", SqlType::BigInt).not_null().default_literal(0))
                .column(Column::new("tags", SqlType::Text.array()).not_null().default_sql("'{}'"))
                .column(Column::new("created_at", tstz.clone()).not_null().default_sql("now()"))
                .column(Column::new("deleted_at", tstz))
                .primary_key(PrimaryKey::new(["id"]))
                .unique(Unique::new(["organization_id", "number"]).named("invoices_org_number_uq"))
                .foreign_key(
                    ForeignKey::new(["organization_id"], public("organizations"), ["id"])
                        .on_delete(ReferentialAction::Cascade),
                )
                .index(
                    Index::new(
                        "invoices_open_idx",
                        [IndexColumn::column("organization_id"), IndexColumn::column("created_at").desc()],
                    )
                    .where_clause("deleted_at IS NULL"),
                )
                .check(Check::new("invoices_total_positive", "total_cents >= 0")),
        )
        .with_object(
            SqlObject::new(
                public("bump_epoch"),
                SqlObjectKind::Function,
                "CREATE FUNCTION bump_epoch() RETURNS trigger AS $$ BEGIN RETURN NEW; END $$ LANGUAGE plpgsql",
            )
            .drop_sql("DROP FUNCTION bump_epoch()")
            .depends_on([public("organizations")]),
        );
    assert_eq!(model, expected);
    assert_eq!(model.validate(), Ok(()));
}

#[test]
fn readme_example_compiles_and_validates() {
    let model = schema! {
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
    assert_eq!(model.validate(), Ok(()));
    let orgs = model.find_table(&public("organizations")).unwrap();
    let names: Vec<&str> = orgs.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id", "name", "created_at", "updated_at"]);
    let invoices = model.find_table(&public("invoices")).unwrap();
    assert_eq!(
        invoices.uniques,
        [Unique::new(["organization_id", "number"])
            .named("invoices_organization_id_number_key")
            .nulls_not_distinct()]
    );
}

#[test]
fn numeric_with_a_negative_scale() {
    // PostgreSQL 15+: numeric(5, -2) rounds to hundreds; format_type() prints numeric(5,-2).
    let model = schema! {
        table t { a: numeric(5, -2), b: decimal(1000, -1000) }
    };
    let cols = &model.tables[0].columns;
    let num = |precision, scale| SqlType::Numeric { precision, scale };
    assert_eq!(cols[0].ty, num(Some(5), Some(-2)));
    assert_eq!(cols[1].ty, num(Some(1000), Some(-1000)));
    assert_eq!(cols[0].ty.to_string(), "numeric(5,-2)");
    assert_eq!(model.validate(), Ok(()));
}

#[test]
fn empty_invocation_is_an_empty_model() {
    assert_eq!(schema! {}, Model::new());
}

#[test]
fn every_builtin_type_and_alias_maps_to_its_sql_type() {
    let model = schema! {
        table t {
            a: smallint(), b: int2(), c: integer(), d: int(), e: int4(), f: bigint(), g: int8(),
            h: numeric(), i: numeric(10), j: numeric(18, 4), k: decimal(5, 2),
            l: real(), m: float4(), n: double(), o: double_precision(), p: float8(),
            q: boolean(), r: bool(), s: text(), u: varchar(), v: varchar(40), w: char(), x: char(2),
            y: uuid(), z: date(), aa: time(), ab: time(3), ac: timetz(), ad: timetz(6),
            ae: timestamp(), af: timestamp(0), ag: timestamptz(), ah: timestamptz(3),
            ai: interval(), aj: interval(2), ak: bytea(), al: json(), am: jsonb(), an: inet(), ao: cidr(),
            ap: custom("citext"), aq: custom("vector(3)"),
        }
    };
    let time = |precision, with_time_zone| SqlType::Time {
        precision,
        with_time_zone,
    };
    let ts = |precision, with_time_zone| SqlType::Timestamp {
        precision,
        with_time_zone,
    };
    let num = |precision, scale| SqlType::Numeric { precision, scale };
    let expected = [
        SqlType::SmallInt,
        SqlType::SmallInt,
        SqlType::Integer,
        SqlType::Integer,
        SqlType::Integer,
        SqlType::BigInt,
        SqlType::BigInt,
        num(None, None),
        num(Some(10), None),
        num(Some(18), Some(4)),
        num(Some(5), Some(2)),
        SqlType::Real,
        SqlType::Real,
        SqlType::DoublePrecision,
        SqlType::DoublePrecision,
        SqlType::DoublePrecision,
        SqlType::Boolean,
        SqlType::Boolean,
        SqlType::Text,
        SqlType::Varchar(None),
        SqlType::Varchar(Some(40)),
        SqlType::Char(None),
        SqlType::Char(Some(2)),
        SqlType::Uuid,
        SqlType::Date,
        time(None, false),
        time(Some(3), false),
        time(None, true),
        time(Some(6), true),
        ts(None, false),
        ts(Some(0), false),
        ts(None, true),
        ts(Some(3), true),
        SqlType::Interval { precision: None },
        SqlType::Interval { precision: Some(2) },
        SqlType::Bytea,
        SqlType::Json,
        SqlType::Jsonb,
        SqlType::Inet,
        SqlType::Cidr,
        SqlType::Custom("citext".into()),
        SqlType::Custom("vector(3)".into()),
    ];
    let got: Vec<SqlType> = model.tables[0]
        .columns
        .iter()
        .map(|c| c.ty.clone())
        .collect();
    assert_eq!(got, expected);
    assert_eq!(model.validate(), Ok(()));
}

#[test]
fn type_aliases_enums_and_arrays() {
    let model = schema! {
        schema billing;
        type money = "numeric(18, 4)";
        type email = "citext";
        enum status { "a", "b" }
        enum billing.state { "x" }
        table t {
            amount: money().not_null(),
            contact: email(),
            s: status(),
            bs: billing.state().array(),
            grid: integer().array().array(),
        }
    };
    let cols = &model.tables[0].columns;
    assert_eq!(cols[0].ty, SqlType::Custom("numeric(18, 4)".into()));
    assert!(cols[0].not_null);
    assert_eq!(cols[1].ty, SqlType::Custom("citext".into()));
    assert_eq!(cols[2].ty, SqlType::Enum(public("status")));
    assert_eq!(
        cols[3].ty,
        SqlType::Enum(ObjectName::new("billing", "state")).array()
    );
    assert_eq!(cols[4].ty, SqlType::Integer.array().array());
    // type aliases are inlined, they are not model items
    assert_eq!(model.enums.len(), 2);
    assert_eq!(model.validate(), Ok(()));
}

#[test]
fn every_column_method() {
    let model = schema! {
        table parent { id: bigint().primary_key(), code: text().unique().not_null() }
        table t {
            a: integer().identity_always(),
            b: integer().identity_by_default(),
            c: text().generated_always_as("upper(d)"),
            d: text().default("x").renamed_from("old_d"),
            e: numeric(10, 2).default(1.50),
            f: boolean().default(true),
            g: bigint().default(-9223372036854775808),
            h: bigint().references(parent.id).on_delete(set_null).on_update(cascade).fk_name("t_h_parent"),
            i: bigint().references(parent.id).on_delete(restrict).on_update(set_default).deferrable(),
            j: bigint().references(parent.id).on_delete(no_action).deferrable().initially_deferred(),
            k: text().references(parent.code).initially_deferred(),
            l: text().unique(),
        }
    };
    let t = &model.tables[1];
    let expected_columns = [
        Column::new("a", SqlType::Integer).identity(IdentityKind::Always),
        Column::new("b", SqlType::Integer).identity(IdentityKind::ByDefault),
        Column::new("c", SqlType::Text).generated_always_as("upper(d)"),
        Column::new("d", SqlType::Text)
            .default_literal("x")
            .renamed_from("old_d"),
        Column::new(
            "e",
            SqlType::Numeric {
                precision: Some(10),
                scale: Some(2),
            },
        )
        .default_literal(Literal::Number("1.50".into())),
        Column::new("f", SqlType::Boolean).default_literal(true),
        Column::new("g", SqlType::BigInt).default_literal(i64::MIN),
        Column::new("h", SqlType::BigInt),
        Column::new("i", SqlType::BigInt),
        Column::new("j", SqlType::BigInt),
        Column::new("k", SqlType::Text),
        Column::new("l", SqlType::Text),
    ];
    assert_eq!(t.columns, expected_columns);
    assert!(
        t.columns[0].not_null && t.columns[1].not_null,
        "identity implies NOT NULL"
    );
    let p = public("parent");
    assert_eq!(
        t.foreign_keys,
        [
            ForeignKey::new(["h"], p.clone(), ["id"])
                .named("t_h_parent")
                .on_delete(ReferentialAction::SetNull)
                .on_update(ReferentialAction::Cascade),
            ForeignKey::new(["i"], p.clone(), ["id"])
                .named("t_i_fkey")
                .on_delete(ReferentialAction::Restrict)
                .on_update(ReferentialAction::SetDefault)
                .deferrable(Deferral::InitiallyImmediate),
            ForeignKey::new(["j"], p.clone(), ["id"])
                .named("t_j_fkey")
                .deferrable(Deferral::InitiallyDeferred),
            ForeignKey::new(["k"], p, ["code"])
                .named("t_k_fkey")
                .deferrable(Deferral::InitiallyDeferred),
        ]
    );
    assert_eq!(t.uniques, [Unique::new(["l"]).named("t_l_key")]);
    let parent = &model.tables[0];
    assert_eq!(
        parent.primary_key,
        Some(PrimaryKey::new(["id"]).named("parent_pkey"))
    );
    assert!(parent.columns[0].not_null, "primary_key implies not_null");
    assert_eq!(
        parent.uniques,
        [Unique::new(["code"]).named("parent_code_key")]
    );
    assert_eq!(model.validate(), Ok(()));
}

#[test]
fn every_table_entry_and_index_column_form() {
    let model = schema! {
        table parent { a: integer().not_null(), b: integer().not_null(), primary_key([a, b]).name("parent_pk") }
        table t {
            a: integer().not_null(),
            b: integer().not_null(),
            email: text(),
            doc: jsonb(),
            primary_key([a, b]),
            unique([email]).name("t_email_uq").nulls_not_distinct(),
            unique([b, email]),
            foreign_key([a, b]).references(parent, [a, b]).name("t_parent_fk").on_delete(cascade)
                .on_update(restrict).deferrable().initially_deferred(),
            foreign_key([b, a]).references(parent, [b, a]),
            check("t_a_positive", "a > 0"),
            index("t_email_idx", [sql("lower(email)").opclass("text_pattern_ops")]).unique().where_sql("email IS NOT NULL"),
            index("t_doc_idx", [doc.opclass("jsonb_path_ops")]).using(gin),
            index("t_ab_idx", [a.asc().nulls_last(), b.desc().nulls_first(), "email"]).include([doc]).using(BTREE),
            index("t_hash_idx", [email]).using(hash),
            index("t_ext_idx", [doc]).using(IvfFlat),
        }
    };
    let t = &model.tables[1];
    let p = public("parent");
    assert_eq!(
        t.primary_key,
        Some(PrimaryKey::new(["a", "b"]).named("t_pkey"))
    );
    assert_eq!(
        t.uniques,
        [
            Unique::new(["email"])
                .named("t_email_uq")
                .nulls_not_distinct(),
            Unique::new(["b", "email"]).named("t_b_email_key"),
        ]
    );
    assert_eq!(
        t.foreign_keys,
        [
            ForeignKey::new(["a", "b"], p.clone(), ["a", "b"])
                .named("t_parent_fk")
                .on_delete(ReferentialAction::Cascade)
                .on_update(ReferentialAction::Restrict)
                .deferrable(Deferral::InitiallyDeferred),
            ForeignKey::new(["b", "a"], p, ["b", "a"]).named("t_b_a_fkey"),
        ]
    );
    assert_eq!(t.checks, [Check::new("t_a_positive", "a > 0")]);
    assert_eq!(
        t.indexes,
        [
            Index::new(
                "t_email_idx",
                [IndexColumn::expression("lower(email)").opclass("text_pattern_ops")]
            )
            .unique()
            .where_clause("email IS NOT NULL"),
            Index::new(
                "t_doc_idx",
                [IndexColumn::column("doc").opclass("jsonb_path_ops")]
            )
            .method(IndexMethod::Gin),
            Index::new(
                "t_ab_idx",
                [
                    IndexColumn::column("a").nulls(NullsOrder::Last),
                    IndexColumn::column("b").desc().nulls(NullsOrder::First),
                    IndexColumn::column("email"),
                ]
            )
            .include(["doc"]),
            Index::new("t_hash_idx", [IndexColumn::column("email")]).method(IndexMethod::Hash),
            Index::new("t_ext_idx", [IndexColumn::column("doc")])
                .method(IndexMethod::Other("ivfflat".into())),
        ]
    );
    assert_eq!(
        model.tables[0].primary_key,
        Some(PrimaryKey::new(["a", "b"]).named("parent_pk"))
    );
    assert_eq!(model.validate(), Ok(()));
}

#[test]
fn schemas_sequences_attributes_and_raw_objects() {
    let model = schema! {
        schema audit;
        schema billing;

        #[renamed_from = "invoice_state"]
        enum billing.invoice_status { "draft", "paid" }

        sequence invoice_numbers { start = 1000, increment = 1, min_value = 1, max_value = 9999999, cache = 20, cycle }
        sequence billing.plain {}
        sequence audit.neg { start = -1, increment = -1, min_value = -9223372036854775808, max_value = -1 }

        #[renamed_from = "accounts"]
        #[row_level_security]
        table billing.customers {
            id: uuid().primary_key(),
            state: billing.invoice_status().not_null().default("draft"),
        }

        table audit.log {
            id: bigint().identity_always().primary_key(),
            customer_id: uuid().references(billing.customers.id),
        }

        raw audit.log_trigger {
            kind = trigger,
            create = "CREATE TRIGGER t AFTER INSERT ON audit.log FOR EACH ROW EXECUTE FUNCTION f()",
            depends_on = [audit.log, audit.log_fn],
        }
        raw audit.log_fn { kind = function, create = "CREATE FUNCTION audit.f() ..." }
        raw p { kind = policy, create = "CREATE POLICY p ON billing.customers USING (true)", depends_on = [billing.customers] }
        raw g { kind = grant, create = "GRANT SELECT ON audit.log TO reporting", drop = "REVOKE SELECT ON audit.log FROM reporting" }
        raw v { kind = view, create = "CREATE VIEW v AS SELECT 1" }
        raw x { kind = extension, create = "CREATE EXTENSION IF NOT EXISTS pgcrypto" }
        raw o { kind = other, create = "COMMENT ON TABLE audit.log IS 'log'" }
        raw no_kind { create = "SELECT 1" }
        raw "quoted name" { create = "SELECT 2", depends_on = [invoice_numbers] }
    };
    let billing = |n: &str| ObjectName::new("billing", n);
    let audit = |n: &str| ObjectName::new("audit", n);
    assert_eq!(model.schemas, ["audit", "billing"]);
    assert_eq!(
        model.enums,
        [Enum::new(billing("invoice_status"), ["draft", "paid"]).renamed_from("invoice_state")]
    );
    assert_eq!(
        model.sequences,
        [
            Sequence::new(public("invoice_numbers"))
                .start(1000)
                .increment(1)
                .min_value(1)
                .max_value(9_999_999)
                .cache(20)
                .cycle(),
            Sequence::new(billing("plain")),
            Sequence::new(audit("neg"))
                .start(-1)
                .increment(-1)
                .min_value(i64::MIN)
                .max_value(-1),
        ]
    );
    let customers = model.find_table(&billing("customers")).unwrap();
    assert_eq!(customers.renamed_from.as_deref(), Some("accounts"));
    assert!(customers.rls_enabled);
    assert_eq!(
        customers.primary_key,
        Some(PrimaryKey::new(["id"]).named("customers_pkey"))
    );
    assert_eq!(
        customers.columns[1].ty,
        SqlType::Enum(billing("invoice_status"))
    );
    let log = model.find_table(&audit("log")).unwrap();
    assert!(!log.rls_enabled);
    assert_eq!(log.renamed_from, None);
    assert_eq!(
        log.foreign_keys,
        [
            ForeignKey::new(["customer_id"], billing("customers"), ["id"])
                .named("log_customer_id_fkey")
        ]
    );
    let kinds: Vec<(String, SqlObjectKind)> = model
        .objects
        .iter()
        .map(|o| (o.name.to_string(), o.kind))
        .collect();
    assert_eq!(
        kinds,
        [
            ("audit.log_trigger".into(), SqlObjectKind::Trigger),
            ("audit.log_fn".into(), SqlObjectKind::Function),
            ("public.p".into(), SqlObjectKind::Policy),
            ("public.g".into(), SqlObjectKind::Grant),
            ("public.v".into(), SqlObjectKind::View),
            ("public.x".into(), SqlObjectKind::Extension),
            ("public.o".into(), SqlObjectKind::Other),
            ("public.no_kind".into(), SqlObjectKind::Other),
            ("public.quoted name".into(), SqlObjectKind::Other),
        ]
    );
    assert_eq!(model.objects[0].depends_on, [audit("log"), audit("log_fn")]);
    assert_eq!(model.objects[0].drop, None);
    assert_eq!(
        model.objects[3].drop.as_deref(),
        Some("REVOKE SELECT ON audit.log FROM reporting")
    );
    assert_eq!(model.objects[8].depends_on, [public("invoice_numbers")]);
    assert_eq!(model.validate(), Ok(()));
}

#[test]
fn column_groups_expand_in_place_in_every_table() {
    let model = schema! {
        columns audit_cols { created_by: uuid(), deleted_at: timestamptz() }
        table a { ..audit_cols, id: integer().primary_key(), }
        table b { id: integer().primary_key(), ..audit_cols }
    };
    let names = |i: usize| -> Vec<String> {
        model.tables[i]
            .columns
            .iter()
            .map(|c| c.name.clone())
            .collect()
    };
    assert_eq!(names(0), ["created_by", "deleted_at", "id"]);
    assert_eq!(names(1), ["id", "created_by", "deleted_at"]);
}

#[test]
fn builders_fill_postgres_default_constraint_names() {
    let t = Table::new(ObjectName::new("s", "orders"))
        .column(Column::new("a", SqlType::Integer))
        .primary_key(PrimaryKey::new(["a"]))
        .unique(Unique::new(["a", "b"]))
        .foreign_key(ForeignKey::new(["a", "b"], public("x"), ["a", "b"]));
    assert_eq!(t.primary_key.unwrap().name, "orders_pkey");
    assert_eq!(t.uniques[0].name, "orders_a_b_key");
    assert_eq!(t.foreign_keys[0].name, "orders_a_b_fkey");
}

/// PostgreSQL's `makeObjectName` (src/backend/commands/indexcmds.c): shortens the longer of `name1`/`name2` until
/// `name1_name2_label` fits in 63 bytes, without splitting a UTF-8 character.
fn pg_object_name(name1: &str, name2: &str, label: &str) -> String {
    let clip = |s: &str, n: usize| -> String {
        let mut end = n.min(s.len());
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s[..end].to_owned()
    };
    let avail = 63 - (label.len() + 1) - usize::from(!name2.is_empty());
    let (mut n1, mut n2) = (name1.len(), name2.len());
    while n1 + n2 > avail {
        if n1 > n2 {
            n1 -= 1;
        } else {
            n2 -= 1;
        }
    }
    let (a, b) = (clip(name1, n1), clip(name2, n2));
    if b.is_empty() {
        format!("{a}_{label}")
    } else {
        format!("{a}_{b}_{label}")
    }
}

#[test]
fn reference_name_function_matches_values_observed_on_postgres() {
    // From PostgreSQL 17: a 49-byte table with a 38-byte column gets this 63-byte foreign key name.
    let (t, c) = ("a".repeat(49), "b".repeat(38));
    assert_eq!(
        pg_object_name(&t, &c, "fkey"),
        format!("{}_{}_fkey", "a".repeat(29), "b".repeat(28))
    );
}

#[test]
fn long_default_constraint_names_are_truncated_like_postgres() {
    // Contract: unnamed keys get "PostgreSQL's default names"; PostgreSQL truncates them to 63 bytes.
    known_failure("default_names.truncated_to_63_bytes", || {
        let (tn, cn) = ("a".repeat(49), "b".repeat(38));
        let t = Table::new(public(&tn))
            .column(Column::new(cn.clone(), SqlType::Integer).not_null())
            .primary_key(PrimaryKey::new([cn.clone()]))
            .unique(Unique::new([cn.clone()]))
            .foreign_key(ForeignKey::new([cn.clone()], public(&tn), [cn.clone()]));
        assert_eq!(t.uniques[0].name, pg_object_name(&tn, &cn, "key"));
        assert_eq!(t.foreign_keys[0].name, pg_object_name(&tn, &cn, "fkey"));
        let model = Model::new().with_table(t);
        assert_eq!(
            model.validate(),
            Ok(()),
            "a schema PostgreSQL accepts must validate"
        );
    });
}

#[test]
fn default_names_with_multibyte_names_are_clipped_on_char_boundaries() {
    known_failure("default_names.truncated_to_63_bytes_multibyte", || {
        // 30 x 'ñ' = 60 bytes each; PostgreSQL clips without splitting a character.
        let (tn, cn) = ("ñ".repeat(30), "ñ".repeat(30));
        let t = Table::new(public(&tn))
            .column(Column::new(cn.clone(), SqlType::Integer))
            .unique(Unique::new([cn.clone()]));
        let name = &t.uniques[0].name;
        assert!(name.len() <= 63, "{} bytes", name.len());
        assert_eq!(name, &pg_object_name(&tn, &cn, "key"));
    });
}

/// `(case id, type, what PostgreSQL 17's format_type() prints)`.
fn spellings() -> Vec<(&'static str, SqlType, &'static str)> {
    let t = |p, z| SqlType::Time {
        precision: p,
        with_time_zone: z,
    };
    let ts = |p, z| SqlType::Timestamp {
        precision: p,
        with_time_zone: z,
    };
    let n = |p, s| SqlType::Numeric {
        precision: p,
        scale: s,
    };
    vec![
        ("smallint", SqlType::SmallInt, "smallint"),
        ("integer", SqlType::Integer, "integer"),
        ("bigint", SqlType::BigInt, "bigint"),
        ("numeric", n(None, None), "numeric"),
        ("numeric(10)", n(Some(10), None), "numeric(10,0)"),
        ("numeric(10,2)", n(Some(10), Some(2)), "numeric(10,2)"),
        ("numeric(5,-2)", n(Some(5), Some(-2)), "numeric(5,-2)"),
        (
            "numeric(1000,-1000)",
            n(Some(1000), Some(-1000)),
            "numeric(1000,-1000)",
        ),
        ("real", SqlType::Real, "real"),
        ("double", SqlType::DoublePrecision, "double precision"),
        ("boolean", SqlType::Boolean, "boolean"),
        ("text", SqlType::Text, "text"),
        ("varchar", SqlType::Varchar(None), "character varying"),
        (
            "varchar(32)",
            SqlType::Varchar(Some(32)),
            "character varying(32)",
        ),
        ("char", SqlType::Char(None), "character(1)"),
        ("char(3)", SqlType::Char(Some(3)), "character(3)"),
        ("uuid", SqlType::Uuid, "uuid"),
        ("date", SqlType::Date, "date"),
        ("time", t(None, false), "time without time zone"),
        ("time(3)", t(Some(3), false), "time(3) without time zone"),
        ("timetz", t(None, true), "time with time zone"),
        ("timetz(3)", t(Some(3), true), "time(3) with time zone"),
        ("timestamp", ts(None, false), "timestamp without time zone"),
        (
            "timestamp(3)",
            ts(Some(3), false),
            "timestamp(3) without time zone",
        ),
        ("timestamptz", ts(None, true), "timestamp with time zone"),
        (
            "timestamptz(3)",
            ts(Some(3), true),
            "timestamp(3) with time zone",
        ),
        (
            "interval",
            SqlType::Interval { precision: None },
            "interval",
        ),
        (
            "interval(3)",
            SqlType::Interval { precision: Some(3) },
            "interval(3)",
        ),
        ("bytea", SqlType::Bytea, "bytea"),
        ("json", SqlType::Json, "json"),
        ("jsonb", SqlType::Jsonb, "jsonb"),
        ("inet", SqlType::Inet, "inet"),
        ("cidr", SqlType::Cidr, "cidr"),
        ("enum", SqlType::Enum(public("status")), "status"),
        (
            "enum.schema",
            SqlType::Enum(ObjectName::new("billing", "st")),
            "billing.st",
        ),
        (
            "enum.needs_quotes",
            SqlType::Enum(public("Order")),
            "\"Order\"",
        ),
        ("custom", SqlType::Custom("citext".into()), "citext"),
        ("integer[]", SqlType::Integer.array(), "integer[]"),
        ("integer[][]", SqlType::Integer.array().array(), "integer[]"),
        (
            "enum[]",
            SqlType::Enum(public("status")).array(),
            "status[]",
        ),
        (
            "numeric(10,2)[]",
            n(Some(10), Some(2)).array(),
            "numeric(10,2)[]",
        ),
        (
            "varchar(5)[]",
            SqlType::Varchar(Some(5)).array(),
            "character varying(5)[]",
        ),
    ]
}

#[test]
fn sql_type_display_matches_postgres_spelling() {
    // Contract: Display "renders the type as PostgreSQL spells it" (src/model.rs); the reference is format_type().
    for (id, ty, pg) in spellings() {
        known_failure(&format!("sql_type.{id}"), || {
            assert_eq!(ty.to_string(), pg, "{ty:?}");
        });
    }
}
