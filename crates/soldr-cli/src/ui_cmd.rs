//! The UI is a library inside the single soldr executable.
use crate::core::SoldrError;
use std::path::PathBuf;

#[derive(clap::Args, Debug)]
pub(crate) struct UiArgs {
    #[arg(long)]
    pub window: bool,
    /// Render panel and dashboard without running live Soldr commands.
    #[arg(long, requires = "fixture")]
    pub screenshot: Option<PathBuf>,
    #[arg(long)]
    pub fixture: Option<PathBuf>,
    #[arg(long)]
    pub hotkey: Option<String>,
    /// Manual large-text fallback for system preferences.
    #[arg(long, default_value_t = 1.0)]
    pub text_scale: f32,
    #[arg(long, default_value = "overview", value_parser = ["overview", "builds", "nodes", "diagnostics"])]
    pub tab: String,
}

/// Identify the built-in before global delegation or broker startup.
pub(crate) fn is_invocation(raw_args: &[String]) -> bool {
    crate::broker_spawn::first_command_positional(raw_args).is_some_and(|arg| arg == "ui")
}

/// The DLLs `build.rs` made this binary load on first use (soldr#5308); empty
/// except on Windows MSVC.
#[cfg(feature = "ui")]
fn delayed_dlls() -> Vec<&'static str> {
    env!("UI_DELAYED_DLLS")
        .split(',')
        .filter(|name| !name.is_empty())
        .collect()
}

#[cfg(feature = "ui")]
fn missing_dlls_message(missing: &[&str]) -> String {
    format!(
        "soldr ui: this Windows installation lacks {}, which the desktop UI needs \
         (reduced images such as Server Core leave them out); every other soldr command works",
        missing.join(", ")
    )
}

#[cfg(feature = "ui")]
pub(crate) fn run(args: UiArgs) -> Result<i32, SoldrError> {
    let missing = crate::platform::host::facts::missing_system_libraries(&delayed_dlls());
    if !missing.is_empty() {
        eprintln!("{}", missing_dlls_message(&missing));
        crate::exit_guard::mark_spoke();
        return Ok(2);
    }
    // Materialize an argv[0] alias for future tray/autostart consumers. It is
    // the same executable image, never an independently built GUI binary.
    let executable = if args.fixture.is_none() {
        let paths = crate::core::SoldrPaths::new()?;
        crate::binaries::ui_shim_binary(&paths)?;
        Some(crate::binaries::ui_cli_binary(&paths)?)
    } else {
        None
    };
    let options = soldr_ui::Options {
        executable,
        window: args.window,
        screenshot: args.screenshot,
        fixture: args.fixture,
        hotkey: args.hotkey,
        text_scale: args.text_scale,
        tab: args.tab,
    };
    // This handler stays on the main thread, which native event loops require.
    // Background work shares soldr's process-lifetime runtime (no nested runtime).
    soldr_ui::run(options, &kernal_api::rt::tokio::runtime::Handle::current())
        .map(|()| 0)
        .map_err(|error| SoldrError::Other(format!("soldr ui: {error}")))
}

#[cfg(not(feature = "ui"))]
pub(crate) fn run(_args: UiArgs) -> Result<i32, SoldrError> {
    eprintln!("soldr ui: this soldr build has no UI (built without the ui feature)");
    crate::exit_guard::mark_spoke();
    Ok(2)
}

#[cfg(all(test, not(feature = "ui")))]
mod tests {
    #[test]
    fn a_build_without_ui_returns_exit_two() {
        use clap::Parser;
        let cli = crate::cli_args::Cli::try_parse_from(["soldr", "ui"]).unwrap();
        let crate::cli_args::Commands::Ui(args) = cli.command else {
            panic!("UI command")
        };
        assert_eq!(super::run(args).unwrap(), 2);
    }
}

#[cfg(all(test, feature = "ui"))]
mod delayed_dll_tests {
    use crate::platform::host::facts;

    #[test]
    fn only_windows_delay_loads() {
        let delayed = super::delayed_dlls();
        if facts::os() != facts::HostOs::Windows {
            assert_eq!(delayed, [""; 0]);
        }
        assert!(delayed.iter().all(|name| name.ends_with(".dll")));
    }

    #[test]
    fn the_refusal_names_every_missing_dll() {
        let message = super::missing_dlls_message(&["opengl32.dll", "dxgi.dll"]);
        assert!(
            message.contains("lacks opengl32.dll, dxgi.dll,"),
            "{message}"
        );
    }
}

#[cfg(test)]
mod startup_tests {
    #[test]
    fn ui_is_a_broker_free_local_command_even_with_global_flags() {
        for args in [
            vec![
                "soldr",
                "ui",
                "--fixture",
                "state.json",
                "--screenshot",
                "out.png",
            ],
            vec!["soldr", "--debug", "ui", "--window"],
            vec!["soldr", "--jobs", "2", "ui"],
        ] {
            let args: Vec<_> = args.into_iter().map(str::to_string).collect();
            assert!(super::is_invocation(&args));
            assert!(!crate::broker_spawn::front_door_command_shape(&args));
        }
        let args = ["soldr", "cargo", "run", "--", "ui"].map(str::to_string);
        assert!(!super::is_invocation(&args));
    }

    #[test]
    fn soldr_ui_argv0_preserves_ui_arguments() {
        for argv0 in ["/opt/soldr/soldr-ui", "soldr-ui.exe"] {
            assert!(crate::multicall::is_shim_identity(argv0));
            assert_eq!(
                crate::multicall::maybe_dispatch(&[argv0.into(), "--window".into()]),
                Some(crate::multicall::MulticallDispatch::SoldrArgs(vec![
                    "ui".into(),
                    "--window".into(),
                ]))
            );
        }
    }
}
