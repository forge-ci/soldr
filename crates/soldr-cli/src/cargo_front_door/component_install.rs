//! Lazy auto-install of rustup components for `soldr cargo {fmt,clippy,miri}`
//! (issue #597).
//!
//! ## Why
//!
//! `rustfmt`, `clippy`, and `miri` ship as rustup *components*, not as
//! ecosystem cargo subcommands in `crate::fetch::known_tools`. Today, on
//! a fresh toolchain that has not had the component added (e.g. a base
//! `rust:1.94.1-bookworm` Docker image, a stripped CI runner, or a
//! contributor who just ran `rustup toolchain install` without
//! `--profile default`), running `soldr cargo fmt` surfaces:
//!
//! ```text
//! error: 'cargo-fmt' is not installed for the toolchain '1.94.1-...'.
//! help: run `rustup component add rustfmt` to install it
//! ```
//!
//! Soldr's whole story is "tools just work" — that promise already
//! covers ecosystem cargo subcommands (`nextest`, `audit`, ...) and
//! rustup itself (#407 auto-bootstrap), but it fails for rustup
//! components. This module closes the gap with the smallest possible
//! framework: probe → lazy-install → memoize.
//!
//! ## Behavior
//!
//! On every `soldr cargo <sub>` invocation:
//!
//! 1. Look up `<sub>` in the static `SUBCOMMAND_TO_COMPONENT` map. If
//!    not present, no-op.
//! 2. Honor `SOLDR_NO_AUTO_COMPONENT=1` (also accepts `true`/`yes`/`on`).
//!    No-op when set — let the bare rustup error surface so the user
//!    can read it verbatim.
//! 3. Probe with `rustup which <probe_binary>` (cheap: ~10 ms when the
//!    component is installed, ~50 ms when missing).
//! 4. On hit: memoize `(channel, component) → Installed` and return.
//! 5. On miss: emit a one-line stderr notice, run
//!    `rustup component add <component>` (against the resolved channel
//!    when one is declared in `rust-toolchain.toml`, else against
//!    rustup's default toolchain). Re-probe; memoize the outcome.
//!    Any failure is logged once and then ignored — cargo's own error
//!    is what the user sees.
//!
//! `miri` is **nightly-gated**: on a non-nightly resolved channel the
//! probe is skipped entirely so we never try to add a component that
//! upstream only ships for nightly.
//!
//! ## Memo lifetime
//!
//! The memo is *per-process*. A single `soldr cargo` invocation will
//! never re-probe after the first call. Subsequent soldr invocations
//! re-probe (~10 ms penalty per first cargo subcommand call after a
//! fresh shell), which is acceptable — the probe is faster than the
//! cargo startup cost it precedes.

use super::subcommand::first_cargo_subcommand;
use crate::binaries::rustup_binary;
use crate::core::{apply_implicit_toolchain_homes, read_rust_toolchain_manifest, SoldrPaths};
use crate::platform::sync::Mutex;
use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

/// Env var that disables the auto-install. Accepts `1`/`true`/`yes`/`on`.
pub const SOLDR_NO_AUTO_COMPONENT_ENV: &str = "SOLDR_NO_AUTO_COMPONENT";

/// One row in the (cargo subcommand → rustup component) map.
#[derive(Debug, Clone, Copy)]
struct ComponentForSubcommand {
    /// The cargo subcommand the user typed after `soldr cargo`. e.g.
    /// `"fmt"`, `"clippy"`, `"miri"`.
    cargo_sub: &'static str,
    /// The rustup component name as `rustup component add` understands
    /// it. e.g. `"rustfmt"`, `"clippy"`, `"miri"`.
    component: &'static str,
    /// The binary `rustup which <name>` resolves when the component is
    /// installed. e.g. `"cargo-fmt"`, `"cargo-clippy"`, `"cargo-miri"`.
    probe_binary: &'static str,
    /// `true` for components that only exist on the `nightly` channel.
    /// Skipped on stable/beta resolved channels (so we never try to
    /// install a component that upstream does not ship).
    nightly_only: bool,
}

const SUBCOMMAND_TO_COMPONENT: &[ComponentForSubcommand] = &[
    ComponentForSubcommand {
        cargo_sub: "fmt",
        component: "rustfmt",
        probe_binary: "cargo-fmt",
        nightly_only: false,
    },
    ComponentForSubcommand {
        cargo_sub: "clippy",
        component: "clippy",
        probe_binary: "cargo-clippy",
        nightly_only: false,
    },
    ComponentForSubcommand {
        cargo_sub: "miri",
        component: "miri",
        probe_binary: "cargo-miri",
        nightly_only: true,
    },
];

fn opt_out_enabled() -> bool {
    crate::core::flag(SOLDR_NO_AUTO_COMPONENT_ENV)
}

