use super::*;

/// The usage text keeps the debug commands in their own line.
///
/// They are this port's own, so presenting them beside `serve` and
/// `conformance` would read as if the reference had them; a reader who
/// deletes one group by mistake has this test to tell them.
#[test]
fn usage_lists_the_debug_commands_separately() {
    let text = usage_text();
    let (engine, debug) = text
        .split_once("debug, no server:")
        .unwrap_or_else(|| panic!("no debug section in:\n{text}"));
    for name in DEBUG_SUBCOMMANDS {
        assert!(debug.contains(name), "{name} is not under the debug line");
        assert!(
            !engine.contains(name),
            "{name} is listed as an engine command"
        );
    }
    // A real engine command stays out of the debug line.
    assert!(engine.contains("serve"));
    assert!(!debug.contains("serve"));
}

/// `create-table` reports the name the catalog stored, not the argument.
///
/// A bare argument is recorded qualified (`default_db.t`), so echoing what
/// the user typed made `create-table` and `list-tables` disagree about the
/// same table.
#[test]
fn create_table_reports_the_stored_name() {
    let dir = std::env::temp_dir().join(format!("infcli-name-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let c = Catalog::open(&dir).unwrap();

    // A bare argument: the returned record already names it the way a later
    // read will. `create_table` qualifies a bare name to `default_db`
    // before it allocates the id, so the echo and the stored record are the
    // same string and cannot disagree.
    let t = c.create_table("t1", &["a".to_string()]).unwrap();
    assert_eq!(t.name, "default_db.t1");
    assert_eq!(stored_table_name(&c, "t1", &t.name), "default_db.t1");

    // A qualified argument stays as given.
    let t2 = c.create_table("default_db.t2", &["x".to_string()]).unwrap();
    assert_eq!(
        stored_table_name(&c, "default_db.t2", &t2.name),
        "default_db.t2"
    );

    // Both names match what `list-tables` prints.
    let listed: Vec<String> = c
        .list_tables()
        .unwrap()
        .into_iter()
        .map(|m| m.name)
        .collect();
    assert_eq!(listed, vec!["default_db.t1", "default_db.t2"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An inline comment after a quoted value is not part of the value.
///
/// The shipped config documents each key with a trailing comment, and the
/// stricter validation would otherwise reject the size and stop startup.
#[test]
fn an_inline_comment_is_not_part_of_the_value() {
    let text = "buffer_manager_size = \"512MB\" # container budget\n";
    assert_eq!(
        toml_value(text, "buffer_manager_size").as_deref(),
        Some("512MB")
    );
    // A `#` inside the quotes is part of the value.
    let text = "temp_dir = \"/var/inf#inity/tmp\"\n";
    assert_eq!(
        toml_value(text, "temp_dir").as_deref(),
        Some("/var/inf#inity/tmp")
    );
    // No comment at all still works, and a bare number survives.
    assert_eq!(
        toml_value("cleanup_interval = 25\n", "cleanup_interval").as_deref(),
        Some("25")
    );
}

/// `serve <dir> [host:port] [-f <path>]` finds its config without
/// mistaking a positional for one, wherever the option sits.
///
/// The `serve` arm used to pass an empty string to `configure_server`, so a
/// `-f` the operator wrote was parsed and then dropped: every `[wal]`
/// setting in the file was ignored on that entry point. The address was
/// read from `args[2]`, so `-f` before `host:port` became the address.
#[test]
fn serve_finds_its_config_among_the_positionals() {
    let argv = |s: &[&str]| s.iter().map(|v| v.to_string()).collect::<Vec<_>>();
    let serve = |s: &[&str]| {
        let (positionals, config) = parse_serve_subcommand(&argv(s)[1..]);
        (positionals, config)
    };

    // The option after the address.
    let (p, config) = serve(&["serve", "/data", "127.0.0.1:23817", "-f", "c.toml"]);
    assert_eq!(p, ["/data", "127.0.0.1:23817"]);
    assert_eq!(config.as_deref(), Some("c.toml"));

    // The option between the positionals: `-f` must not become the address.
    let (p, config) = serve(&["serve", "/data", "-f", "c.toml", "127.0.0.1:23817"]);
    assert_eq!(p, ["/data", "127.0.0.1:23817"]);
    assert_eq!(config.as_deref(), Some("c.toml"));

    let (p, config) = serve(&["serve", "/data", "--config=c.toml"]);
    assert_eq!(p, ["/data"]);
    assert_eq!(config.as_deref(), Some("c.toml"));

    // No flag: the engine's own defaults, not a missing-file error.
    let (p, config) = serve(&["serve", "/data"]);
    assert_eq!(p, ["/data"]);
    assert_eq!(config, None);

    // A positional that merely contains the letters is not the flag, and
    // `-m` is accepted without becoming one.
    let (p, config) = serve(&["serve", "/data", "host-f:23817", "-m"]);
    assert_eq!(p, ["/data", "host-f:23817"]);
    assert_eq!(config, None);
}
