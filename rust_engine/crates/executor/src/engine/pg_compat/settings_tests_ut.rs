use super::*;

#[test]
fn search_path_preserves_the_default_command_and_public_schema() {
    assert_eq!(display_path(&default_path()), r#""$user", public"#);
    assert_eq!(display_path(&["default".into()]), r#""default""#);
}
