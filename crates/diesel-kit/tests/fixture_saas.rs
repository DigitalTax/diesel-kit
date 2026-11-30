//! A synthetic multi-tenant software-as-a-service schema (44 tables): tenants, members and roles, projects and tasks, billing,
//! webhooks and audit. Partial unique indexes for soft delete, jsonb with GIN, enums, composite keys, identity and
//! generated columns, row-level security, and triggers, functions, policies and grants as raw objects. It must
//! compile and validate clean: the issue's "an ordinary schema can be expressed without raw SQL" bar.
#![allow(clippy::unwrap_used, clippy::too_many_lines, reason = "tests")]

use diesel_kit::model::{
    IndexKey, IndexMethod, ObjectName, ReferentialAction, SqlObjectKind, SqlType,
};

#[path = "fixtures/saas.rs"]
mod saas_model;
use saas_model::saas;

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
