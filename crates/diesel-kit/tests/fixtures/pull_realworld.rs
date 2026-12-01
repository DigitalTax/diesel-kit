// Written by `diesel-kit pull` from an existing database. This file is now the schema: edit it and run
// `diesel-kit generate`.

pub fn schema() -> diesel_kit::Model {
    diesel_kit::schema! {
        schema "Odd Schema";

        schema billing;

        enum "Odd Schema"."Odd Enum" { "a", "b c" }

        enum billing.currency { "EUR", "USD" }

        enum invoice_status { "draft", "issued", "paid", "it's void" }

        sequence billing.countdown { start = -3, increment = -1, min_value = -10, cache = 5 }

        sequence invoice_number_seq { start = 1000, increment = 5, max_value = 99999, cycle }

        table "Odd Schema"."Odd Table" {
            "Odd Column": integer().not_null(),
            select: text().default_sql("'it''s'::text"),
            "ünï": text(),
            "true": boolean().not_null().default_sql("false"),
            kind: "Odd Schema"."Odd Enum"().array(),

            primary_key(["Odd Column"]),
            index("Odd Index", [select.desc(), "ünï".desc().nulls_last()]),
        }

        table "Odd Schema".child {
            id: integer().identity_by_default(),
            parent: integer().not_null(),

            primary_key([id]),
            foreign_key([parent]).references("Odd Schema"."Odd Table", ["Odd Column"]),
        }

        table billing.invoices {
            id: bigint().identity_always(),
            organization_id: uuid().not_null(),
            number: text().not_null().default_sql("('INV-'::text || nextval('public.invoice_number_seq'::regclass))"),
            status: public.invoice_status().not_null().default_sql("'draft'::public.invoice_status"),
            currency: billing.currency().not_null().default_sql("'EUR'::billing.currency"),
            total_cents: bigint().not_null().default_sql("0"),
            net_cents: bigint(),
            tax: numeric(12, 4),
            tags: text().array().not_null().default_sql("'{}'::text[]"),
            discount: custom("public.percent"),
            title: varchar(120),
            code: char(3),
            meta: jsonb().not_null().default_sql("'{}'::jsonb"),
            issued_at: timestamptz(3),
            due: date(),
            period_start: timestamp(0),
            at_time: timetz(2),
            duration: interval(3),
            gross_cents: bigint().generated_always_as("(total_cents + COALESCE(net_cents, (0)::bigint))"),
            deleted_at: timestamptz(),

            primary_key([id]),
            unique([organization_id, due]).name("invoices_org_due_nnd").nulls_not_distinct(),
            unique([organization_id, number]).name("invoices_org_number_uq"),
            foreign_key([organization_id]).references(organizations, [id]).on_delete(cascade).on_update(restrict).initially_deferred(),
            index("invoices_code_uq", [code, issued_at.nulls_first()]).unique(),
            index("invoices_open_idx", [organization_id, issued_at.desc().nulls_last()]).where_sql("(deleted_at IS NULL)"),
            index("invoices_tags_gin", [tags]).using(gin),
            index("invoices_title_idx", [sql("lower((title)::text)").opclass("text_pattern_ops"), sql("((total_cents + 1))")]).include([status]),
            check("invoices_total_positive", "(total_cents >= 0)"),
        }

        table bookings {
            id: integer().not_null(),
            during: custom("tstzrange").not_null(),

            primary_key([id]),
        }

        table line_items {
            invoice_id: bigint().not_null(),
            line: integer().not_null(),
            product: text().not_null(),
            quantity: integer().not_null().default_sql("1"),

            primary_key([invoice_id, line]),
            foreign_key([invoice_id]).references(billing.invoices, [id]).on_delete(cascade),
        }

        table line_notes {
            invoice_id: bigint().not_null(),
            line: integer().not_null(),
            note: text(),

            foreign_key([invoice_id, line]).references(line_items, [invoice_id, line]).on_delete(cascade).on_update(cascade),
        }

        #[row_level_security]
        table organizations {
            id: uuid().not_null().default_sql("gen_random_uuid()"),
            parent_id: uuid(),
            name: text().not_null(),
            slug: custom("public.citext").not_null(),
            settings: jsonb().not_null().default_sql("'{}'::jsonb"),
            created_at: timestamptz(3).not_null().default_sql("now()"),
            updated_at: timestamptz(3).not_null().default_sql("now()"),

            primary_key([id]),
            unique([slug]),
            foreign_key([parent_id]).references(organizations, [id]).on_delete(set_null),
            check("organizations_name_check", "(name <> ''::text)"),
        }

        raw billing."invoices.audit_off" {
            kind = trigger,
            create = r#"CREATE TRIGGER audit_off AFTER INSERT OR UPDATE ON billing.invoices FOR EACH ROW EXECUTE FUNCTION public.noop();
ALTER TABLE "billing"."invoices" DISABLE TRIGGER "audit_off""#,
            drop = r#"DROP TRIGGER "audit_off" ON "billing"."invoices""#,
            depends_on = [billing.invoices, noop],
        }

        raw billing."invoices.invoices_due_tuned" {
            kind = other,
            create = r"CREATE INDEX invoices_due_tuned ON billing.invoices USING btree (due) WITH (fillfactor='70')",
            drop = r#"DROP INDEX "billing"."invoices_due_tuned""#,
            depends_on = [billing.invoices],
        }

        raw billing."invoices.invoices_net_check" {
            kind = other,
            create = r#"ALTER TABLE "billing"."invoices" ADD CONSTRAINT "invoices_net_check" CHECK ((net_cents <= total_cents)) NOT VALID"#,
            drop = r#"ALTER TABLE "billing"."invoices" DROP CONSTRAINT "invoices_net_check""#,
            depends_on = [billing.invoices],
        }

        raw billing.net {
            kind = function,
            create = r"CREATE OR REPLACE FUNCTION billing.net(total bigint, tax bigint)
 RETURNS bigint
 LANGUAGE sql
 IMMUTABLE
AS $function$ SELECT total - tax $function$
",
            drop = r#"DROP FUNCTION "billing"."net"(total bigint, tax bigint)"#,
            depends_on = [citext, pgcrypto],
        }

        raw billing.open_invoices {
            kind = view,
            create = r#"CREATE VIEW "billing"."open_invoices" WITH (security_barrier=true) AS
SELECT id,
    organization_id,
    billing.net(total_cents, 0::bigint) AS net
   FROM billing.invoices
  WHERE status <> 'paid'::public.invoice_status"#,
            drop = r#"DROP VIEW "billing"."open_invoices""#,
            depends_on = [billing.invoices, billing.net, citext, invoice_status, pgcrypto],
        }

        raw "bookings.bookings_during_excl" {
            kind = other,
            create = r#"ALTER TABLE "public"."bookings" ADD CONSTRAINT "bookings_during_excl" EXCLUDE USING gist (during WITH &&)"#,
            drop = r#"ALTER TABLE "public"."bookings" DROP CONSTRAINT "bookings_during_excl""#,
            depends_on = [bookings],
        }

        raw "bookings.options" {
            kind = other,
            create = r#"ALTER TABLE "public"."bookings" SET (fillfactor=90, autovacuum_enabled=false)"#,
            drop = r#"ALTER TABLE "public"."bookings" RESET (fillfactor, autovacuum_enabled)"#,
            depends_on = [bookings],
        }

        raw citext {
            kind = extension,
            create = r#"CREATE EXTENSION IF NOT EXISTS "citext" WITH SCHEMA "public""#,
            drop = r#"DROP EXTENSION "citext""#,
        }

        raw "line_notes.line_notes_full" {
            kind = other,
            create = r#"ALTER TABLE "public"."line_notes" ADD CONSTRAINT "line_notes_full" FOREIGN KEY (invoice_id, line) REFERENCES public.line_items(invoice_id, line) MATCH FULL"#,
            drop = r#"ALTER TABLE "public"."line_notes" DROP CONSTRAINT "line_notes_full""#,
            depends_on = [line_items, line_notes],
        }

        raw noop {
            kind = function,
            create = r"CREATE OR REPLACE FUNCTION public.noop()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$ BEGIN RETURN NEW; END $function$
",
            drop = r#"DROP FUNCTION "public"."noop"()"#,
            depends_on = [citext, pgcrypto],
        }

        raw "organizations.force_rls" {
            kind = other,
            create = r#"ALTER TABLE "public"."organizations" FORCE ROW LEVEL SECURITY"#,
            drop = r#"ALTER TABLE "public"."organizations" NO FORCE ROW LEVEL SECURITY"#,
            depends_on = [organizations],
        }

        raw "organizations.grants" {
            kind = grant,
            create = r#"GRANT SELECT, UPDATE ON TABLE "public"."organizations" TO "dk_pull_reader""#,
            drop = r#"REVOKE SELECT, UPDATE ON TABLE "public"."organizations" FROM "dk_pull_reader""#,
            depends_on = [organizations],
        }

        raw "organizations.no_reader_delete" {
            kind = policy,
            create = r#"CREATE POLICY "no_reader_delete" ON "public"."organizations" AS RESTRICTIVE FOR DELETE TO dk_pull_reader USING (false)"#,
            drop = r#"DROP POLICY "no_reader_delete" ON "public"."organizations""#,
            depends_on = [organizations],
        }

        raw "organizations.tenant" {
            kind = policy,
            create = r#"CREATE POLICY "tenant" ON "public"."organizations" USING ((id = (current_setting('app.org'::text, true))::uuid)) WITH CHECK (true)"#,
            drop = r#"DROP POLICY "tenant" ON "public"."organizations""#,
            depends_on = [organizations],
        }

        raw "organizations.touch" {
            kind = trigger,
            create = r"CREATE TRIGGER touch BEFORE UPDATE ON public.organizations FOR EACH ROW EXECUTE FUNCTION public.touch_updated_at()",
            drop = r#"DROP TRIGGER "touch" ON "public"."organizations""#,
            depends_on = [organizations, touch_updated_at],
        }

        raw "overloaded(a integer)" {
            kind = function,
            create = r"CREATE OR REPLACE FUNCTION public.overloaded(a integer)
 RETURNS integer
 LANGUAGE sql
AS $function$SELECT a$function$
",
            drop = r#"DROP FUNCTION "public"."overloaded"(a integer)"#,
            depends_on = [citext, pgcrypto],
        }

        raw "overloaded(a text)" {
            kind = function,
            create = r"CREATE OR REPLACE FUNCTION public.overloaded(a text)
 RETURNS text
 LANGUAGE sql
AS $function$SELECT a$function$
",
            drop = r#"DROP FUNCTION "public"."overloaded"(a text)"#,
            depends_on = [citext, pgcrypto],
        }

        raw percent {
            kind = other,
            create = r#"CREATE DOMAIN "public"."percent" AS numeric(5,2) CONSTRAINT percent_check CHECK (((VALUE >= (0)::numeric) AND (VALUE <= (100)::numeric)))"#,
            drop = r#"DROP DOMAIN "public"."percent""#,
            depends_on = [citext, pgcrypto],
        }

        raw pgcrypto {
            kind = extension,
            create = r#"CREATE EXTENSION IF NOT EXISTS "pgcrypto" WITH SCHEMA "public""#,
            drop = r#"DROP EXTENSION "pgcrypto""#,
        }

        raw touch_updated_at {
            kind = function,
            create = r"CREATE OR REPLACE FUNCTION public.touch_updated_at()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
BEGIN
  NEW.updated_at := now();
  RETURN NEW;
END $function$
",
            drop = r#"DROP FUNCTION "public"."touch_updated_at"()"#,
            depends_on = [citext, pgcrypto],
        }
    }
}
