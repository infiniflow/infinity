use super::Engine;

#[test]
fn the_beam_follows_the_tree_and_never_undercuts_a_statement() {
    // A small tree keeps the floor.
    assert_eq!(Engine::search_width(None, 12), 32);
    // 1452 leaves (2904 partitions) held recall 1.000 at 32.
    assert_eq!(Engine::search_width(None, 2904), 32);
    // 2856 leaves needed 64.
    assert!(Engine::search_width(None, 5712) >= 63);
    // A huge tree is capped rather than scanning a slice of the table.
    assert_eq!(Engine::search_width(None, 4_000_000), 256);
    // A statement's own beam always wins, and never becomes zero.
    assert_eq!(Engine::search_width(Some(8), 4_000_000), 8);
    assert_eq!(Engine::search_width(Some(0), 100), 1);
}
