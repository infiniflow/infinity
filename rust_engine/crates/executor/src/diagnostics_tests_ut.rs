use super::*;

#[test]
fn registry_hands_out_increasing_ids_and_tracks_running_queries() {
    let mut registry = QueryRegistry::new(2);
    let id = registry.next_id();
    assert_eq!(id, 1);
    registry.add_running(RunningQuery {
        query_id: id,
        query_kind: "SELECT".to_string(),
        query_text: "select 1".to_string(),
        started: Instant::now(),
        started_wall: SystemTime::now(),
    });
    let running = registry.running();
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].session_id, SESSION_ID);
    assert_eq!(running[0].query_kind, "SELECT");
    assert_eq!(registry.next_id(), 2);
    registry.remove_running(id);
    assert!(registry.running().is_empty());
}

#[test]
fn profile_history_keeps_the_newest_capacity_entries() {
    let mut registry = QueryRegistry::new(2);
    for id in 1..=3 {
        registry.push_finished(ProfileRow {
            query_id: id,
            query_kind: "SELECT".to_string(),
            query_text: format!("select {id}"),
            duration_ns: 1_000,
        });
    }
    let profiles = registry.profiles();
    assert_eq!(profiles.len(), 2);
    assert_eq!(profiles[0].query_id, 3);
    registry.resize(1);
    assert_eq!(registry.capacity(), 1);
    assert_eq!(registry.profiles().len(), 1);
    // A finished query is still addressable by id.
    assert_eq!(
        registry.query(3).map(|q| q.query_kind),
        Some("SELECT".into())
    );
    assert!(registry.query(1).is_none());
}

#[test]
fn elapsed_string_matches_the_reference_units() {
    assert_eq!(elapsed_to_string(Duration::from_nanos(500)), "500ns");
    assert_eq!(elapsed_to_string(Duration::from_micros(3)), "3us");
    assert_eq!(elapsed_to_string(Duration::from_millis(3)), "3ms");
    assert_eq!(elapsed_to_string(Duration::from_secs(2)), "2s");
}
