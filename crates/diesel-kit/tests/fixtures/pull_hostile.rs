// Written by `diesel-kit pull` from an existing database. This file is now the schema: edit it and run
// `diesel-kit generate`.

pub fn schema() -> diesel_kit::Model {
    diesel_kit::schema! {
        schema "a.b";

        schema type;

        schema "Ünï \"Schema\"";

        enum "Status" { "on", "off" }

        enum type.fn { "it's", "a \"quote\"", "comma, here", " lead", "trail ", "UPPER", "💸", "שלום", "e\u{301}", "back\\slash" }

        enum "Ünï \"Schema\"".mood { "first", "happy", "meh", "sad" }

        sequence plain_seq {  }

        sequence type."Seq \"1\"" { start = 7, increment = 3 }

        table "a.b".a {
            id: integer().not_null(),
            b_id: integer(),

            primary_key([id]),
            foreign_key([b_id]).references("a.b".b, [id]).name("a_b").initially_deferred(),
        }

        table "a.b".b {
            id: integer().not_null(),
            a_id: integer(),

            primary_key([id]),
            foreign_key([a_id]).references("a.b".a, [id]).initially_deferred(),
        }

        table codes {
            id: integer().not_null(),
            code: text().not_null(),
            alt: text().not_null(),

            primary_key([id]),
            unique([code]),
            index("codes_alt_key2", [alt]).unique(),
        }

        table uses_codes {
            code: text(),
            alt: text(),

            foreign_key([alt]).references(codes, [alt]),
            foreign_key([code]).references(codes, [code]).on_update(cascade),
        }

        table type.self {
            match: bigint().identity_by_default(),
            fn: type.fn().not_null().default_sql("'it''s'::type.fn"),
            fns: type.fn().array().default_sql("ARRAY['comma, here'::type.fn]"),
            "Self": text(),
            crate: numeric(),
            super: varchar(),
            r: varchar(5).default_sql("'x'::character varying"),
            async: timestamp(0).default_sql("CURRENT_TIMESTAMP(0)"),
            "_": integer().default_sql("'-1'::integer"),
            "1abc": integer().default_sql("nextval('type.\"Seq \"\"1\"\"\"'::regclass)"),
            n2: bigint().default_sql("nextval('public.plain_seq'::regclass)"),
            "new\nline": text(),
            "tab\there": double().default_sql("'NaN'::double precision"),
            "a.b": real(),
            primary_key: smallint(),
            check: char(1),
            index: bytea().default_sql("'\\x00ff'::bytea"),
            unique: inet(),
            foreign_key: cidr(),
            "true": json(),
            sql: interval(),
            doubled: bigint().generated_always_as("((match * 2) + COALESCE(_, 0))"),

            primary_key([match]).name("self pk"),
            index("Partial \"Ix\"", [crate.desc().nulls_last(), r.nulls_first()]).where_sql("((_ > 0) AND (\"Self\" <> ''::text))"),
            index("self_brin", [async]).using(brin),
            index("self_hash", [super]).using(hash),
            index("self_ops", ["Self".desc().opclass("varchar_pattern_ops")]).include([fn, crate]),
            index("uq partial", [sql("lower(\"Self\")")]).unique().where_sql("(async IS NOT NULL)"),
        }

        #[row_level_security]
        table "Ünï \"Schema\""."Tâble 💸" {
            "Key \"A\"": integer().not_null(),
            "key b": text().not_null(),
            mood: "Ünï \"Schema\"".mood().array().not_null().default_sql("'{}'::\"Ünï \"\"Schema\"\"\".mood[]"),
            status: public."Status"().default_sql("'on'::public.\"Status\""),
            "parent a": integer(),
            "parent b": text(),
            peer: bigint(),
            amount: numeric(10, 0),
            at: time(0),
            at2: timestamptz(6),

            primary_key(["Key \"A\"", "key b"]),
            foreign_key(["parent a", "parent b"]).references("Ünï \"Schema\""."Tâble 💸", ["Key \"A\"", "key b"]).name("self ref").on_delete(set_default).on_update(cascade).deferrable(),
            foreign_key([peer]).references(type.self, [match]).name("to self").on_delete(set_null),
            index("Tâble expr", [sql("((amount * (2)::numeric))"), sql("upper(\"key b\")").desc()]),
            index("self_jsonpath", [mood]).using(gin),
            check("Tâble 💸_amount_check", "(amount >= (0)::numeric)"),
            check("multi col check", "((\"parent a\" IS NULL) OR (\"parent b\" IS NOT NULL))"),
        }

        raw "Ünï \"Schema\""."Tâble 💸.Who \"sees\"" {
            kind = policy,
            create = r#"CREATE POLICY "Who ""sees""" ON "Ünï ""Schema"""."Tâble 💸" FOR SELECT USING ((status = 'on'::public."Status"))"#,
            drop = r#"DROP POLICY "Who ""sees""" ON "Ünï ""Schema"""."Tâble 💸""#,
            depends_on = [public."Status", "Ünï \"Schema\""."Tâble 💸"],
        }

        raw "Ünï \"Schema\""."Tâble 💸.ins" {
            kind = policy,
            create = r#"CREATE POLICY "ins" ON "Ünï ""Schema"""."Tâble 💸" FOR INSERT WITH CHECK ((amount < (1000)::numeric))"#,
            drop = r#"DROP POLICY "ins" ON "Ünï ""Schema"""."Tâble 💸""#,
            depends_on = ["Ünï \"Schema\""."Tâble 💸"],
        }

        raw "Ünï \"Schema\""."Tâble 💸.upd" {
            kind = policy,
            create = r#"CREATE POLICY "upd" ON "Ünï ""Schema"""."Tâble 💸" AS RESTRICTIVE FOR UPDATE USING (true) WITH CHECK ((amount IS NOT NULL))"#,
            drop = r#"DROP POLICY "upd" ON "Ünï ""Schema"""."Tâble 💸""#,
            depends_on = ["Ünï \"Schema\""."Tâble 💸"],
        }
    }
}
