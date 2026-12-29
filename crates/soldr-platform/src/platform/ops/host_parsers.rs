//! Pure response decoders for typed host probes (`soldr#5520`, `soldr#5663`).

use super::host::{
    DevDriveState, DiskSpaceBytes, LddFlavor, WindowsDefenderStatus, WindowsOsVersion,
};
use super::CommandError;

/// Classify `ldd --version` stdout/stderr as musl, GNU libc, or unknown.
#[must_use]
pub fn parse_ldd_flavor(stdout: &[u8], stderr: &[u8]) -> LddFlavor {
    let mentions = |bytes: &[u8], needle: &str| {
        std::str::from_utf8(bytes)
            .ok()
            .is_some_and(|s| s.to_ascii_lowercase().contains(needle))
    };
    if mentions(stdout, "musl") || mentions(stderr, "musl") {
        LddFlavor::Musl
    } else if mentions(stdout, "glibc")
        || mentions(stdout, "gnu libc")
        || mentions(stderr, "glibc")
        || mentions(stderr, "gnu libc")
    {
        LddFlavor::Gnu
    } else {
        LddFlavor::Unknown
    }
}

/// Parse a positive integer from `sysctl -n` output.
pub fn parse_sysctl_positive_usize(raw: &str) -> Result<usize, CommandError> {
    let trimmed = raw.trim();
    let value = trimmed
        .parse::<usize>()
        .map_err(|err| CommandError::MalformedOutput {
            context: "macOS sysctl host probe",
            detail: format!("expected positive integer, got `{trimmed}`: {err}"),
        })?;
    if value == 0 {
        return Err(CommandError::MalformedOutput {
            context: "macOS sysctl host probe",
            detail: "sysctl reported 0".to_owned(),
        });
    }
    Ok(value)
}

/// Parse `reg query ... CurrentBuildNumber` output into a [`WindowsOsVersion`].
pub fn parse_windows_registry_os_version(stdout: &str) -> Result<WindowsOsVersion, CommandError> {
    let build: u32 = stdout
        .lines()
        .find_map(|line| {
            let mut tokens = line.split_whitespace();
            let first = tokens.next()?;
            if first.eq_ignore_ascii_case("CurrentBuildNumber") {
                tokens.last()?.parse().ok()
            } else {
                line.split_whitespace().last()?.parse().ok()
            }
        })
        .ok_or_else(|| CommandError::MalformedOutput {
            context: "Windows registry CurrentBuildNumber probe",
            detail: "could not locate numeric CurrentBuildNumber token".to_owned(),
        })?;
    Ok(WindowsOsVersion {
        major: 10,
        minor: 0,
        build,
    })
}

/// Parse PowerShell `ConvertTo-Json` OSVersion output into a [`WindowsOsVersion`].
pub fn parse_windows_powershell_version_json(
    stdout: &str,
) -> Result<WindowsOsVersion, CommandError> {
    #[derive(serde::Deserialize)]
    struct Version {
        #[serde(rename = "Major")]
        major: u32,
        #[serde(rename = "Minor")]
        minor: u32,
        #[serde(rename = "Build")]
        build: u32,
    }
    let parsed: Version =
        serde_json::from_str(stdout.trim()).map_err(|err| CommandError::MalformedOutput {
            context: "Windows PowerShell OS version probe",
            detail: format!("invalid PowerShell version JSON: {err}"),
        })?;
    Ok(WindowsOsVersion {
        major: parsed.major,
        minor: parsed.minor,
        build: parsed.build,
    })
}

/// Classify `fsutil devdrv query` output into [`DevDriveState`].
#[must_use]
pub fn parse_dev_drive_query(stdout: &str) -> DevDriveState {
    let lower = stdout.to_ascii_lowercase();
    if lower.contains("not a dev drive") {
        DevDriveState::NotDevDrive
    } else if lower.contains("untrusted") || lower.contains("not trusted") {
        DevDriveState::Untrusted
    } else if lower.contains("trusted") {
        DevDriveState::Trusted
    } else {
        DevDriveState::NotDevDrive
    }
}

