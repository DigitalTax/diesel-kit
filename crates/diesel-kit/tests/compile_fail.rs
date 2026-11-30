//! Compile errors of `schema!` (messages and spans), checked with trybuild. The expected output lives next to each
//! case in `tests/ui/**/*.stderr`. Regenerate after an intentional change with `TRYBUILD=overwrite cargo test`.

#[test]
fn ui() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/fail/*.rs");
    t.pass("tests/ui/pass/*.rs");
    // Contract violations: these compile-fail today but must compile (see each file's header).
    t.compile_fail("tests/ui/known-failures/*.rs");
}
