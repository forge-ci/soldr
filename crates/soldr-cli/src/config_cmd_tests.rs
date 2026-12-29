//! soldr#3696: `soldr config` get/set/list/path over `config.toml`.
//! Every test uses an explicit temp config path, never the real `~/.soldr`.

use super::*;
use crate::cli_args::{Cli, Commands};
use clap::Parser;

fn temp_config() -> (kernal_api::fs::TemporaryDirectory, std::path::PathBuf) {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = dir.path().join("config.toml");
    (dir, path)
}

#[test]
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn cli_parses_config_get_known_key() {
    let cli = Cli::try_parse_from(["soldr", "config", "get", "linker"]).unwrap();
    match cli.command {
        Commands::Config {
            command: Some(ConfigSubcommand::Get { key, .. }),
        } => assert_eq!(key, "linker"),
        _ => panic!("`soldr config get linker` did not parse as Config::Get"),
    }
}

#[test]
fn get_known_key_returns_value_from_file() {
    let (_d, path) = temp_config();
    std::fs::write(&path, "linker = \"mold\"\n[cook]\nmax_total_gb = 7\n").unwrap();
    assert_eq!(
        config_get(&path, "linker").unwrap().as_deref(),
        Some("mold")
    );
    assert_eq!(
        config_get(&path, "cook.max_total_gb").unwrap().as_deref(),
        Some("7")
    );
    assert_eq!(config_get(&path, "cook.zstd_level").unwrap(), None);
}

#[test]
fn set_then_get_and_list_round_trip() {
    let (_d, path) = temp_config();
    std::fs::write(&path, "# keep me\n[gc]\n").unwrap();
    config_set(&path, "linker", "rust-lld").unwrap();
    config_set(&path, "cook.max_total_gb", "12").unwrap();
    config_set(&path, "cook.auto_hydrate", "false").unwrap();
    config_set(&path, "pins.zccache", "1.12.5").unwrap();
    assert_eq!(
        config_get(&path, "linker").unwrap().as_deref(),
        Some("rust-lld")
    );
    assert_eq!(
        config_get(&path, "cook.max_total_gb").unwrap().as_deref(),
        Some("12")
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("# keep me"), "comments preserved: {text}");
    // The real loader must accept what we wrote, with typed values.
    let cfg = crate::core::SoldrConfig::load(&path).unwrap();
    assert_eq!(cfg.cook.max_total_gb, 12);
    assert!(!cfg.cook.auto_hydrate);
    assert_eq!(cfg.pins.pin_for("zccache"), Some("1.12.5"));
    let list = config_list(&path).unwrap();
    assert!(list.contains(&("linker".to_string(), "rust-lld".to_string())));
    assert!(list.contains(&("cook.max_total_gb".to_string(), "12".to_string())));
    assert!(list.contains(&("pins.zccache".to_string(), "1.12.5".to_string())));
}

#[test]
fn set_rejects_values_the_loader_would_refuse() {
    let (_d, path) = temp_config();
    assert!(config_set(&path, "cook.max_total_gb", "lots").is_err());
    assert!(config_set(&path, "cook.no_such_knob", "1").is_err());
    assert!(config_set(&path, "nosuchsection.x", "1").is_err());
    assert!(!path.exists(), "a rejected set must not write the file");
}

#[test]
fn list_on_missing_file_is_empty() {
    let (_d, path) = temp_config();
    assert!(config_list(&path).unwrap().is_empty());
    assert_eq!(config_get(&path, "linker").unwrap(), None);
}