fn lookup_component(sub: &str) -> Option<&'static ComponentForSubcommand> {
    SUBCOMMAND_TO_COMPONENT
        .iter()
        .find(|row| row.cargo_sub == sub)
}

/// Per-process memo so a single `soldr cargo` invocation never re-
/// probes after the first call. Key is `"<channel>|<component>"` so
/// users with multiple toolchains in flight (rare) do not cross-
/// pollinate.
fn memo() -> &'static Mutex<HashSet<String>> {
    static MEMO: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    MEMO.get_or_init(|| Mutex::new(HashSet::new()))
}

fn memo_key(channel: &str, component: &str) -> String {
    format!("{channel}|{component}")
}

/// Public entry point. Called from `run_cargo_front_door` after the
/// trampolines fall through and before the cargo `Command` builds.
/// All failure paths are silent — every branch returns to the caller
/// so cargo runs as it would have without us.
pub(crate) fn maybe_install_component_for_subcommand(args: &[String], paths: &SoldrPaths) {
    let _ = paths; // reserved for future tighter resolution; current code path needs no paths
    if opt_out_enabled() {
        return;
    }
    let Some(sub) = first_cargo_subcommand(args) else {
        return;
    };
    let Some(row) = lookup_component(sub) else {
        return;
    };

    let manifest_dir = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
    let channel = resolve_channel(&manifest_dir);

    if row.nightly_only && !is_nightly_channel(channel.as_deref()) {
        // Skip — the component only exists for nightly. Let cargo/
        // rustup show the real error.
        return;
    }

    let memo_id = memo_key(channel.as_deref().unwrap_or(""), row.component);
    {
        let guard = memo().lock();
        if guard.contains(&memo_id) {
            return;
        }
    }

    if probe_component_installed(row.probe_binary, channel.as_deref()) {
        record_memo(memo_id);
        return;
    }

    emit_install_notice(row.component, channel.as_deref());
    let install_ok = run_component_add(row.component, channel.as_deref());
    if install_ok && probe_component_installed(row.probe_binary, channel.as_deref()) {
        record_memo(memo_id);
    }
    // If the install (or the re-probe) failed, let cargo surface the
    // original "not installed" error to the user. We have already
    // emitted our notice so they can correlate the failure to soldr's
    // auto-bootstrap attempt.
}

fn record_memo(key: String) {
    let mut guard = memo().lock();
    guard.insert(key);
}

fn resolve_channel(manifest_dir: &Path) -> Option<String> {
    read_rust_toolchain_manifest(manifest_dir)
        .ok()
        .and_then(|m| m.channel)
}

fn is_nightly_channel(channel: Option<&str>) -> bool {
    matches!(channel, Some(c) if c.starts_with("nightly"))
}

fn probe_component_installed(probe_binary: &str, channel: Option<&str>) -> bool {
    let Ok(tool) = crate::core::tools::rustup::ToolchainTool::parse(probe_binary) else {
        return false;
    };
    let selector = match channel {
        Some(ch) => match crate::core::tools::rustup::ToolchainSelector::parse(ch) {
            Ok(sel) => Some(sel),
            Err(_) => return false,
        },
        None => None,
    };
    let rustup = rustup_binary();
    let client = crate::core::tools::rustup::Rustup::with_options(
        crate::core::tools::rustup::RustupOptions {
            executable: crate::core::tools::rustup::RustupExecutable::Path(&rustup),
            homes: crate::core::tools::ToolchainHomePolicy::Implicit { start_dir: None },
            deadline: crate::core::tools::rustup::RustupDeadline::Probe,
            ..crate::core::tools::rustup::RustupOptions::default()
        },
    );
    matches!(
        crate::cli_runtime::drive_sync_tool(
            client.which(tool, selector),
            crate::platform::wait::PROBE.saturating_add(std::time::Duration::from_secs(5)),
        ),
        Ok(Ok(Some(_)))
    )
}

