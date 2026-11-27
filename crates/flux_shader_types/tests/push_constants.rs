//! Push-constant types that do not fit the engine's block fail to compile.

#[test]
fn ill_fitting_push_constants_fail_to_compile() {
    let cases = trybuild::TestCases::new();
    cases.compile_fail("tests/ui/*.rs");
}
