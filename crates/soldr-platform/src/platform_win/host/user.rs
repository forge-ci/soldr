//! Windows user identity and elevation.

use std::path::Path;

use crate::platform::ops::host::{HostOpsClient, WindowsRegistryProbe, WindowsUacRelaunchSpec};
use crate::platform::ops::{CommandRunner as _, EnvVarName, SystemRunner};

/// The current user id. Windows has no uid concept in the paths the
/// callers build; the caller only consults this on the Unix branch.
pub fn uid() -> u32 {
    0
}

/// Windows cannot verify ownership using a Unix UID.
pub fn is_owned_by_current_uid(_metadata: &std::fs::Metadata) -> bool {
    false
}

/// True when the current process holds an administrator token.
///
/// Probes a registry read of `HKLM\SECURITY` — only admin processes can
/// open this key, so a read failure means non-admin.
pub fn is_elevated() -> bool {
    let plan =
        HostOpsClient::new().plan_windows_registry(WindowsRegistryProbe::SecurityHiveElevation);
    SystemRunner::new()
        .execute(&plan)
        .map(|output| output.success())
        .unwrap_or(false)
}

/// Relaunch the current binary elevated via UAC, blocking until the
/// elevated child exits. Returns the child's exit code or an error
/// explaining why elevation wasn't possible.
///
/// `helper_output_env` is the env var the parent injects so the helper
/// writes its JSON status somewhere the parent can read.
pub fn relaunch_elevated(
    powershell: &Path,
    args: &[String],
    helper_output_path: &Path,
    helper_output_env: &str,
) -> Result<i32, String> {
    let current =
        std::env::current_exe().map_err(|e| format!("failed to resolve current binary: {e}"))?;
    let env_name = EnvVarName::parse(helper_output_env)
        .map_err(|e| format!("invalid helper output env name: {e}"))?;
    let spec = WindowsUacRelaunchSpec {
        powershell: powershell.to_path_buf(),
        executable: current,
        args: args.to_vec(),
        helper_output_path: helper_output_path.to_path_buf(),
        helper_output_env: env_name,
        deadline: crate::platform::wait::LONG_CHILD,
    };
    let plan = HostOpsClient::new().plan_windows_uac_relaunch(&spec);
    let output = SystemRunner::new()
        .execute(&plan)
        .map_err(|e| format!("failed to relaunch elevated: {e}"))?;
    Ok(output.exit_code.unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use crate::platform::ops::shell::{powershell_arg_array_literal, powershell_single_quote};

    #[test]
    fn ps_quote_doubles_single_quotes() {
        assert_eq!(powershell_single_quote("a'b"), "'a''b'");
    }

    #[test]
    fn build_powershell_arg_list_emits_array_literal() {
        assert_eq!(
            powershell_arg_array_literal(&["a".to_string(), "b c".to_string()]),
            "@('a','b c')"
        );
        assert_eq!(powershell_arg_array_literal(&[]), "@(' ')");
    }
}
