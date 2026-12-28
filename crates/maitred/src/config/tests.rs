use super::parse::{FALLBACK_BLOCK_AT, gigabytes_to_bytes, plugin_ref};
use super::*;

#[test]
fn default_config_parses() {
    let config = parse(DEFAULT_CONFIG, Path::new("/")).unwrap();
    assert!(config.locks.contains_key("xcodebuild"));
    assert!(config.locks.contains_key("ios-sim"));
}

#[test]
fn lock_table_overrides_defaults_and_unlisted_uses_defaults() {
    let text = r#"
        [defaults]
        capacity = 5
        memory_gb = 2
        [locks.build]
        capacity = 1
    "#;
    let config = parse(text, Path::new("/")).unwrap();
    let build = config.lock("build").unwrap();
    assert_eq!(build.capacity, 1);
    assert_eq!(build.memory_bytes, gigabytes_to_bytes(2.0));
    let gradle = config.lock("gradle").unwrap();
    assert_eq!(gradle.capacity, 5);
    assert_eq!(gradle.block_at, FALLBACK_BLOCK_AT);
}

#[test]
fn unlisted_locks_can_be_refused() {
    let config = parse("allow_unlisted = false", Path::new("/")).unwrap();
    assert!(config.lock("gradle").is_none());
}

#[test]
fn plugin_is_a_program_name_or_a_path() {
    let base = Path::new("/etc/maitred");
    let command = PluginRef::Command("maitred-ios-sim".into());
    assert_eq!(plugin_ref("maitred-ios-sim", base), command);
    let relative = PluginRef::Path("/etc/maitred/plugins/gradle".into());
    assert_eq!(plugin_ref("./plugins/gradle", base), relative);
    assert!(parse("[locks.a]\nplugin = \"builtin:ios-sim\"", base).is_err());
}

#[test]
fn unknown_keys_and_missing_groups_are_errors() {
    assert!(parse("[locks.a]\ncapasity = 1", Path::new("/")).is_err());
    assert!(parse("[locks.a]\ngroup = \"heavy\"", Path::new("/")).is_err());
    assert!(parse("[locks.a]\nhand_over = true", Path::new("/")).is_err());
}
