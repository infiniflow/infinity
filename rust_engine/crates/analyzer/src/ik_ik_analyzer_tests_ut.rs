use super::*;

/// `INFINITY_RESOURCE_PATH` or the shipped root.
fn resource_dir() -> std::path::PathBuf {
    crate::core::resource_path()
}

#[test]
fn test1() {
    let resource = resource_dir();
    if !resource.is_dir() {
        panic!("Resource directory doesn't exist: {}", resource.display());
    }
    let analyzer = IKAnalyzer::load(resource)
        .unwrap_or_else(|status| panic!("Failed to load IKAnalyzer: {status}"));
    // C++: the first five candidates are commented out; only this one runs.
    let queries = [r#"蓝月亮如何在外资夹击中生存,那是全宇宙最有意思的"#];
    for query in queries {
        let terms = analyzer.analyze(query);
        assert!(!terms.is_empty(), "no terms for input: {query}");
        assert!(
            terms.iter().all(|term| !term.text.is_empty()),
            "empty term for input: {query}"
        );
    }
}