#[test]
fn set_gnu_linux_sysroot_round_trips_on_empty_config() {
    let (_d, path) = temp_config();
    config_set(&path, "gnu-linux-sysroot", "/").expect("gnu-linux-sysroot must be accepted");
    assert_eq!(
        config_get(&path, "gnu-linux-sysroot").unwrap().as_deref(),
        Some("/")
    );
    assert_eq!(
        config_get(&path, "gnu_linux_sysroot").unwrap().as_deref(),
        Some("/")
    );
    let cfg = crate::core::SoldrConfig::load(&path).expect("SoldrConfig must load");
    assert_eq!(cfg.gnu_linux_sysroot.as_deref(), Some("/"));

    // Quoted TOML string form also unwraps cleanly instead of double-quoting.
    config_set(&path, "gnu-linux-sysroot", r#""/opt/sysroot""#).unwrap();
    let cfg2 = crate::core::SoldrConfig::load(&path).expect("SoldrConfig must load quoted");
    assert_eq!(cfg2.gnu_linux_sysroot.as_deref(), Some("/opt/sysroot"));
}

#[test]
fn set_linker_subkey_on_empty_config_reports_typed_scalar_error_not_toml_parse_error() {
    let (_d, path) = temp_config();
    let err = config_set(&path, "linker.sysroot", r#""/""#)
        .expect_err("linker is a scalar key, not a table");
    let msg = err.to_string();
    assert!(
        !msg.contains("TOML parse error"),
        "must reject via typed ConfigKey rather than synthesizing invalid [linker] TOML: {msg}"
    );
    assert!(
        msg.contains("scalar") && msg.contains("linker") && msg.contains("gnu-linux-sysroot"),
        "error should explain that `linker` is a scalar setting and suggest gnu-linux-sysroot: {msg}"
    );
    assert!(!path.exists(), "rejected set must not create config.toml");
}

#[test]
fn set_table_keys_on_missing_config_produces_valid_toml_and_covers_prune() {
    let (_d, path) = temp_config();
    config_set(&path, "prune.enabled", "false").unwrap();
    config_set(&path, "prune.idle_secs", "7200").unwrap();
    config_set(&path, "pins.zccache", "1.0").unwrap();
    config_set(&path, "gc.allowlist_roots", r#"["~/dev", "/work"]"#).unwrap();
    config_set(&path, "zccache.mode", "copy").unwrap();
    let cfg = crate::core::SoldrConfig::load(&path).unwrap();
    assert!(!cfg.prune.enabled);
    assert_eq!(cfg.prune.idle_secs, 7200);
    assert_eq!(cfg.pins.pin_for("zccache"), Some("1.0"));
    assert_eq!(
        cfg.gc.allowlist_roots.as_deref(),
        Some(&["~/dev".to_string(), "/work".to_string()][..])
    );
    assert_eq!(cfg.zccache.mode.as_deref(), Some("COPY"));
}

#[test]
fn config_key_covers_every_soldr_config_field_exhaustively() {
    // Compile-time exhaustiveness guard: adding any field to `SoldrConfig` or
    // its nested section structs breaks compilation here until `ConfigKey` is
    // updated in lockstep.
    let cfg = crate::core::SoldrConfig::default();
    let crate::core::SoldrConfig {
        gc: crate::core::GcConfig { allowlist_roots: _ },
        auto_gc:
            crate::core::AutoGcConfig {
                enabled: _,
                trigger_free_gb: _,
                target_free_gb: _,
                trigger_free_percent: _,
                target_free_percent: _,
                min_age_secs: _,
                stale_target_days: _,
                dedupe_targets: _,
                max_total_gb: _,
            },
        linker: _,
        gnu_linux_sysroot: _,
        cook:
            crate::core::CookConfig {
                auto_hydrate: _,
                max_total_gb: _,
                max_age_days: _,
                keep_per_origin: _,
                zstd_level: _,
                zstd_long_window: _,
            },
        pins: crate::core::PinsConfig { tools: _ },
        jobs:
            crate::core::jobs::JobsConfig {
                max_parallel_compiles: _,
                adaptive: _,
                adaptive_ceiling: _,
                adaptive_memory_reserve_bytes: _,
                adaptive_memory_per_slot_bytes: _,
                exclusive_below_available_gib: _,
            },
        zccache:
            crate::core::materialization_mode::ZccacheModeConfig {
                mode: _,
                max_size_gb: _,
            },
        install:
            crate::core::InstallConfig {
                source_ttl_days: _,
                source_max_gb: _,
            },
        prune:
            crate::core::PruneConfig {
                enabled: _,
                idle_secs: _,
            },
    } = cfg;

    for key in [
        "linker",
        "gnu-linux-sysroot",
        "gnu_linux_sysroot",
        "gc.allowlist_roots",
        "auto_gc.enabled",
        "auto_gc.trigger_free_gb",
        "auto_gc.target_free_gb",
        "auto_gc.trigger_free_percent",
        "auto_gc.target_free_percent",
        "auto_gc.min_age_secs",
        "auto_gc.stale_target_days",
        "auto_gc.dedupe_targets",
        "auto_gc.max_total_gb",
        "cook.auto_hydrate",
        "cook.max_total_gb",
        "cook.max_age_days",
        "cook.keep_per_origin",
        "cook.zstd_level",
        "cook.zstd_long_window",
        "pins.zccache",
        "jobs.max_parallel_compiles",
        "jobs.adaptive",
        "jobs.adaptive_ceiling",
        "jobs.adaptive_memory_reserve_bytes",
        "jobs.adaptive_memory_per_slot_bytes",
        "jobs.exclusive_below_available_gib",
        "zccache.mode",
        "zccache.max_size_gb",
        "install.source_ttl_days",
        "install.source_max_gb",
        "prune.enabled",
        "prune.idle_secs",
    ] {
        assert!(
            ConfigKey::parse(key).is_ok(),
            "expected ConfigKey::parse to accept `{key}`"
        );
    }
}
