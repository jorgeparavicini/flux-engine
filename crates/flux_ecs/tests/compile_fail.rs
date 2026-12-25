//! Mistakes the compiler must catch, and what it says about them.

#[test]
fn mistakes_are_rejected_with_helpful_messages() {
    trybuild::TestCases::new().compile_fail("tests/compile_fail/*.rs");
}
