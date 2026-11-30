//! Known failures: tests that state the contract and fail against the current code. They are listed in
//! `tests/known-failures/findings.txt` (`id # what the contract says vs what the code does`) so CI stays green while
//! the findings stay visible:
//! - every known failure prints its panic on each run;
//! - a failing case that is not listed fails the test (a new finding);
//! - a listed case that passes fails the test (it was fixed: remove the line);
//! - `DIESEL_KIT_STRICT=1` fails on every known failure too.
//!
//! Nothing here weakens a check: the assertion runs exactly as written, only its outcome is compared with the list.
#![allow(dead_code, clippy::panic, reason = "test helpers")]

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

const FINDINGS: &str = include_str!("../known-failures/findings.txt");

/// `id -> reason` from the known-failures file (`id # reason`; blank lines and `//` comments ignored).
pub fn known() -> BTreeMap<String, String> {
    FINDINGS
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("//"))
        .map(|l| match l.split_once(" # ") {
            Some((id, reason)) => (id.trim().to_owned(), reason.trim().to_owned()),
            None => (l.to_owned(), String::new()),
        })
        .collect()
}

/// Runs a contract check that is expected to fail while `id` is listed as a known failure.
pub fn known_failure(id: &str, check: impl FnOnce()) {
    let listed = known().get(id).cloned();
    let strict = std::env::var("DIESEL_KIT_STRICT").is_ok_and(|v| v == "1");
    match (catch_unwind(AssertUnwindSafe(check)), listed) {
        (Ok(()), None) => {}
        (Ok(()), Some(_)) => {
            panic!(
                "FIXED? `{id}` is listed in tests/known-failures/findings.txt but passes now: remove the line"
            )
        }
        (Err(_), Some(reason)) if !strict => eprintln!("KNOWN FAILURE {id}: {reason}"),
        (Err(e), _) => resume_unwind(e),
    }
}
