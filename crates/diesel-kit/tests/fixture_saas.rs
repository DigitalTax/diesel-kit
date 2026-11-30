//! A synthetic multi-tenant software-as-a-service schema (44 tables): tenants, members and roles, projects and tasks, billing,
//! webhooks and audit. Partial unique indexes for soft delete, jsonb with GIN, enums, composite keys, identity and
//! generated columns, row-level security, and triggers, functions, policies and grants as raw objects. It must
//! compile and validate clean: the issue's "an ordinary schema can be expressed without raw SQL" bar.
#![allow(clippy::unwrap_used, clippy::too_many_lines, reason = "tests")]

use diesel_kit::model::{
    IndexKey, IndexMethod, ObjectName, ReferentialAction, SqlObjectKind, SqlType,
};
use diesel_kit::{Model, schema};

fn saas() -> Model {
    schema! {
        schema audit;
        schema billing;

        type email = "citext";
        type money_amount = "numeric(19, 4)";

        enum member_role { "owner", "admin", "member", "viewer" }
        enum invitation_status { "pending", "accepted", "revoked", "expired" }
        enum task_status { "todo", "in_progress", "blocked", "done" }
        enum task_priority { "low", "normal", "high", "urgent" }
        enum notification_channel { "email", "push", "in_app" }
        enum billing.subscription_status { "trialing", "active", "past_due", "canceled", "paused" }
        enum billing.invoice_status { "draft", "open", "paid", "void", "uncollectible" }
        enum billing.payment_status { "pending", "succeeded", "failed", "refunded" }
        enum billing.billing_interval { "month", "year" }
        enum webhook_delivery_status { "queued", "delivered", "failed" }

        sequence billing.invoice_number_seq { start = 1000, increment = 1, min_value = 1, cache = 10 }

        columns timestamps {
            created_at: timestamptz(3).not_null().default_sql("now()"),
            updated_at: timestamptz(3).not_null().default_sql("now()"),
        }

        columns soft_delete {
            deleted_at: timestamptz(3),
        }

        // ---- tenancy and identity ---------------------------------------------------------------------------

        table organizations {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            slug: text().not_null(),
            name: text().not_null(),
            settings: jsonb().not_null().default_sql("'{}'::jsonb"),
            ..timestamps,
            ..soft_delete,
            index("organizations_slug_live_uq", [sql("lower(slug)")]).unique().where_sql("deleted_at IS NULL"),
            check("organizations_slug_format", "slug ~ '^[a-z0-9-]{3,63}$'"),
        }

        table users {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            email: email().not_null(),
            display_name: text(),
            locale: varchar(10).not_null().default("en"),
            last_seen_at: timestamptz(3),
            ..timestamps,
            ..soft_delete,
            index("users_email_live_uq", [email]).unique().where_sql("deleted_at IS NULL"),
        }

        #[row_level_security]
        table memberships {
            organization_id: uuid().not_null().references(organizations.id).on_delete(cascade),
            user_id: uuid().not_null().references(users.id).on_delete(cascade),
            role: member_role().not_null().default("member"),
            ..timestamps,
            primary_key([organization_id, user_id]),
            index("memberships_user_idx", [user_id]),
        }

        table roles {
            id: bigint().identity_always().primary_key(),
            organization_id: uuid().not_null().references(organizations.id).on_delete(cascade),
            name: text().not_null(),
            unique([organization_id, name]),
        }

        table permissions {
            code: text().primary_key(),
            description: text().not_null(),
        }

        table role_permissions {
            role_id: bigint().not_null().references(roles.id).on_delete(cascade),
            permission_code: text().not_null().references(permissions.code).on_update(cascade),
            primary_key([role_id, permission_code]),
        }

        table invitations {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            organization_id: uuid().not_null().references(organizations.id).on_delete(cascade),
            email: email().not_null(),
            role: member_role().not_null(),
            status: invitation_status().not_null().default("pending"),
            invited_by: uuid().references(users.id).on_delete(set_null),
            expires_at: timestamptz(3).not_null(),
            ..timestamps,
            index("invitations_pending_uq", [organization_id, email]).unique().where_sql("status = 'pending'"),
        }

        table api_keys {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            organization_id: uuid().not_null().references(organizations.id).on_delete(cascade),
            prefix: char(8).not_null().unique(),
            hashed_secret: bytea().not_null(),
            scopes: text().array().not_null().default_sql("'{}'"),
            last_used_at: timestamptz(3),
            revoked_at: timestamptz(3),
            ..timestamps,
            index("api_keys_active_idx", [organization_id]).where_sql("revoked_at IS NULL"),
        }

        table sessions {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            user_id: uuid().not_null().references(users.id).on_delete(cascade),
            ip: inet(),
            user_agent: text(),
            expires_at: timestamptz(3).not_null(),
            created_at: timestamptz(3).not_null().default_sql("now()"),
            index("sessions_user_expiry_idx", [user_id, expires_at.desc()]),
        }

        table ip_allowlist {
            organization_id: uuid().not_null().references(organizations.id).on_delete(cascade),
            network: cidr().not_null(),
            primary_key([organization_id, network]),
        }

        table organization_settings {
            organization_id: uuid().primary_key().references(organizations.id).on_delete(cascade),
            timezone: text().not_null().default("UTC"),
            week_starts_on: smallint().not_null().default(1),
            check("organization_settings_week_day", "week_starts_on BETWEEN 0 AND 6"),
        }

        // ---- work ---------------------------------------------------------------------------------------------

        #[row_level_security]
        table projects {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            organization_id: uuid().not_null().references(organizations.id).on_delete(cascade),
            key: varchar(10).not_null(),
            name: text().not_null(),
            description: text(),
            archived: boolean().not_null().default(false),
            ..timestamps,
            ..soft_delete,
            unique([organization_id, id]).name("projects_org_id_uq"),
            index("projects_key_live_uq", [organization_id, key]).unique().where_sql("deleted_at IS NULL"),
        }

        table project_members {
            project_id: uuid().not_null().references(projects.id).on_delete(cascade),
            user_id: uuid().not_null().references(users.id).on_delete(cascade),
            can_edit: boolean().not_null().default(true),
            primary_key([project_id, user_id]),
        }

        table labels {
            id: bigint().identity_by_default().primary_key(),
            organization_id: uuid().not_null().references(organizations.id).on_delete(cascade),
            name: text().not_null(),
            color: char(7).not_null().default("#888888"),
            unique([organization_id, name]).nulls_not_distinct(),
        }

        #[row_level_security]
        table tasks {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            organization_id: uuid().not_null(),
            project_id: uuid().not_null(),
            number: integer().not_null(),
            title: text().not_null(),
            body: jsonb(),
            status: task_status().not_null().default("todo"),
            priority: task_priority().not_null().default("normal"),
            assignee_id: uuid().references(users.id).on_delete(set_null),
            parent_id: uuid().references(tasks.id).on_delete(cascade).deferrable().initially_deferred(),
            estimate_hours: numeric(6, 2),
            due_on: date(),
            search: custom("tsvector").generated_always_as("to_tsvector('simple', title)"),
            ..timestamps,
            ..soft_delete,
            foreign_key([organization_id, project_id]).references(projects, [organization_id, id]).on_delete(cascade),
            unique([project_id, number]),
            index("tasks_board_idx", [project_id, status, priority.desc(), due_on.asc().nulls_last()])
                .where_sql("deleted_at IS NULL")
                .include([title]),
            index("tasks_search_idx", [search]).using(gin),
            index("tasks_body_idx", [body.opclass("jsonb_path_ops")]).using(gin),
            check("tasks_estimate_positive", "estimate_hours IS NULL OR estimate_hours > 0"),
        }

        table task_comments {
            id: bigint().identity_always().primary_key(),
            task_id: uuid().not_null().references(tasks.id).on_delete(cascade),
            author_id: uuid().references(users.id).on_delete(set_null),
            body: text().not_null(),
            edited_at: timestamptz(3),
            ..timestamps,
            ..soft_delete,
            index("task_comments_task_idx", [task_id, created_at]),
        }

        table task_labels {
            task_id: uuid().not_null().references(tasks.id).on_delete(cascade),
            label_id: bigint().not_null().references(labels.id).on_delete(cascade),
            primary_key([task_id, label_id]),
        }

        table task_watchers {
            task_id: uuid().not_null().references(tasks.id).on_delete(cascade),
            user_id: uuid().not_null().references(users.id).on_delete(cascade),
            primary_key([task_id, user_id]),
        }

        table time_entries {
            id: bigint().identity_always().primary_key(),
            task_id: uuid().not_null().references(tasks.id).on_delete(cascade),
            user_id: uuid().not_null().references(users.id),
            started_at: timestamptz(0).not_null(),
            ended_at: timestamptz(0),
            duration: interval().generated_always_as("ended_at - started_at"),
            check("time_entries_order", "ended_at IS NULL OR ended_at > started_at"),
        }

        table files {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            organization_id: uuid().not_null().references(organizations.id).on_delete(cascade),
            storage_key: text().not_null().unique(),
            content_type: text().not_null(),
            size_bytes: bigint().not_null(),
            sha256: bytea().not_null(),
            ..timestamps,
            check("files_size_non_negative", "size_bytes >= 0"),
        }

        table task_attachments {
            task_id: uuid().not_null().references(tasks.id).on_delete(cascade),
            file_id: uuid().not_null().references(files.id).on_delete(restrict),
            primary_key([task_id, file_id]),
        }

        table saved_views {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            user_id: uuid().not_null().references(users.id).on_delete(cascade),
            project_id: uuid().references(projects.id).on_delete(cascade),
            name: text().not_null(),
            filters: jsonb().not_null().default_sql("'{}'::jsonb"),
            is_default: boolean().not_null().default(false),
            index("saved_views_one_default_uq", [user_id, project_id]).unique().where_sql("is_default"),
        }

        // ---- billing ----------------------------------------------------------------------------------------

        table billing.customers {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            organization_id: uuid().not_null().unique().references(organizations.id).on_delete(restrict),
            legal_name: text().not_null(),
            tax_id: varchar(32),
            billing_email: email().not_null(),
            address: jsonb(),
            ..timestamps,
        }

        table billing.products {
            id: text().primary_key(),
            name: text().not_null(),
            active: boolean().not_null().default(true),
        }

        table billing.prices {
            id: text().primary_key(),
            product_id: text().not_null().references(billing.products.id),
            currency: char(3).not_null(),
            unit_amount: money_amount().not_null(),
            interval: billing.billing_interval().not_null(),
            active: boolean().not_null().default(true),
            check("prices_currency_upper", "currency = upper(currency)"),
        }

        table billing.tax_rates {
            id: bigint().identity_always().primary_key(),
            country: char(2).not_null(),
            region: text(),
            rate: numeric(7, 4).not_null(),
            valid_from: date().not_null(),
            valid_to: date(),
            unique([country, region, valid_from]).nulls_not_distinct(),
            check("tax_rates_range", "rate >= 0 AND rate < 1"),
        }

        table billing.subscriptions {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            customer_id: uuid().not_null().references(billing.customers.id).on_delete(cascade),
            status: billing.subscription_status().not_null(),
            current_period_start: timestamptz(0).not_null(),
            current_period_end: timestamptz(0).not_null(),
            cancel_at: timestamptz(0),
            trial_ends_at: timestamptz(0),
            ..timestamps,
            index("subscriptions_one_live_uq", [customer_id]).unique()
                .where_sql("status IN ('trialing', 'active', 'past_due')"),
        }

        table billing.subscription_items {
            subscription_id: uuid().not_null().references(billing.subscriptions.id).on_delete(cascade),
            price_id: text().not_null().references(billing.prices.id),
            quantity: integer().not_null().default(1),
            primary_key([subscription_id, price_id]),
            check("subscription_items_quantity", "quantity > 0"),
        }

        table billing.invoices {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            customer_id: uuid().not_null().references(billing.customers.id).on_delete(restrict),
            subscription_id: uuid().references(billing.subscriptions.id).on_delete(set_null),
            number: bigint().not_null().default_sql("nextval('billing.invoice_number_seq')"),
            status: billing.invoice_status().not_null().default("draft"),
            currency: char(3).not_null(),
            subtotal: money_amount().not_null().default(0),
            tax: money_amount().not_null().default(0),
            total: money_amount().generated_always_as("subtotal + tax"),
            issued_at: timestamptz(0),
            due_at: timestamptz(0),
            metadata: jsonb().not_null().default_sql("'{}'::jsonb"),
            ..timestamps,
            unique([number]).name("invoices_number_uq"),
            index("invoices_customer_status_idx", [customer_id, status]),
            index("invoices_metadata_idx", [metadata]).using(gin),
            check("invoices_due_after_issue", "due_at IS NULL OR issued_at IS NULL OR due_at >= issued_at"),
        }

        table billing.invoice_lines {
            invoice_id: uuid().not_null().references(billing.invoices.id).on_delete(cascade),
            line_no: smallint().not_null(),
            description: text().not_null(),
            quantity: numeric(12, 3).not_null().default(1),
            unit_amount: money_amount().not_null(),
            tax_rate_id: bigint().references(billing.tax_rates.id),
            primary_key([invoice_id, line_no]),
        }

        table billing.payments {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            invoice_id: uuid().not_null().references(billing.invoices.id).on_delete(restrict),
            provider: text().not_null(),
            provider_ref: text().not_null(),
            amount: money_amount().not_null(),
            status: billing.payment_status().not_null().default("pending"),
            paid_at: timestamptz(0),
            ..timestamps,
            unique([provider, provider_ref]),
        }

        table billing.refunds {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            payment_id: uuid().not_null().references(billing.payments.id).on_delete(restrict),
            amount: money_amount().not_null(),
            reason: text(),
            created_at: timestamptz(3).not_null().default_sql("now()"),
            check("refunds_amount_positive", "amount > 0"),
        }

        table billing.credit_notes {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            invoice_id: uuid().not_null().references(billing.invoices.id),
            number: bigint().not_null().unique(),
            total: money_amount().not_null(),
            created_at: timestamptz(3).not_null().default_sql("now()"),
        }

        table billing.usage_records {
            id: bigint().identity_always(),
            subscription_id: uuid().not_null(),
            price_id: text().not_null(),
            quantity: bigint().not_null(),
            recorded_at: timestamptz(3).not_null().default_sql("now()"),
            primary_key([id, recorded_at]),
            foreign_key([subscription_id, price_id])
                .references(billing.subscription_items, [subscription_id, price_id])
                .on_delete(cascade),
            index("usage_records_recorded_idx", [recorded_at]).using(brin),
        }

        // ---- integrations, notifications, flags -------------------------------------------------------------

        table webhook_endpoints {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            organization_id: uuid().not_null().references(organizations.id).on_delete(cascade),
            url: text().not_null(),
            secret: bytea().not_null(),
            events: text().array().not_null(),
            enabled: boolean().not_null().default(true),
            ..timestamps,
            check("webhook_endpoints_https", "url LIKE 'https://%'"),
        }

        table webhook_deliveries {
            id: bigint().identity_always().primary_key(),
            endpoint_id: uuid().not_null().references(webhook_endpoints.id).on_delete(cascade),
            event_type: text().not_null(),
            payload: jsonb().not_null(),
            status: webhook_delivery_status().not_null().default("queued"),
            attempts: smallint().not_null().default(0),
            next_attempt_at: timestamptz(3),
            response_code: smallint(),
            created_at: timestamptz(3).not_null().default_sql("now()"),
            index("webhook_deliveries_due_idx", [next_attempt_at]).where_sql("status = 'queued'"),
        }

        table notifications {
            id: bigint().identity_always().primary_key(),
            user_id: uuid().not_null().references(users.id).on_delete(cascade),
            organization_id: uuid().references(organizations.id).on_delete(cascade),
            kind: text().not_null(),
            data: jsonb().not_null().default_sql("'{}'::jsonb"),
            read_at: timestamptz(3),
            created_at: timestamptz(3).not_null().default_sql("now()"),
            index("notifications_unread_idx", [user_id, created_at.desc()]).where_sql("read_at IS NULL"),
        }

        table notification_preferences {
            user_id: uuid().not_null().references(users.id).on_delete(cascade),
            channel: notification_channel().not_null(),
            kind: text().not_null(),
            enabled: boolean().not_null().default(true),
            primary_key([user_id, channel, kind]),
        }

        table feature_flags {
            key: text().primary_key(),
            description: text(),
            default_enabled: boolean().not_null().default(false),
        }

        table organization_feature_flags {
            organization_id: uuid().not_null().references(organizations.id).on_delete(cascade),
            flag_key: text().not_null().references(feature_flags.key).on_delete(cascade).on_update(cascade),
            enabled: boolean().not_null(),
            primary_key([organization_id, flag_key]),
        }

        table imports {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            organization_id: uuid().not_null().references(organizations.id).on_delete(cascade),
            file_id: uuid().not_null().references(files.id),
            row_count: integer(),
            errors: jsonb().array(),
            finished_at: timestamptz(3),
            ..timestamps,
        }

        table exports {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            organization_id: uuid().not_null().references(organizations.id).on_delete(cascade),
            requested_by: uuid().references(users.id).on_delete(set_null),
            format: varchar(8).not_null(),
            file_id: uuid().references(files.id).on_delete(set_null),
            ..timestamps,
            check("exports_format", "format IN ('csv', 'xlsx', 'json')"),
        }

        // ---- audit --------------------------------------------------------------------------------------------

        table audit.events {
            id: bigint().identity_always(),
            occurred_at: timestamptz(6).not_null().default_sql("clock_timestamp()"),
            organization_id: uuid(),
            actor_id: uuid(),
            action: text().not_null(),
            target_table: text().not_null(),
            target_id: text(),
            diff: jsonb(),
            client_ip: inet(),
            primary_key([id, occurred_at]),
            index("events_org_time_idx", [organization_id, occurred_at.desc()]),
            index("events_diff_idx", [diff]).using(gin),
        }

        table audit.retention_policies {
            organization_id: uuid().primary_key(),
            keep_days: integer().not_null().default(365),
            check("retention_policies_min", "keep_days >= 30"),
        }

        // ---- raw objects ----------------------------------------------------------------------------------------

        raw pgcrypto { kind = extension, create = "CREATE EXTENSION IF NOT EXISTS pgcrypto", drop = "DROP EXTENSION pgcrypto" }
        raw citext { kind = extension, create = "CREATE EXTENSION IF NOT EXISTS citext", drop = "DROP EXTENSION citext" }

        raw touch_updated_at {
            kind = function,
            create = "CREATE OR REPLACE FUNCTION touch_updated_at() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.updated_at := now(); RETURN NEW; END $$",
            drop = "DROP FUNCTION touch_updated_at()",
        }
        raw tasks_touch_updated_at {
            kind = trigger,
            create = "CREATE TRIGGER touch_updated_at BEFORE UPDATE ON tasks FOR EACH ROW EXECUTE FUNCTION touch_updated_at()",
            drop = "DROP TRIGGER touch_updated_at ON tasks",
            depends_on = [tasks, touch_updated_at],
        }
        raw projects_touch_updated_at {
            kind = trigger,
            create = "CREATE TRIGGER touch_updated_at BEFORE UPDATE ON projects FOR EACH ROW EXECUTE FUNCTION touch_updated_at()",
            drop = "DROP TRIGGER touch_updated_at ON projects",
            depends_on = [projects, touch_updated_at],
        }
        raw audit.record_change {
            kind = function,
            create = "CREATE OR REPLACE FUNCTION audit.record_change() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit.events (action, target_table, diff) VALUES (TG_OP, TG_TABLE_NAME, to_jsonb(NEW)); RETURN NEW; END $$",
            drop = "DROP FUNCTION audit.record_change()",
            depends_on = [audit.events],
        }
        raw audit.invoices_audit {
            kind = trigger,
            create = "CREATE TRIGGER invoices_audit AFTER INSERT OR UPDATE ON billing.invoices FOR EACH ROW EXECUTE FUNCTION audit.record_change()",
            drop = "DROP TRIGGER invoices_audit ON billing.invoices",
            depends_on = [billing.invoices, audit.record_change],
        }
        raw tenant_isolation_projects {
            kind = policy,
            create = "CREATE POLICY tenant_isolation ON projects USING (organization_id = current_setting('app.organization_id')::uuid)",
            drop = "DROP POLICY tenant_isolation ON projects",
            depends_on = [projects],
        }
        raw tenant_isolation_tasks {
            kind = policy,
            create = "CREATE POLICY tenant_isolation ON tasks USING (organization_id = current_setting('app.organization_id')::uuid)",
            drop = "DROP POLICY tenant_isolation ON tasks",
            depends_on = [tasks],
        }
        raw tenant_isolation_memberships {
            kind = policy,
            create = "CREATE POLICY tenant_isolation ON memberships USING (organization_id = current_setting('app.organization_id')::uuid)",
            drop = "DROP POLICY tenant_isolation ON memberships",
            depends_on = [memberships],
        }
        raw reporting_read {
            kind = grant,
            create = "GRANT SELECT ON ALL TABLES IN SCHEMA billing TO reporting",
            drop = "REVOKE SELECT ON ALL TABLES IN SCHEMA billing FROM reporting",
            depends_on = [billing.invoices, billing.payments],
        }
        raw open_tasks {
            kind = view,
            create = "CREATE VIEW open_tasks AS SELECT * FROM tasks WHERE status <> 'done' AND deleted_at IS NULL",
            drop = "DROP VIEW open_tasks",
            depends_on = [tasks],
        }
    }
}

