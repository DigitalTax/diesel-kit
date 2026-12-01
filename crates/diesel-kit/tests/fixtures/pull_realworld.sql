-- A database as an application grows one: enums in two schemas, a domain, sequences, identity and generated columns,
-- composite keys, partial / expression / INCLUDE / opclass indexes, checks, deferrable foreign keys, odd names, RLS,
-- policies, triggers, a view, extensions, grants, and a few things only raw SQL can hold.
DO $$ BEGIN
  IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'dk_pull_reader') THEN CREATE ROLE dk_pull_reader NOLOGIN; END IF;
END $$;

CREATE EXTENSION IF NOT EXISTS citext;
CREATE EXTENSION IF NOT EXISTS pgcrypto;
CREATE SCHEMA billing;
CREATE SCHEMA "Odd Schema";

CREATE TYPE invoice_status AS ENUM ('draft', 'issued', 'paid', 'it''s void');
CREATE TYPE billing.currency AS ENUM ('EUR', 'USD');
CREATE TYPE "Odd Schema"."Odd Enum" AS ENUM ('a', 'b c');
CREATE DOMAIN percent AS numeric(5,2) CHECK (VALUE >= 0 AND VALUE <= 100);

CREATE SEQUENCE invoice_number_seq START 1000 INCREMENT 5 MAXVALUE 99999 CYCLE;
CREATE SEQUENCE billing.countdown INCREMENT -1 MINVALUE -10 MAXVALUE -1 START -3 CACHE 5;

CREATE FUNCTION touch_updated_at() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  NEW.updated_at := now();
  RETURN NEW;
END $$;
CREATE FUNCTION billing.net(total bigint, tax bigint) RETURNS bigint LANGUAGE sql IMMUTABLE AS $$ SELECT total - tax $$;
CREATE FUNCTION overloaded(a integer) RETURNS integer LANGUAGE sql AS 'SELECT a';
CREATE FUNCTION overloaded(a text) RETURNS text LANGUAGE sql AS 'SELECT a';

CREATE TABLE organizations (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  parent_id uuid REFERENCES organizations (id) ON DELETE SET NULL,
  name text NOT NULL CHECK (name <> ''),
  slug citext NOT NULL UNIQUE,
  settings jsonb NOT NULL DEFAULT '{}'::jsonb,
  created_at timestamptz(3) NOT NULL DEFAULT now(),
  updated_at timestamptz(3) NOT NULL DEFAULT now()
);
ALTER TABLE organizations ENABLE ROW LEVEL SECURITY;
ALTER TABLE organizations FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant ON organizations USING (id = current_setting('app.org', true)::uuid) WITH CHECK (true);
CREATE POLICY no_reader_delete ON organizations AS RESTRICTIVE FOR DELETE TO dk_pull_reader USING (false);
CREATE TRIGGER touch BEFORE UPDATE ON organizations FOR EACH ROW EXECUTE FUNCTION touch_updated_at();
GRANT SELECT, UPDATE ON organizations TO dk_pull_reader;

CREATE TABLE billing.invoices (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  organization_id uuid NOT NULL REFERENCES organizations (id) ON DELETE CASCADE ON UPDATE RESTRICT DEFERRABLE INITIALLY DEFERRED,
  number text NOT NULL DEFAULT 'INV-' || nextval('invoice_number_seq'),
  status invoice_status NOT NULL DEFAULT 'draft',
  currency billing.currency NOT NULL DEFAULT 'EUR',
  total_cents bigint NOT NULL DEFAULT 0,
  net_cents bigint,
  tax numeric(12,4),
  tags text[] NOT NULL DEFAULT '{}',
  discount percent,
  title varchar(120),
  code char(3),
  meta jsonb NOT NULL DEFAULT '{}'::jsonb,
  issued_at timestamptz(3),
  due date,
  period_start timestamp(0),
  at_time time(2) with time zone,
  duration interval(3),
  gross_cents bigint GENERATED ALWAYS AS (total_cents + coalesce(net_cents, 0)) STORED,
  deleted_at timestamptz,
  CONSTRAINT invoices_total_positive CHECK (total_cents >= 0),
  CONSTRAINT invoices_org_number_uq UNIQUE (organization_id, number),
  CONSTRAINT invoices_org_due_nnd UNIQUE NULLS NOT DISTINCT (organization_id, due)
);
CREATE INDEX invoices_open_idx ON billing.invoices (organization_id, issued_at DESC NULLS LAST) WHERE deleted_at IS NULL;
CREATE INDEX invoices_title_idx ON billing.invoices (lower(title) text_pattern_ops, (total_cents + 1)) INCLUDE (status);
CREATE INDEX invoices_tags_gin ON billing.invoices USING gin (tags);
CREATE UNIQUE INDEX invoices_code_uq ON billing.invoices (code, issued_at NULLS FIRST);
CREATE INDEX invoices_due_tuned ON billing.invoices (due) WITH (fillfactor = 70);
ALTER TABLE billing.invoices ADD CONSTRAINT invoices_net_check CHECK (net_cents <= total_cents) NOT VALID;
CREATE FUNCTION noop() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
CREATE TRIGGER audit_off AFTER INSERT OR UPDATE ON billing.invoices FOR EACH ROW EXECUTE FUNCTION noop();
ALTER TABLE billing.invoices DISABLE TRIGGER audit_off;

CREATE TABLE line_items (
  invoice_id bigint NOT NULL REFERENCES billing.invoices (id) ON DELETE CASCADE,
  line integer NOT NULL,
  product text NOT NULL,
  quantity integer NOT NULL DEFAULT 1,
  PRIMARY KEY (invoice_id, line)
);
CREATE TABLE line_notes (
  invoice_id bigint NOT NULL,
  line integer NOT NULL,
  note text,
  FOREIGN KEY (invoice_id, line) REFERENCES line_items (invoice_id, line) ON DELETE CASCADE ON UPDATE CASCADE,
  CONSTRAINT line_notes_full FOREIGN KEY (invoice_id, line) REFERENCES line_items (invoice_id, line) MATCH FULL
);

CREATE TABLE "Odd Schema"."Odd Table" (
  "Odd Column" integer PRIMARY KEY,
  "select" text DEFAULT 'it''s',
  "ünï" text,
  "true" boolean NOT NULL DEFAULT false,
  kind "Odd Schema"."Odd Enum"[]
);
CREATE TABLE "Odd Schema".child (
  id integer GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
  parent integer NOT NULL REFERENCES "Odd Schema"."Odd Table" ("Odd Column")
);
CREATE INDEX "Odd Index" ON "Odd Schema"."Odd Table" ("select" DESC, "ünï" DESC NULLS LAST);

CREATE TABLE bookings (
  id integer PRIMARY KEY,
  during tstzrange NOT NULL,
  EXCLUDE USING gist (during WITH &&)
) WITH (fillfactor = 90, autovacuum_enabled = false);

CREATE VIEW billing.open_invoices WITH (security_barrier = true) AS
  SELECT id, organization_id, billing.net(total_cents, 0) AS net FROM billing.invoices WHERE status <> 'paid';
