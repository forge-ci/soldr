//! Gate tests for the Soldr-owned `soldr zccache` compatibility surface.

#![allow(clippy::print_stdout)]

use soldr_cli::core::CommandEnvExt as _;
use std::process::Output;

use serde_json::Value;

use crate::common;

struct EntryEnv {
    /// soldr#3193: first field, so it drops first -- `broker stop` runs
    /// while the fixture HOME below still exists.
    _broker: common::BrokerHomeGuard,
    cache_dir: kernal_api::fs::TemporaryDirectory,
    home_dir: kernal_api::fs::TemporaryDirectory,
}

impl EntryEnv {
    fn new() -> Self {
        let cache_dir = kernal_api::fs::TemporaryDirectory::new().expect("create temp cache dir");
        let home_dir = kernal_api::fs::TemporaryDirectory::new().expect("create temp home dir");
        Self {
            _broker: common::BrokerHomeGuard::new(cache_dir.path(), home_dir.path()),
            cache_dir,
            home_dir,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_spec("zccache", args)
    }

    fn run_spec(&self, spec: &str, args: &[&str]) -> Output {
        self.command()
            .arg(spec)
            .args(args)
            .output()
            .expect("run Soldr-owned zccache compatibility command")
    }

    fn node_cache_command(&self, mount: &std::path::Path) -> std::process::Command {
        let mut command = self.command();
        command
            .env_key(soldr_cli::core::EnvKey::ForgeNodeCache, "1")
            .env_key(soldr_cli::core::EnvKey::ZccacheCacheDir, mount);
        command
    }

    fn caller_cache_command(&self, dir: &std::path::Path) -> std::process::Command {
        let mut command = self.command();
        command.env_key(soldr_cli::core::EnvKey::ZccacheCacheDir, dir);
        command
    }

    fn command(&self) -> std::process::Command {
        let mut command = common::isolated_soldr_command();
        command
            // Keep every compatibility probe inside this test's Soldr-owned
            // root. A caller-set `ZCCACHE_CACHE_DIR` is honoured on every
            // host (soldr#5171), so the default probes run without one.
            .env_key(
                soldr_cli::core::EnvKey::SoldrCacheDir,
                self.cache_dir.path(),
            )
            .env_key(soldr_cli::core::EnvKey::Home, self.home_dir.path())
            .env_key(soldr_cli::core::EnvKey::Userprofile, self.home_dir.path())
            .env_remove_key(soldr_cli::core::EnvKey::ZccacheCacheDir)
            .env_remove_key(soldr_cli::core::EnvKey::ForgeNodeCache);
        command
    }
}

fn combined(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// A refusal prints its own explanation, so the soldr#2024 exit guard must
/// not follow it with "soldr emitted no diagnostic ... a fault in soldr
/// itself" -- that line would contradict the message directly above it and
/// send the reader to file a soldr bug for an unsupported subcommand.
fn assert_explained(text: &str) {
    assert!(
        !text.contains("emitted no diagnostic"),
        "a refusal that explained itself was annotated as unexplained: {text}"
    );
}

#[test]
fn spawning_subcommand_is_refused_with_embedded_hint() {
    let env = EntryEnv::new();
    let output = env.run(&["start"]);
    let text = combined(&output);
    assert!(!output.status.success(), "output: {text}");
    assert_eq!(output.status.code(), Some(2), "output: {text}");
    assert!(
        text.contains("embedded") && text.contains("soldr"),
        "output: {text}"
    );
    assert!(!text.contains("upstream"), "output: {text}");
    assert_explained(&text);
}

#[test]
fn status_subcommand_is_refused() {
    let output = EntryEnv::new().run(&["status"]);
    let text = combined(&output);
    assert_eq!(output.status.code(), Some(2), "output: {text}");
    assert!(
        text.contains("embedded") && text.contains("soldr status"),
        "output: {text}"
    );
    assert!(!text.contains("fetch"), "output: {text}");
    assert_explained(&text);
}

#[test]
fn cache_root_uses_soldr_owned_resolution() {
    let env = EntryEnv::new();
    let output = env.run(&["cache-root", "--json"]);
    let text = combined(&output);
    assert!(output.status.success(), "output: {text}");
    let json: Value = serde_json::from_str(&text).expect("cache-root JSON");
    assert_eq!(json["owner"], "soldr");
    let root = json["cache_root"].as_str().expect("cache root string");
    assert!(root.contains("zccache"), "root: {root}");
}

/// soldr#5171: a caller that sets `ZCCACHE_CACHE_DIR` and persists that
/// directory (a GitHub-hosted job's Actions cache, say) must find the
/// embedded Rust store there on every host, not only on a Forge node. The
/// directory need not exist yet: a cold job's restore step creates nothing.
#[test]
fn caller_zccache_cache_dir_hosts_the_store_on_every_host() {
    if soldr_platform::host::facts::os() == soldr_platform::host::facts::HostOs::Windows {
        return;
    }
    let env = EntryEnv::new();
    let parent = kernal_api::fs::TemporaryDirectory::new().expect("create caller cache parent");
    let caller = parent.path().join("tier2-zccache");
    let daemon = common::isolated_daemon::isolated_daemon_executable(
        &common::soldr_daemon_bin(),
        env.cache_dir.path(),
    );
    let output = env
        .caller_cache_command(&caller)
        .args(["daemon", "start"])
        .env_key(soldr_cli::core::EnvKey::SoldrInternalDaemonExe, daemon)
        .output()
        .expect("start broker-owned daemon");
    assert!(output.status.success(), "output: {}", combined(&output));
    assert!(
        caller.join("daemon-state").is_dir(),
        "the embedded store must initialize under the caller's ZCCACHE_CACHE_DIR"
    );
    let output = env
        .caller_cache_command(&caller)
        .args(["zccache", "cache-root", "--json"])
        .output()
        .expect("query caller cache root");
    let text = combined(&output);
    assert!(output.status.success(), "output: {text}");
    let json: Value = serde_json::from_str(&text).expect("cache-root JSON");
    let caller = caller.canonicalize().expect("canonical caller path");
    assert_eq!(json["cache_root"], caller.to_string_lossy().as_ref());
}

/// A `ZCCACHE_CACHE_DIR` Soldr injected for its own children is not a
/// caller's choice and keeps the Soldr-owned root.
#[test]
fn soldr_managed_zccache_cache_dir_is_not_a_caller_choice() {
    let env = EntryEnv::new();
    let managed = kernal_api::fs::TemporaryDirectory::new().expect("create managed dir");
    let output = env
        .caller_cache_command(managed.path())
        .env_key(
            soldr_cli::core::EnvKey::SoldrManagedZccacheCacheDir,
            managed.path(),
        )
        .args(["zccache", "cache-root", "--json"])
        .output()
        .expect("query cache root");
    let text = combined(&output);
    assert!(output.status.success(), "output: {text}");
    let json: Value = serde_json::from_str(&text).expect("cache-root JSON");
    let fallback: Value =
        serde_json::from_slice(&env.run(&["cache-root", "--json"]).stdout).expect("JSON");
    assert_eq!(json["cache_root"], fallback["cache_root"]);
}

#[test]
fn node_cache_uses_writable_owned_mount() {
    if soldr_platform::host::facts::os() == soldr_platform::host::facts::HostOs::Windows {
        return;
    }
    let mount = kernal_api::fs::TemporaryDirectory::new().expect("create node cache mount");
    let env = EntryEnv::new();
    let daemon = common::isolated_daemon::isolated_daemon_executable(
        &common::soldr_daemon_bin(),
        env.cache_dir.path(),
    );
    let output = env
        .node_cache_command(mount.path())
        .args(["daemon", "start"])
        .env_key(soldr_cli::core::EnvKey::SoldrInternalDaemonExe, daemon)
        .output()
        .expect("start broker-owned daemon");
    assert!(output.status.success(), "output: {}", combined(&output));
    assert!(
        mount.path().join("daemon-state").is_dir(),
        "the embedded cache must initialize under the node mount"
    );
    let output = env
        .node_cache_command(mount.path())
        .args(["zccache", "cache-root", "--json"])
        .output()
        .expect("query node cache root");
    let text = combined(&output);
    assert!(output.status.success(), "output: {text}");
    let json: Value = serde_json::from_str(&text).expect("cache-root JSON");
    let mount = mount.path().canonicalize().expect("canonical mount path");
    assert_eq!(json["cache_root"], mount.to_string_lossy().as_ref());
}

#[test]
fn node_cache_ignores_readonly_mount() {
    if soldr_platform::host::facts::os() == soldr_platform::host::facts::HostOs::Windows {
        return;
    }
    let env = EntryEnv::new();
    let mount = kernal_api::fs::TemporaryDirectory::new().expect("create node cache mount");
    let mut permissions = mount
        .path()
        .metadata()
        .expect("mount metadata")
        .permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(mount.path(), permissions).expect("make mount read-only");
    let output = env
        .node_cache_command(mount.path())
        .args(["zccache", "cache-root", "--json"])
        .output()
        .expect("query node cache root");
    let text = combined(&output);
    assert!(output.status.success(), "output: {text}");
    let json: Value = serde_json::from_str(&text).expect("cache-root JSON");
    let fallback = env.run(&["cache-root", "--json"]);
    let fallback_root: Value = serde_json::from_slice(&fallback.stdout).expect("fallback JSON");
    assert_eq!(json["cache_root"], fallback_root["cache_root"]);
}

#[test]
fn session_end_id_json_routes_to_native_soldr_command() {
    let output = EntryEnv::new().run(&[
        "session-end",
        "--id",
        "00000000-0000-0000-0000-000000000001",
        "--json",
    ]);
    let text = combined(&output);
    assert!(output.status.success(), "output: {text}");
    let json: Value = serde_json::from_str(&text).expect("session-end JSON");
    assert_eq!(json["command"], "session-end");
    assert_eq!(json["session_id"], "00000000-0000-0000-0000-000000000001");
    assert_eq!(json["already_ended"], true);
    assert!(!text.contains("upstream"), "output: {text}");
}

#[test]
fn session_end_legacy_positional_id_remains_a_native_alias() {
    let output = EntryEnv::new().run(&["session-end", "00000000-0000-0000-0000-000000000002"]);
    let text = combined(&output);
    assert!(output.status.success(), "output: {text}");
    assert!(
        text.contains("session-end: 00000000-0000-0000-0000-000000000002"),
        "output: {text}"
    );
    assert!(!text.contains("upstream"), "output: {text}");
}

#[test]
fn version_flag_is_served_by_soldr() {
    let output = EntryEnv::new().run(&["--version"]);
    let text = combined(&output);
    assert!(output.status.success(), "output: {text}");
}

#[test]
fn help_and_no_args_are_reserved_without_fetching() {
    let env = EntryEnv::new();
    let help = env.run(&["--help"]);
    let help_text = combined(&help);
    assert!(help.status.success(), "output: {help_text}");
    assert!(
        help_text.contains("compatibility commands"),
        "output: {help_text}"
    );

    let bare = env.run(&[]);
    let bare_text = combined(&bare);
    assert_eq!(bare.status.code(), Some(2), "output: {bare_text}");
    assert!(
        bare_text.contains("compatibility commands"),
        "output: {bare_text}"
    );
    assert!(!bare_text.contains("fetch"), "output: {bare_text}");
    assert_explained(&bare_text);
}

#[test]
fn version_selector_is_rejected_without_external_resolution() {
    let output = EntryEnv::new().run_spec("zccache@1.2.3", &["cache-root"]);
    let text = combined(&output);
    assert_eq!(output.status.code(), Some(2), "output: {text}");
    assert!(
        text.contains("version selectors are unsupported"),
        "output: {text}"
    );
    assert!(text.contains("embedded in soldr"), "output: {text}");
    assert!(!text.contains("fetch"), "output: {text}");
    assert_explained(&text);
}

#[test]
fn retired_and_unsupported_forms_have_migration_guidance() {
    for args in [
        ["rust-plan"].as_slice(),
        ["unknown-upstream-command"].as_slice(),
    ] {
        let output = EntryEnv::new().run(args);
        let text = combined(&output);
        assert_eq!(
            output.status.code(),
            Some(2),
            "args={args:?} output: {text}"
        );
        assert!(text.contains("soldr cargo"), "args={args:?} output: {text}");
        assert!(!text.contains("fetch"), "args={args:?} output: {text}");
        assert_explained(&text);
    }
}

#[test]
fn stop_targets_soldr_daemon_and_leaves_no_upstream_runtime_copy() {
    let env = EntryEnv::new();
    let stop = env.run(&["stop"]);
    let text = combined(&stop);
    assert!(stop.status.success(), "output: {text}");
    assert!(
        text.contains("soldr-daemon: not running") || text.contains("soldr-daemon: stopped"),
        "stop must report the Soldr daemon target, not an inherited upstream endpoint: {text}"
    );
    assert!(!text.contains("zccache-daemon"), "output: {text}");
    let mut stack = vec![env.cache_dir.path().to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let name = entry.file_name().to_string_lossy().to_string();
                assert!(!name.starts_with("zccache-daemon"), "found {path:?}");
            }
        }
    }
}
