//! Test-only filesystem fixture adapter (Windows directory junction via
//! `soldr_platform::ops::shell::ShellClient`, Unix directory symlink via
//! `soldr_platform::fs::links`).
//!
//! Routes the Windows `mklink /J` builtin strictly through `soldr-platform`'s
//! audited explicit shell passthrough owner (`ops::shell`, soldr#5520,
//! soldr#5521) with metacharacter validation instead of constructing a raw or
//! direct `cmd` process in `soldr-cache` (soldr#5519).

use std::path::Path;

use crate::cache_lib::tools::SafePath;
use crate::platform::ops::shell::{ShellClient, ShellCommand, ShellDialect};
use crate::platform::ops::{CommandRunner as _, InvocationPlan, SystemRunner};

const CMD_DISALLOWED_CHARS: &[char] = &['"', '\r', '\n', '\0', '&', '|', '<', '>', '^', '%'];

fn render_windows_junction_plan(
    link: &SafePath,
    target: &SafePath,
) -> Result<InvocationPlan, String> {
    let link_str = validate_cmd_path_arg("link", link)?;
    let target_str = validate_cmd_path_arg("target", target)?;
    let script = format!("mklink /J \"{link_str}\" \"{target_str}\"");
    let command = ShellCommand::new(
        ShellDialect::CmdExe,
        script,
        ShellClient::<SystemRunner>::default_probe_deadline(),
    )
    .map_err(|err| err.to_string())?;
    Ok(ShellClient::new().plan_passthrough(&command))
}

fn validate_cmd_path_arg(field: &str, path: &SafePath) -> Result<String, String> {
    let raw = path
        .as_path()
        .to_str()
        .ok_or_else(|| format!("junction {field} path is not valid UTF-8"))?;
    if let Some(ch) = raw.chars().find(|ch| CMD_DISALLOWED_CHARS.contains(ch)) {
        return Err(format!(
            "junction {field} path contains disallowed cmd metacharacter {ch:?}"
        ));
    }
    Ok(raw.to_owned())
}

/// Create a directory link from `link` -> `target` for symlink/reparse safety
/// tests: a directory junction on Windows (requires no Developer Mode) and a
/// directory symlink on Unix.
pub(crate) fn create_test_dir_link(target: &Path, link: &Path) {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        let safe_link = SafePath::parse(link).expect("valid junction link path");
        let safe_target = SafePath::parse(target).expect("valid junction target path");
        let plan = render_windows_junction_plan(&safe_link, &safe_target)
            .expect("render windows junction shell plan");
        let out = SystemRunner::new()
            .execute(&plan)
            .expect("execute windows junction fixture");
        assert!(
            out.exit_code == Some(0),
            "create test junction failed (exit {:?}): {}",
            out.exit_code,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    } else {
        crate::platform::fs::links::create(&target.to_string_lossy(), link, true)
            .expect("create test directory symlink");
    }
}

#[test]
fn junction_plan_routes_through_platform_shell_and_rejects_metacharacters() {
    let link = SafePath::parse(r"C:\tmp\dir with spaces\linked").unwrap();
    let target = SafePath::parse(r"C:\tmp\dir with spaces\external").unwrap();
    let plan = render_windows_junction_plan(&link, &target).unwrap();
    assert_eq!(plan.program(), "cmd.exe");
    assert_eq!(
        plan.args(),
        &[
            std::ffi::OsString::from("/C"),
            std::ffi::OsString::from(
                r#"mklink /J "C:\tmp\dir with spaces\linked" "C:\tmp\dir with spaces\external""#
            ),
        ]
    );

    let injected = SafePath::parse(r"C:\tmp\bad&calc").unwrap();
    assert!(render_windows_junction_plan(&injected, &target).is_err());
}
