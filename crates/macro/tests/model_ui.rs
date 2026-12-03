#[test]
fn model_derive_rejects_wrong_type_comparisons() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui_model/*.rs");
}
