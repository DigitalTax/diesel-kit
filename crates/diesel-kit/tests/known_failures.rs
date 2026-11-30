//! Every line of `tests/known-failures/findings.txt` must belong to a test that still exists, so the list cannot
//! keep stale entries. (A listed test that passes is caught by `common::known_failure` itself.)

mod common;

use std::path::Path;

#[test]
fn every_known_failure_belongs_to_a_test() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let sources: String = [
        "functional.rs",
        "validation.rs",
        "adversarial.rs",
        "snapshot.rs",
        "snapshot_sql.rs",
        "schema_rs.rs",
        "generate.rs",
        "generate_pg.rs",
    ]
    .iter()
    .map(|f| std::fs::read_to_string(dir.join(f)).unwrap_or_default())
    .collect();
    let mut stale = Vec::new();
    for id in common::known().keys() {
        let found = if let Some(file) = id.strip_prefix("ui.") {
            dir.join("ui/known-failures")
                .join(format!("{file}.rs"))
                .exists()
        } else if id.starts_with("pg.retype.") {
            // built from the type pair
            sources.contains("\"pg.retype.")
        } else if let Some(case) = id
            .strip_prefix("sql_type.")
            .or_else(|| id.strip_prefix("validate.sequence."))
        {
            // table-driven cases: the id is built from a case name written as a string literal
            sources.contains(&format!("\"{case}\""))
        } else {
            sources.contains(&format!("\"{id}\""))
        };
        if !found {
            stale.push(id.clone());
        }
    }
    assert!(stale.is_empty(), "known failures without a test: {stale:?}");
}
