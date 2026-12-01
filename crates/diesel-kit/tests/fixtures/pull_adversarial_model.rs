// Written by `diesel-kit pull` from an existing database. This file is now the schema: edit it and run
// `diesel-kit generate`.

pub fn schema() -> diesel_kit::Model {
    diesel_kit::schema! {
        schema "Ünï \"S\"";

        schema type;

        enum "Ünï \"S\""."Mood" { "it's", "a \"q\"", "\"#", "comma, x", " ", "💸", "e\u{301}", "back\\slash", "nl\nx" }

        enum varbit { "a" }

        sequence type."Seq \"1\"" { start = -5, increment = -1, cycle }

        sequence big { min_value = -9223372036854775808, max_value = 9223372036854775807, cache = 9223372036854775807 }

        table type.self {
            match: text().not_null(),

            primary_key([match]),
        }

        #[row_level_security]
        table "Ünï \"S\""."t \"1\"" {
            id: bigint().not_null(),
            type: text().default_sql("'\"#0\"##'::text"),
            fn: "Ünï \"S\""."Mood"(),
            self: public.varbit().array(),
            "Self": custom("public.\"odd \"\"dom\"\"\""),
            crate: numeric(),
            super: timestamp(0).default_sql("'\"#5\"##'::text"),
            async: varchar(),
            await: text(),
            dyn: "Ünï \"S\""."Mood"(),
            abstract: public.varbit().array(),
            union: custom("public.\"odd \"\"dom\"\"\"").default_sql("'\"#10\"##'::text"),
            r: numeric(),
            br: timestamp(0),
            _x: varchar(),
            __proto__: text(),
            constructor: "Ünï \"S\""."Mood"().default_sql("'\"#15\"##'::text"),
            schema: public.varbit().array(),
            enum: custom("public.\"odd \"\"dom\"\"\""),
            table: numeric(),
            sequence: timestamp(0),
            index: varchar().default_sql("'\"#20\"##'::text"),
            primary_key: text(),
            unique: "Ünï \"S\""."Mood"(),
            check: public.varbit().array(),
            foreign_key: custom("public.\"odd \"\"dom\"\"\""),
            raw: numeric().default_sql("'\"#25\"##'::text"),
            references: timestamp(0),
            default_sql: varchar(),
            not_null: text(),
            array: "Ünï \"S\""."Mood"(),
            custom: public.varbit().array().default_sql("'\"#30\"##'::text"),
            true1: custom("public.\"odd \"\"dom\"\"\""),
            "a\"b": numeric(),
            "a\\b": timestamp(0),
            "new\nline": varchar(),
            "tab\there": text().default_sql("'\"#35\"##'::text"),
            "💸": "Ünï \"S\""."Mood"(),
            "שלום": public.varbit().array(),
            "e\u{301}": custom("public.\"odd \"\"dom\"\"\""),
            "1abc": numeric(),
            " lead": timestamp(0).default_sql("'\"#40\"##'::text"),
            "trail ": varchar(),
            "UPPER": text(),
            "a.b": "Ünï \"S\""."Mood"(),
            "x\r": public.varbit().array(),

            primary_key([id]).name("pk \"#"),
            unique([type, fn]).name("type_fn_key2").nulls_not_distinct(),
            foreign_key([await]).references(type.self, [match]).on_delete(set_default).on_update(cascade).deferrable(),
            index("ix \"x\"", [self.desc().nulls_first(), sql("lower(\"Self\")").opclass("text_pattern_ops")]).unique().where_sql("(\"crate\" IS NOT NULL)").include([super]),
            index("hash", [async]).using("bloom"),
            check("ck\"#", "(\"type\" <> '\"#\"##')"),
        }

        raw "Ünï \"S\""."f(a integer, \"b\" text)" {
            kind = function,
            create = "CREATE FUNCTION x() RETURNS text LANGUAGE sql AS $x$ SELECT '$$ \"# \"## \"### '::text $x$;\r\n\u{feff}-- bom\n\t-- tab",
            drop = r"DROP FUNCTION x()",
            depends_on = ["Ünï \"S\""."t \"1\"", type."Seq \"1\""],
        }

        raw other {
            kind = other,
            create = r"SELECT 1",
        }
    }
}
