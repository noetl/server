//! Environment edges for the migrated `NOETL_*` booleans (design §4.3).
//!
//! The string-level equivalence (frozen oracles A/B/B′/C, exhaustive and seeded
//! property corpora, negative controls) lives in `src/env_flag.rs`, because it
//! needs the private `OffFlag::eval`. This file drives the public surface through
//! the real process environment: unset, empty, non-UTF-8, and a few values, for
//! every `OffFlag`, plus `parse_flag`'s refusal.

use noetl_server::env_flag::{self, OFF_FLAGS};
use noetl_server::services::event_archive::parse_flag;
use serial_test::serial;

/// Run `f` with `var` set to `value` (or removed), restoring the previous value.
fn with_env<T>(var: &str, value: Option<&std::ffi::OsStr>, f: impl FnOnce() -> T) -> T {
    let prev = std::env::var_os(var);
    match value {
        Some(v) => unsafe { std::env::set_var(var, v) },
        None => unsafe { std::env::remove_var(var) },
    }
    let out = f();
    match prev {
        Some(v) => unsafe { std::env::set_var(var, v) },
        None => unsafe { std::env::remove_var(var) },
    }
    out
}

fn enabled_with(var: &str, value: Option<&str>) -> Vec<bool> {
    OFF_FLAGS
        .iter()
        .filter(|f| f.var() == var)
        .map(|f| with_env(var, value.map(std::ffi::OsStr::new), || f.enabled()))
        .collect()
}

#[test]
#[serial]
fn every_off_flag_is_off_when_unset_empty_or_unrecognised() {
    for flag in OFF_FLAGS {
        for value in [None, Some(""), Some("   "), Some("enabled"), Some("ture")] {
            assert_eq!(
                enabled_with(flag.var(), value),
                vec![false],
                "{} must be off for {value:?}",
                flag.var()
            );
        }
    }
}

#[test]
#[serial]
fn every_off_flag_accepts_the_house_vocabulary() {
    for flag in OFF_FLAGS {
        for value in ["1", "true", " TRUE ", "Yes", "on\n", "\u{00A0}on\u{3000}"] {
            assert_eq!(
                enabled_with(flag.var(), Some(value)),
                vec![true],
                "{} must be on for {value:?}",
                flag.var()
            );
        }
        for value in ["0", "false", "No", " off "] {
            assert_eq!(
                enabled_with(flag.var(), Some(value)),
                vec![false],
                "{} must be off for {value:?}",
                flag.var()
            );
        }
    }
}

#[cfg(unix)]
#[test]
#[serial]
fn non_utf8_is_off() {
    use std::os::unix::ffi::OsStrExt;
    let raw = std::ffi::OsStr::from_bytes(b"tru\xffe");
    for flag in OFF_FLAGS {
        assert!(
            !with_env(flag.var(), Some(raw), || flag.enabled()),
            "{} must be off for non-UTF-8",
            flag.var()
        );
    }
}

/// The wrappers the call sites use still answer through the same variable.
#[test]
#[serial]
fn call_site_wrappers_follow_their_flag() {
    use noetl_server::services::result_tier_gc as gc;
    type Case = (&'static str, fn() -> bool);
    let cases: [Case; 6] = [
        (
            noetl_server::chain_advance::CHAIN_ADVANCE_ENV,
            noetl_server::chain_advance::chain_advance_enabled,
        ),
        (
            "NOETL_EXECUTION_STATUS_FROM_STEPS",
            noetl_server::db::queries::event::status_from_steps_enabled,
        ),
        ("NOETL_RESULT_TIER_GC", gc::gc_enabled),
        ("NOETL_STATE_SHARD_GC", gc::state_shard_gc_enabled),
        ("NOETL_RESULT_TIER_GC_SINK_GATE", gc::sink_gate_enabled),
        (
            noetl_server::services::event_archive::FLOOR_EXACT_ENV,
            noetl_server::services::event_archive::floor_exact_enabled,
        ),
    ];
    for (var, f) in cases {
        assert!(with_env(var, Some("on".as_ref()), f), "{var}=on");
        assert!(!with_env(var, Some("off".as_ref()), f), "{var}=off");
        assert!(!with_env(var, None, f), "{var} unset");
    }
    let content = noetl_server::handlers::ehdb_parity::content_parity_enabled;
    let var = noetl_server::handlers::ehdb_parity::CONTENT_PARITY_ENV;
    assert!(with_env(var, Some("YES".as_ref()), content));
    assert!(!with_env(var, None, content));
    let parity = noetl_server::handlers::ehdb_projection_parity::parity_enabled;
    let var = noetl_server::handlers::ehdb_projection_parity::PARITY_ENABLED_ENV;
    assert!(with_env(var, Some("1".as_ref()), parity));
    assert!(!with_env(var, None, parity));
    assert_eq!(env_flag::CHAIN_ADVANCE.var(), "NOETL_CHAIN_ADVANCE");
}

/// `parse_flag` keeps refusing what it refused, with the same text.
#[test]
fn parse_flag_refusal_is_unchanged() {
    assert_eq!(parse_flag("NOETL_EHDB_PRUNE_ENABLED", " On "), Ok(true));
    assert_eq!(parse_flag("NOETL_EHDB_PRUNE_ENABLED", "NO"), Ok(false));
    assert_eq!(
        parse_flag("NOETL_EHDB_PRUNE_ENABLED", "enabled"),
        Err(
            "NOETL_EHDB_PRUNE_ENABLED=\"enabled\" is not a boolean (use true/false, 1/0, \
             yes/no, on/off). Refused rather than read as false, because a typo in a \
             data-deleting flag must not look like 'off'."
                .to_string()
        )
    );
    assert!(parse_flag("NOETL_EHDB_ARCHIVE_ENABLED", "").is_err());
}
