//! Every library of the forge family this workspace links exists once and follows its `main`. A `rev` pin, here
//! or in a sibling, builds a second, older copy next to the current one.

#[test]
fn every_library_of_ours_exists_once_and_is_not_pinned() {
    let lock = include_str!("../../Cargo.lock");
    let mut names = std::collections::BTreeSet::new();
    let (mut doubled, mut pinned) = (Vec::new(), Vec::new());
    for package in lock.split("[[package]]") {
        let field = |key: &str| package.lines().find_map(|line| line.strip_prefix(key));
        let Some(source) = field("source = ").filter(|s| s.contains("/corbet-")) else {
            continue;
        };
        let name = field("name = ").unwrap_or_default();
        if !names.insert(name) {
            doubled.push(name);
        }
        if source.contains("?rev=") {
            pinned.push(name);
        }
    }
    assert!(
        doubled.is_empty() && pinned.is_empty(),
        "linked twice: {doubled:?}; pinned by revision: {pinned:?}"
    );
}
