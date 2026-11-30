// KNOWN FAILURE (tests/known-failures/findings.txt: ui.schema_declared_after_use).
// Contract: items of one `schema!` may come in any order (foreign keys, enums, type aliases and column groups can be
// used before they are declared); `schema billing;` after `table billing.invoices` should compile too. When it does,
// trybuild fails here: move this file to tests/ui/pass and remove the line from findings.txt.
fn main() {
    let model = diesel_kit::schema! {
        enum billing.status { "a" }
        table billing.invoices { id: integer().primary_key(), s: billing.status() }
        schema billing;
    };
    assert!(model.validate().is_ok());
}
