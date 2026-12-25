// The macros are the API; these pin the shapes a call site actually uses.
#[test]
fn macros_accept_message_only_and_with_fields() {
    crate::log_info!("plain message");
    crate::log_warn!("count = {}", 3);
    crate::log_error!("reclaim plan: {} tables", 16; tables = 16, total_mib = 476);
    crate::log_debug!("trailing comma tolerated",);
}

#[test]
fn a_filtered_level_is_not_written() {
    // Nothing to assert on output here (records go to stderr), but the
    // path must not panic when the level is above the message's.
    crate::log::set_level(crate::log::Level::Critical);
    crate::log_info!("invisible");
    crate::log_critical!("visible");
    crate::log::set_level(crate::log::Level::Info);
}
