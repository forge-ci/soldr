//! The shell wrapper soldr puts in the Unix `dylint-driver` slot.

use std::path::Path;

use crate::core::NormalizedPath;

use super::dylint_driver_version::DylintDriverRoot;
use super::toolchain_packaged::{dated_nightly_prefix, install_driver_file_atomically};
use super::*;

/// The shell that runs the driver wrapper: `bash` where there is one.
///
/// Cargo passes `CARGO_BIN_EXE_<name>` to integration tests, and `<name>` may
/// contain a hyphen. `dash`, the usual `/bin/sh` on Debian and Ubuntu, drops
/// such names from the environment of the programs it starts, so the compiler
/// behind the wrapper rejects `env!("CARGO_BIN_EXE_my-bin")`. `bash` keeps them.
fn wrapper_interpreter(exists: impl Fn(&Path) -> bool) -> &'static str {
    ["/bin/bash", "/usr/bin/bash"]
        .into_iter()
        .find(|shell| exists(Path::new(shell)))
        .unwrap_or("/bin/sh")
}

/// Rewrite the wrappers an earlier soldr staged in its own `driver_root`, so a
/// long-lived runner does not keep one that this soldr would write differently.
pub fn refresh_dylint_driver_wrappers(
    driver_root: &DylintDriverRoot,
    channel: &str,
) -> Result<(), SoldrError> {
    if driver_root.version().is_none() {
        return Ok(()); // The caller's directory: soldr never writes there.
    }
    let Some(dated_channel) = dated_nightly_prefix(channel) else {
        return Ok(());
    };
    let qualified_channel = format!("{dated_channel}-{}", TargetTriple::host()?.triple());
    let script = driver_loader_wrapper_script(&qualified_channel);
    for directory in [dated_channel, qualified_channel.as_str()] {
        let driver_dir = NormalizedPath::new(driver_root.path()).join(directory);
        let wrapper = driver_dir.join("dylint-driver");
        // Only Unix layouts have the real binary beside a wrapper.
        if !driver_dir.join("dylint-driver-real").as_path().is_file()
            || std::fs::read(&wrapper).is_ok_and(|current| current == script.as_bytes())
        {
            continue;
        }
        install_driver_file_atomically(
            wrapper.as_path(),
            driver_dir.as_path(),
            wrapper.as_path(),
            |_, tmp| std::fs::write(tmp, &script),
        )?;
    }
    Ok(())
}

/// The Unix `dylint-driver` slot: export the toolchain's shared-library
/// directory for the loader, then exec the real catalogued binary.
///
/// The toolchain directory is derived from `RUSTUP_HOME` (or its default)
/// at *run* time, so one staged driver works across hosts whose rustup
/// layouts differ from the catalogue builder's. A missing directory adds
/// nothing and lets the exec proceed — an rpath-compatible layout still
/// works, and an incompatible one fails with the loader's own message.
///
/// `soldr-cli` writes the same wrapper for a locally built driver.
pub fn driver_loader_wrapper_script(qualified_channel: &str) -> String {
    let interpreter = wrapper_interpreter(Path::is_file);
    format!(
        r#"#!{interpreter}
# soldr: loader-env wrapper for the Dylint driver (soldr#2634).
dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
lib="${{RUSTUP_HOME:-$HOME/.rustup}}/toolchains/{qualified_channel}/lib"
if [ -d "$lib" ]; then
  if [ "$(uname)" = "Darwin" ]; then
    DYLD_FALLBACK_LIBRARY_PATH="$lib${{DYLD_FALLBACK_LIBRARY_PATH:+:$DYLD_FALLBACK_LIBRARY_PATH}}"
    export DYLD_FALLBACK_LIBRARY_PATH
  else
    # Nix keeps runtime closure libraries (such as libz) in a separate
    # variable; retain it after rustc's libs, ahead of the caller's entries.
    if [ -n "${{NIX_LD_LIBRARY_PATH:-}}" ]; then
      LD_LIBRARY_PATH="$lib:$NIX_LD_LIBRARY_PATH${{LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}}"
    else
      LD_LIBRARY_PATH="$lib${{LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}}"
    fi
    export LD_LIBRARY_PATH
  fi
fi
exec "$dir/dylint-driver-real" "$@"
"#
    )
}

#[cfg(test)]
mod tests {
    use super::super::dylint_driver_version::DylintDriverVersion;
    use super::super::toolchain_packaged::install_extensionless_driver;
    use super::*;

    /// `dash` drops `CARGO_BIN_EXE_my-bin` on the way to the compiler.
    #[test]
    fn wrapper_runs_under_bash_where_there_is_one() {
        assert_eq!(wrapper_interpreter(|_| true), "/bin/bash");
        assert_eq!(
            wrapper_interpreter(|shell| shell == Path::new("/usr/bin/bash")),
            "/usr/bin/bash"
        );
        assert_eq!(wrapper_interpreter(|_| false), "/bin/sh");
    }

    /// Runs the staged wrapper itself: with `dash` as `/bin/sh`, as on Debian
    /// and Ubuntu runners, a `#!/bin/sh` wrapper fails this.
    #[test]
    fn staged_wrapper_passes_hyphenated_environment_names_on() {
        if !Path::new("/bin/bash").is_file() {
            return;
        }
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let source = temp.path().join("payload");
        std::fs::write(&source, "#!/bin/bash\nexec env\n").expect("payload");
        let channel = "nightly-2026-11-13";
        let wrapper = install_extensionless_driver(&source, temp.path(), channel, channel)
            .expect("stage driver");
        let output = std::process::Command::new("/usr/bin/env")
            .arg("CARGO_BIN_EXE_my-bin=kept")
            .arg(wrapper)
            .output()
            .expect("run the wrapper");
        let environment = String::from_utf8_lossy(&output.stdout);
        assert!(
            environment.contains("CARGO_BIN_EXE_my-bin=kept"),
            "{environment}"
        );
    }

    #[test]
    fn refresh_replaces_a_stale_wrapper_only_in_soldrs_own_root() {
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            return;
        }
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let version = DylintDriverVersion::parse("6.8.0").expect("version");
        let owned = DylintDriverRoot::soldr_owned(temp.path(), version);
        let caller = DylintDriverRoot::caller_override(temp.path().join("caller"));
        let channel = "nightly-2026-11-13";
        for root in [&owned, &caller] {
            let dir = root.toolchain_dir(channel);
            std::fs::create_dir_all(&dir).expect("driver dir");
            std::fs::write(dir.join("dylint-driver"), "#!/bin/sh\nold\n").expect("wrapper");
            std::fs::write(dir.join("dylint-driver-real"), "payload").expect("payload");
            refresh_dylint_driver_wrappers(root, channel).expect("refresh");
        }
        let wrapper = |root: &DylintDriverRoot| {
            std::fs::read_to_string(root.toolchain_dir(channel).join("dylint-driver"))
                .expect("wrapper")
        };
        let qualified = format!("{channel}-{}", TargetTriple::host().expect("host").triple());
        assert_eq!(wrapper(&owned), driver_loader_wrapper_script(&qualified));
        assert_eq!(wrapper(&caller), "#!/bin/sh\nold\n");
        assert!(
            !owned.toolchain_dir(&qualified).exists(),
            "nothing to refresh"
        );
    }
}
