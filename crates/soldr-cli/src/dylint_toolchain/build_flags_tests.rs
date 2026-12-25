//! Which compiler flags Dylint may add, and which Cargo must never see.

use super::*;
use crate::dylint_toolchain::DylintToolchainPlan;

fn sample_plan() -> DylintToolchainPlan {
    DylintToolchainPlan::identity(
        "nightly-2026-01-18".to_string(),
        "1.94.0-nightly".to_string(),
        "0123456789abcdef0123456789abcdef01234567".to_string(),
    )
}

#[test]
fn dylint_build_env_overrides_only_an_explicit_frontend_width() {
    let plan = sample_plan();
    let mut command = std::process::Command::new("unused");
    command
        .env_remove_key(EnvKey::CargoEncodedRustflags)
        .env_key(EnvKey::Rustflags, "-D warnings -Zthreads=8")
        .env_key(EnvKey::CargoProfileReleaseRustflags, "--cfg library_flag")
        .env_key(EnvKey::ZccacheFrontendJobs, "8");

    plan.apply_to_command(&mut command);
    plan.apply_to_command(&mut command);

    assert_eq!(
        crate::toolchain_dir_name::effective_command_env(&command, EnvKey::Rustflags),
        Some("-D warnings -Zthreads=8 -Zthreads=1".into()),
    );
    assert_eq!(
        crate::toolchain_dir_name::effective_command_env(
            &command,
            EnvKey::CargoProfileReleaseRustflags,
        ),
        Some("--cfg library_flag".into()),
    );
    assert_eq!(
        crate::toolchain_dir_name::effective_command_env(&command, EnvKey::ZccacheFrontendJobs),
        Some("1".into()),
    );
}

/// Cargo hashes these flags into each dependency's `-C metadata`. Any value
/// Clippy does not also get makes Dylint rebuild the whole dependency graph.
#[test]
fn dylint_build_env_leaves_cargo_visible_flags_as_clippy_sees_them() {
    let flag_keys = [
        EnvKey::Rustflags,
        EnvKey::CargoProfileDevRustflags,
        EnvKey::CargoProfileReleaseRustflags,
    ];
    let mut command = std::process::Command::new("unused");
    command.env_remove_key(EnvKey::CargoEncodedRustflags);
    for key in flag_keys {
        command.env_key(key, "-D warnings");
    }
    sample_plan().apply_to_command(&mut command);
    for key in flag_keys {
        assert_eq!(
            crate::toolchain_dir_name::effective_command_env(&command, key),
            Some("-D warnings".into()),
        );
    }
    assert!(!command
        .get_envs()
        .any(|(name, _)| name == EnvKey::CargoUnstableProfileRustflags.name()));

    let mut encoded = std::process::Command::new("unused");
    encoded.env_key(EnvKey::CargoEncodedRustflags, "-D\x1fwarnings");
    sample_plan().apply_to_command(&mut encoded);
    assert_eq!(
        crate::toolchain_dir_name::effective_command_env(&encoded, EnvKey::CargoEncodedRustflags),
        Some("-D\x1fwarnings".into()),
    );
    // The serial pin itself still reaches the daemon.
    for built in [&command, &encoded] {
        assert_eq!(
            crate::toolchain_dir_name::effective_command_env(built, EnvKey::ZccacheFrontendJobs),
            Some("1".into()),
        );
    }
}

#[test]
fn dylint_build_env_appends_to_encoded_flags_when_present() {
    let mut command = std::process::Command::new("unused");
    command.env_key(
        EnvKey::CargoEncodedRustflags,
        "-D\x1fwarnings\x1f-Zthreads=8",
    );
    sample_plan().apply_to_command(&mut command);
    assert_eq!(
        crate::toolchain_dir_name::effective_command_env(&command, EnvKey::CargoEncodedRustflags,),
        Some("-D\x1fwarnings\x1f-Zthreads=8\x1f-Zthreads=1".into()),
    );
}

#[test]
fn source_driver_build_env_preserves_caller_flags_and_adds_serial_frontend() {
    let mut command = std::process::Command::new("unused");
    command
        .env_remove_key(EnvKey::CargoEncodedRustflags)
        .env_key(EnvKey::Rustflags, "-C debuginfo=1 -Zthreads=8");
    apply_driver_build_rustflags(&mut command, Some(Path::new("nightly/lib")));
    assert_eq!(
        crate::toolchain_dir_name::effective_command_env(&command, EnvKey::Rustflags),
        Some("-C debuginfo=1 -Zthreads=8 -C link-args=-Wl,-rpath,nightly/lib -Zthreads=1".into()),
    );
}