/// Parse POSIX `df -Pk` output (1024-byte blocks) into [`DiskSpaceBytes`].
pub fn parse_df_pk_bytes(stdout: &str) -> Result<DiskSpaceBytes, CommandError> {
    let data_line = stdout
        .lines()
        .skip(1)
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or_else(|| CommandError::MalformedOutput {
            context: "disk free space probe",
            detail: "df output missing data row".to_owned(),
        })?;
    // Anchor on the `Capacity%` column (e.g. `40%`) so spaces in both the
    // filesystem name (left) and the mountpoint (right) parse unambiguously.
    let tokens: Vec<&str> = data_line.split_whitespace().collect();
    let pct_idx = tokens
        .iter()
        .position(|tok| {
            tok.strip_suffix('%')
                .is_some_and(|prefix| prefix.parse::<u32>().is_ok())
        })
        .filter(|&idx| idx >= 4)
        .ok_or_else(|| CommandError::MalformedOutput {
            context: "disk free space probe",
            detail: format!("could not locate capacity percentage column in `{data_line}`"),
        })?;
    let parse_kib = |tok: &str| -> Result<u64, CommandError> {
        tok.parse::<u64>()
            .map_err(|err| CommandError::MalformedOutput {
                context: "disk free space probe",
                detail: format!("invalid KiB column `{tok}`: {err}"),
            })?
            .checked_mul(1024)
            .ok_or_else(|| CommandError::MalformedOutput {
                context: "disk free space probe",
                detail: format!("KiB value `{tok}` overflows u64"),
            })
    };
    let available_bytes = parse_kib(tokens[pct_idx - 1])?;
    let used_bytes = parse_kib(tokens[pct_idx - 2])?;
    let total_bytes = parse_kib(tokens[pct_idx - 3])?;
    Ok(DiskSpaceBytes {
        total_bytes,
        used_bytes,
        available_bytes,
    })
}

/// Parse `du -sk` output (leading KiB integer) into bytes.
pub fn parse_du_sk_bytes(stdout: &str) -> Result<u64, CommandError> {
    let first = stdout
        .split_whitespace()
        .next()
        .ok_or_else(|| CommandError::MalformedOutput {
            context: "directory disk usage probe",
            detail: "du output was empty".to_owned(),
        })?;
    first
        .parse::<u64>()
        .map_err(|err| CommandError::MalformedOutput {
            context: "directory disk usage probe",
            detail: format!("expected KiB integer, got `{first}`: {err}"),
        })?
        .checked_mul(1024)
        .ok_or_else(|| CommandError::MalformedOutput {
            context: "directory disk usage probe",
            detail: format!("KiB value `{first}` overflows u64"),
        })
}

/// Parse `Get-MpComputerStatus | Select-Object ... | ConvertTo-Json` output
/// into a [`WindowsDefenderStatus`].
pub fn parse_defender_status_json(stdout: &str) -> Result<WindowsDefenderStatus, CommandError> {
    #[derive(serde::Deserialize)]
    struct Raw {
        #[serde(rename = "AntivirusEnabled")]
        antivirus_enabled: Option<bool>,
        #[serde(rename = "RealTimeProtectionEnabled")]
        real_time_protection_enabled: Option<bool>,
    }
    let trimmed = stdout.trim();
    let raw: Raw = serde_json::from_str(trimmed).map_err(|err| CommandError::MalformedOutput {
        context: "Windows Defender status probe",
        detail: format!("invalid Defender status JSON: {err}"),
    })?;
    Ok(WindowsDefenderStatus {
        present: raw.antivirus_enabled.unwrap_or(false),
        active: raw.real_time_protection_enabled.unwrap_or(false),
    })
}

/// Parse `(Get-MpPreference).ExclusionPath` line-delimited stdout into a list
/// of trimmed non-empty exclusion paths.
#[must_use]
pub fn parse_defender_exclusions(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Parse macOS `/usr/bin/vm_stat` output into reclaimable available bytes
/// (free + inactive + speculative + purgeable pages multiplied by page size).
#[must_use]
pub fn parse_vm_stat_available_bytes(stdout: &str) -> Option<u64> {
    let mut lines = stdout.lines();
    let page_size: u64 = lines
        .next()?
        .split("page size of ")
        .nth(1)?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    let mut pages = 0u64;
    for line in lines {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if matches!(
            key.trim(),
            "Pages free" | "Pages inactive" | "Pages speculative" | "Pages purgeable"
        ) {
            if let Ok(count) = value.trim().trim_end_matches('.').parse::<u64>() {
                pages = pages.saturating_add(count);
            }
        }
    }
    pages.checked_mul(page_size)
}
