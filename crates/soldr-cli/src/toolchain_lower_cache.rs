//! Reuse complete, Rustup-registered lower images for fresh scoped homes.

use crate::core::{scope, RustToolchainManifest, SoldrError, SoldrPaths};
use crate::fetch::extract_cache::{self, rustup::RustupImage};
use crate::toolchain::effective_rustup_home;
use std::path::Path;

const PUBLIC_DIST: &str = "https://static.rust-lang.org";

pub(crate) fn prepare(
    channel: &str,
    manifest: &RustToolchainManifest,
) -> Result<Option<i32>, SoldrError> {
    if scope::current_scope().is_none()
        || scope::toolchain_lower().is_some()
        || !pinned_release(channel)
    {
        return Ok(None);
    }
    let paths = SoldrPaths::new()?;
    let (Some(home), Some(root), Some(origin)) = (
        effective_rustup_home(),
        extract_cache::root(paths.unscoped_root().join("proxy/trees")),
        public_dist_origin(),
    ) else {
        return Ok(None);
    };
    if home != paths.managed_rustup_home() {
        return Ok(None);
    }
    let host = crate::fetch::rustup_init::rustup_init_host_triple()?;
    let name = format!("{channel}-{host}");
    if home.join("toolchains").join(&name).exists() || home.join("settings.toml").exists() {
        // Existing installs and Rustup settings retain the ordinary update path.
        return Ok(None);
    }
    crate::core::forbid_toolchain_install_tripwire(&format!("rustup toolchain install {channel}"))?;
    // Hold the home lock across lower-cache image installation and re-check
    // readiness inside so concurrent `prepare` callers never race on
    // `<home>/toolchains/<name>` (soldr#4836 / soldr#4892).
    crate::toolchain_funnel::with_home_lock_at(
        &home,
        &format!("prepare lower toolchain image {channel}"),
        |_guard| {
            if home.join("toolchains").join(&name).exists() || home.join("settings.toml").exists() {
                return Ok(None);
            }
            let channel = channel.to_owned();
            let profile = manifest.profile.clone().unwrap_or_else(|| "minimal".into());
            let mut components = manifest.components.clone().unwrap_or_default();
            let mut targets = manifest.targets.clone().unwrap_or_default();
            components.sort_unstable();
            components.dedup();
            targets.sort_unstable();
            targets.dedup();
            let shared_root = extract_cache::read_through_root();
            let home = home.clone();
            crate::toolchain_prepare::block_on_thread(async move {
                let image = match RustupImage::resolve(
                    &origin,
                    &channel,
                    &host,
                    &profile,
                    &components,
                    &targets,
                )
                .await
                {
                    Ok(image) => image,
                    Err(error) => {
                        eprintln!("soldr: Rustup image lookup unavailable: {error}");
                        return Ok(None);
                    }
                };
                if let Some(shared_root) = shared_root {
                    return image.install_from_shared(&shared_root, &home, &name);
                }
                image.install(&root, &home, &name, |private_home| {
                    install_image(private_home, &channel, &profile, &components, &targets)
                })
            })
        },
    )
}

fn pinned_release(channel: &str) -> bool {
    crate::core::ToolchainChannel::parse(channel).is_ok_and(|parsed| parsed.is_bare_pinned_semver())
}

fn public_dist_origin() -> Option<String> {
    let origin = crate::core::toolchain_homes::ToolchainEnv::from_process()
        .dist_server
        .and_then(|value| value.into_string().ok())
        .unwrap_or_else(|| PUBLIC_DIST.into());
    let origin = origin.trim_end_matches('/');
    if origin == PUBLIC_DIST {
        return Some(origin.to_owned());
    }
    // Opt into the same public distribution mirror as other Soldr downloads.
    let mirror = crate::core::EnvKey::SoldrDownloadMirror.var().ok()?;
    let mirror = mirror.trim_end_matches('/');
    if !mirror.starts_with("http://") && !mirror.starts_with("https://")
        || mirror.contains(['@', '?', '#'])
    {
        return None;
    }
    (origin == mirror || origin.strip_suffix("/rustup") == Some(mirror)).then(|| origin.to_owned())
}

fn install_image(
    home: &Path,
    channel: &str,
    profile: &str,
    components: &[String],
    targets: &[String],
) -> Result<i32, SoldrError> {
    let rustup = crate::rustup_binary();
    let selector = crate::core::tools::rustup::ToolchainSelector::parse(channel).map_err(|e| {
        SoldrError::InvalidConfiguration {
            message: format!("invalid toolchain channel `{channel}`: {e}"),
        }
    })?;
    let rustup_profile =
        crate::core::tools::rustup::RustupProfile::parse(Some(profile)).map_err(|e| {
            SoldrError::InvalidConfiguration {
                message: format!("invalid rustup profile `{profile}`: {e}"),
            }
        })?;
    let overlay = crate::binaries::implicit_toolchain_home_env();
    let context = format!("rustup toolchain install {channel}");
    let watchdog_cfg = crate::core::InstallerWatchdogConfig::from_env(
        crate::toolchain::TOOLCHAIN_COMMAND_TIMEOUT_ENV_VAR,
    );
    let bound = watchdog_cfg
        .safety_timeout
        .saturating_add(std::time::Duration::from_secs(30));
    let stream_cfg = crate::core::tools::async_transport::StreamWatchdogConfig::forward(
        &context,
        "toolchain-prepare",
        watchdog_cfg,
    );
    let client = crate::core::tools::rustup::Rustup::with_options(
        crate::core::tools::rustup::RustupOptions {
            executable: crate::core::tools::rustup::RustupExecutable::Path(&rustup),
            env_overlay: Some(&overlay),
            deadline: crate::core::tools::rustup::RustupDeadline::LongChild,
            ..crate::core::tools::rustup::RustupOptions::default()
        },
    );
    crate::exit_guard::mark_spoke();
    let status = crate::cli_runtime::drive_sync_tool(
        client.isolated_install_watched(
            home,
            crate::core::tools::rustup::MutationRequest::ToolchainInstall {
                channel: selector,
                profile: rustup_profile,
                components,
                targets,
                no_self_update: true,
            },
            &stream_cfg,
        ),
        bound,
    )
    .map_err(|err| crate::cli_runtime::wait_err(&context, err))?
    .map_err(|err| crate::cli_runtime::rustup_err(&context, err))?
    .status;
    Ok(status.code().unwrap_or(1))
}
