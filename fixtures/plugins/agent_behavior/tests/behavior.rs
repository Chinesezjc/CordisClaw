//! Keep the plugin's boundary visible to the integration scaffold.

#[test]
fn overview_documents_the_kernel_boundary_and_capability() {
    let overview = include_str!("../docs/human/overview.md");
    assert!(overview.contains("kernel"));
    assert!(overview.contains("agent_behavior"));
    assert!(overview.contains("safety floor"));
}