#[test]
fn saas_fixture_validates_clean() {
    let model = saas();
    assert_eq!(model.validate(), Ok(()));
    assert_eq!(model.tables.len(), 44);
    assert_eq!(model.enums.len(), 10);
    assert_eq!(model.schemas, ["audit", "billing"]);
    assert_eq!(model.objects.len(), 12);
    let columns: usize = model.tables.iter().map(|t| t.columns.len()).sum();
    assert!(columns > 250, "{columns}");
}

#[test]
fn saas_fixture_spot_checks() {
    let model = saas();
    let billing = |n: &str| ObjectName::new("billing", n);
    let tasks = model.find_table(&ObjectName::public("tasks")).unwrap();
    assert!(tasks.rls_enabled);
    // soft delete: partial unique index, and the composite tenant-scoped foreign key
    let board = tasks
        .indexes
        .iter()
        .find(|i| i.name == "tasks_board_idx")
        .unwrap();
    assert_eq!(board.where_clause.as_deref(), Some("deleted_at IS NULL"));
    assert_eq!(board.include, ["title"]);
    let fk = tasks
        .foreign_keys
        .iter()
        .find(|f| f.columns == ["organization_id", "project_id"])
        .unwrap();
    assert_eq!(fk.name, "tasks_organization_id_project_id_fkey");
    assert_eq!(fk.on_delete, ReferentialAction::Cascade);
    assert_eq!(
        tasks
            .columns
            .iter()
            .find(|c| c.name == "search")
            .unwrap()
            .ty,
        SqlType::Custom("tsvector".into())
    );
    let orgs = model
        .find_table(&ObjectName::public("organizations"))
        .unwrap();
    let slug = &orgs.indexes[0];
    assert!(
        slug.unique
            && matches!(&slug.columns[0].key, IndexKey::Expression(e) if e == "lower(slug)")
    );
    let invoices = model.find_table(&billing("invoices")).unwrap();
    assert_eq!(
        invoices
            .indexes
            .iter()
            .find(|i| i.name == "invoices_metadata_idx")
            .unwrap()
            .method,
        IndexMethod::Gin
    );
    assert_eq!(
        invoices
            .columns
            .iter()
            .find(|c| c.name == "status")
            .unwrap()
            .ty,
        SqlType::Enum(billing("invoice_status"))
    );
    let trigger = model
        .objects
        .iter()
        .find(|o| o.name == ObjectName::new("audit", "invoices_audit"))
        .unwrap();
    assert_eq!(trigger.kind, SqlObjectKind::Trigger);
    assert_eq!(
        trigger.depends_on,
        [
            billing("invoices"),
            ObjectName::new("audit", "record_change")
        ]
    );
}
