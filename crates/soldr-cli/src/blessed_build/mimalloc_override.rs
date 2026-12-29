//! Target-scoped Cargo build-script override for managed mimalloc.
//!
//! `libmimalloc-sys` declares `links = "mimalloc"` but exposes no
//! target-scoped env hook, so unlike its `PKG_CONFIG_PATH_<triple>`
//! siblings it cannot be *offered* a sysroot — the only lever is
//! Cargo's build-script override, which skips `build.rs` entirely and
//! supplies the link metadata directly.
//!
//! That makes this injection unusual: a pkg-config path is advice a
//! build script may ignore, whereas an override replaces the build
//! script outright. It is therefore also the only injection here that
//! can substitute the *wrong* library, which is what soldr#2142 is —
//! see [`super::links_provider`] for why `links` is not a safe lookup
//! key on its own.

use super::{links_provider, toml_string, BlessedPrep};
use crate::core::{SoldrPaths, TargetSpec};

/// The crate soldr's prebuilt mimalloc was cut to match.
const MIMALLOC_SYS_CRATE: &str = "libmimalloc-sys";

pub(super) async fn inject(
    paths: &SoldrPaths,
    target: &TargetSpec,
    prep: &mut BlessedPrep,
    feature_args: &[String],
) {
    if !override_applies(target, feature_args) {
        return;
    }
    match crate::fetch::mimalloc_sysroot::ensure_mimalloc_sysroot(paths, target.as_str()).await {
        Ok(sysroot) => add_build_script_override(prep, target, &sysroot),
        Err(error) => super::log_sys_unavailable("mimalloc", target, &error),
    }
}

/// Whether substituting the managed upstream mimalloc is sound for the
/// graph being built.
///
/// Sound only when `libmimalloc-sys` is the sole package claiming
/// `links = "mimalloc"`. A fork such as `mimalloc-pprof` vendors a
/// patched mimalloc and exports a superset of its API, so serving it
/// upstream's binary drops every symbol the fork added and the link
/// fails. When the graph cannot be resolved we skip rather than guess:
/// the crate's own vendored compile still produces a working build,
/// which a mis-substitution does not.
fn override_applies(target: &TargetSpec, feature_args: &[String]) -> bool {
    let workspace_root = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let provider = links_provider::resolve(&workspace_root, "mimalloc", Some(target), feature_args);
    match provider {
        links_provider::LinksProbeResult::Resolved(Some(name))
            if name.as_str() == MIMALLOC_SYS_CRATE =>
        {
            true
        }
        // Nothing claims the name — the override would be inert, and
        // skipping saves materializing the sysroot too.
        links_provider::LinksProbeResult::Resolved(None) => false,
        links_provider::LinksProbeResult::Resolved(Some(name)) => {
            if !crate::core::quiet::diagnostics_suppressed() {
                eprintln!(
                    "soldr build: not substituting the managed mimalloc for {target}: \
                     `links = \"mimalloc\"` is provided by `{name}`, not `{MIMALLOC_SYS_CRATE}`"
                );
                eprintln!(
                    "soldr build: `{name}` will build its own vendored copy, which is what a \
                     mimalloc fork needs (soldr#2142)"
                );
            }
            false
        }
        links_provider::LinksProbeResult::Ambiguous(names) => {
            if !crate::core::quiet::diagnostics_suppressed() {
                eprintln!(
                    "soldr build: not substituting the managed mimalloc for {target}: \
                     multiple packages claim `links = \"mimalloc\"` ({})",
                    names.join(", ")
                );
            }
            false
        }
        links_provider::LinksProbeResult::Failed(reason) => {
            if !crate::core::quiet::diagnostics_suppressed() {
                eprintln!(
                    "soldr build: not substituting the managed mimalloc for {target}: \
                     could not determine which crate provides `links = \"mimalloc\"` ({reason})"
                );
            }
            false
        }
    }
}

fn add_build_script_override(
    prep: &mut BlessedPrep,
    target: &TargetSpec,
    sysroot: &std::path::Path,
) {
    let table = format!("target.{target}.mimalloc");
    let lib_dir = sysroot.join("lib");
    let include_dir = sysroot.join("include");
    prep.cargo_args.extend([
        "--config".to_string(),
        format!("{table}.rustc-link-lib=[\"static=mimalloc\"]"),
        "--config".to_string(),
        format!(
            "{table}.rustc-link-search=[{}]",
            toml_string(&format!("native={}", lib_dir.to_string_lossy()))
        ),
        "--config".to_string(),
        format!(
            "{table}.metadata_include_dir={}",
            toml_string(&include_dir.to_string_lossy())
        ),
    ]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_script_override_uses_target_config() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        let sysroot = tmp.path().join("mimalloc sysroot");
        let mut prep = BlessedPrep::default();

        let target = TargetSpec::Known(crate::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU);
        add_build_script_override(&mut prep, &target, &sysroot);

        assert_eq!(prep.cargo_args.len(), 6);
        assert_eq!(prep.cargo_args[0], "--config");
        assert_eq!(
            prep.cargo_args[1],
            "target.x86_64-unknown-linux-gnu.mimalloc.rustc-link-lib=[\"static=mimalloc\"]"
        );
        assert_eq!(prep.cargo_args[2], "--config");
        assert!(prep.cargo_args[3]
            .starts_with("target.x86_64-unknown-linux-gnu.mimalloc.rustc-link-search=[\"native="));
        assert!(prep.cargo_args[3].contains("mimalloc sysroot"));
        assert_eq!(prep.cargo_args[4], "--config");
        assert!(prep.cargo_args[5]
            .starts_with("target.x86_64-unknown-linux-gnu.mimalloc.metadata_include_dir=\""));
    }
}
