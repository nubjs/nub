use super::*;

fn linker_with(patterns: &[&str]) -> Linker {
    // Construct a Linker without touching disk: we only call
    // `public_hoist_matches`, which never looks at `store` or
    // `virtual_store`. A dummy store is acceptable because
    // Store::clone is cheap and this test never invokes a method
    // that would actually touch the CAS.
    let store = Store::at(std::env::temp_dir().join("aube-public-hoist-test"));
    let strs: Vec<String> = patterns.iter().map(|s| s.to_string()).collect();
    Linker::new(&store, LinkStrategy::Copy).with_public_hoist_pattern(&strs)
}

#[test]
fn empty_pattern_matches_nothing() {
    let l = linker_with(&[]);
    assert!(!l.public_hoist_matches("react"));
    assert!(!l.public_hoist_matches("eslint"));
}

#[test]
fn wildcard_matches_substring() {
    let l = linker_with(&["*eslint*", "*prettier*"]);
    assert!(l.public_hoist_matches("eslint"));
    assert!(l.public_hoist_matches("eslint-plugin-react"));
    assert!(l.public_hoist_matches("@typescript-eslint/parser"));
    assert!(l.public_hoist_matches("prettier"));
    assert!(!l.public_hoist_matches("react"));
}

#[test]
fn exact_name_match() {
    let l = linker_with(&["react"]);
    assert!(l.public_hoist_matches("react"));
    assert!(!l.public_hoist_matches("react-dom"));
}

#[test]
fn negation_excludes_positive_match() {
    let l = linker_with(&["*eslint*", "!eslint-config-*"]);
    assert!(l.public_hoist_matches("eslint"));
    assert!(l.public_hoist_matches("eslint-plugin-react"));
    assert!(!l.public_hoist_matches("eslint-config-next"));
}

/// pnpm's matcher: the case counts, a bracket is itself, and ignores alone hoist
/// everything else.
#[test]
fn patterns_read_as_pnpm_reads_them() {
    let l = linker_with(&["*ESLINT*", "[r]eact"]);
    assert!(!l.public_hoist_matches("eslint"));
    assert!(!l.public_hoist_matches("react"));
    let l = linker_with(&["!eslint-config-*"]);
    assert!(l.public_hoist_matches("react"));
    assert!(!l.public_hoist_matches("eslint-config-next"));
}