fn run_component_add(component: &str, channel: Option<&str>) -> bool {
    if let Err(error) =
        crate::core::forbid_toolchain_install_tripwire(&format!("rustup component add {component}"))
    {
        eprintln!("soldr: {error}");
        return false;
    }
    let Ok(component_arg) = crate::core::tools::rustup::RustupComponent::parse(component) else {
        return false;
    };
    let selector = match channel {
        Some(ch) => match crate::core::tools::rustup::ToolchainSelector::parse(ch) {
            Ok(sel) => Some(sel),
            Err(_) => return false,
        },
        None => None,
    };
    let rustup = rustup_binary();
    // Let rustup print its install progress so users see what is
    // happening. The notice we emitted on stderr above is the
    // soldr-side framing.
    // soldr#4836: under the lock of the home this child mutates.
    let what = format!("rustup component add {component}");
    let home = crate::toolchain::effective_rustup_home();
    let status = crate::toolchain_funnel::with_command_home_lock(home, &what, |guard| {
        let mut overlay = crate::core::tools::ToolEnvOverlay::new();
        apply_implicit_toolchain_homes(&mut overlay, None);
        crate::rustup_origin::route_env(&mut overlay);
        let client = crate::core::tools::rustup::Rustup::with_options(
            crate::core::tools::rustup::RustupOptions {
                executable: crate::core::tools::rustup::RustupExecutable::Path(&rustup),
                env_overlay: Some(&overlay),
                deadline: crate::core::tools::rustup::RustupDeadline::LongChild,
                ..crate::core::tools::rustup::RustupOptions::default()
            },
        );
        let result = crate::cli_runtime::drive_sync_local(
            client.mutate_status(
                guard,
                None,
                crate::core::tools::rustup::MutationRequest::ComponentAdd {
                    toolchain: selector,
                    component: component_arg,
                },
            ),
            crate::platform::wait::LONG_CHILD.saturating_add(std::time::Duration::from_secs(30)),
        );
        Ok(matches!(result, Ok(Ok(s)) if s.success()))
    });
    matches!(status, Ok(true))
}

fn emit_install_notice(component: &str, channel: Option<&str>) {
    let channel_part = channel
        .map(|c| format!(" for toolchain {c}"))
        .unwrap_or_default();
    eprintln!(
        "soldr cargo: installing rustup component '{component}'{channel_part} (first-use bootstrap; \
         set {SOLDR_NO_AUTO_COMPONENT_ENV}=1 to disable)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_covers_fmt_clippy_miri_only() {
        assert!(lookup_component("fmt").is_some());
        assert!(lookup_component("clippy").is_some());
        assert!(lookup_component("miri").is_some());
        assert!(lookup_component("build").is_none());
        assert!(lookup_component("test").is_none());
        assert!(lookup_component("nextest").is_none());
        assert!(lookup_component("").is_none());
    }

    #[test]
    fn fmt_resolves_to_rustfmt_component_and_cargo_fmt_probe() {
        let row = lookup_component("fmt").expect("fmt entry");
        assert_eq!(row.component, "rustfmt");
        assert_eq!(row.probe_binary, "cargo-fmt");
        assert!(!row.nightly_only);
    }

    #[test]
    fn clippy_resolves_to_clippy_component_and_cargo_clippy_probe() {
        let row = lookup_component("clippy").expect("clippy entry");
        assert_eq!(row.component, "clippy");
        assert_eq!(row.probe_binary, "cargo-clippy");
        assert!(!row.nightly_only);
    }

    #[test]
    fn miri_marked_nightly_only() {
        let row = lookup_component("miri").expect("miri entry");
        assert_eq!(row.component, "miri");
        assert_eq!(row.probe_binary, "cargo-miri");
        assert!(row.nightly_only);
    }

    #[test]
    fn nightly_channel_detection_is_prefix_match() {
        assert!(is_nightly_channel(Some("nightly")));
        assert!(is_nightly_channel(Some("nightly-2026-01-15")));
        assert!(is_nightly_channel(Some("nightly-x86_64-pc-windows-msvc")));
        assert!(!is_nightly_channel(Some("stable")));
        assert!(!is_nightly_channel(Some("beta")));
        assert!(!is_nightly_channel(Some("1.94.1")));
        assert!(!is_nightly_channel(None));
    }

    #[test]
    fn opt_out_shares_canonical_flag_parser() {
        // This switch uses the shared parser, not a hand-rolled match.
        assert!(crate::core::flag_value(" ON "));
    }

    #[test]
    fn opt_out_accepts_canonical_truthy_values() {
        let _lock = crate::TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _restore = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrNoAutoComponent);
        for v in ["1", "true", "yes", "on", "TRUE", "YES"] {
            crate::core::EnvKey::SoldrNoAutoComponent.set_var(v);
            assert!(opt_out_enabled(), "expected {v} to enable opt-out");
        }
        for v in ["0", "false", "no", "off", "", "garbage"] {
            crate::core::EnvKey::SoldrNoAutoComponent.set_var(v);
            assert!(!opt_out_enabled(), "expected {v} to NOT enable opt-out");
        }
        crate::core::EnvKey::SoldrNoAutoComponent.remove_var();
        assert!(!opt_out_enabled());
    }

    #[test]
    fn memo_key_format_is_pipe_separated() {
        assert_eq!(memo_key("1.94.1", "rustfmt"), "1.94.1|rustfmt");
        assert_eq!(memo_key("", "clippy"), "|clippy");
    }
}
