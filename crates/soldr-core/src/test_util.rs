//! Test-support helpers shared across the workspace.
//!
//! Per-test timeouts are NOT here. They used to be: `timed_test!` wrapped every
//! test body in a worker thread and called `std::process::abort()` when the
//! budget expired. soldr#2493 removed it in favour of cargo-nextest's
//! `slow-timeout` / `terminate-after`, configured in `.config/nextest.toml`.
//!
//! The macro had two failures that tuning could not fix: its diagnostic went
//! through `eprintln!`, which libtest captures and only prints when it reports
//! a result -- which `abort()` guarantees never happens -- and the abort tore
//! down every other test in the binary. nextest runs each test in its own
//! process, so a timeout is attributable, its output survives, and it kills
//! only the test that earned it.
//!
//! What remains here is the Windows leaked-daemon diagnostic (issue #780) and
//! the shared process-env lock.
// ---------------------------------------------------------------------------
// Windows leaked-daemon diagnostic.
//
// `tasklist_snapshot_soldr_daemons` enumerates lingering soldr-managed daemon
// processes via `tasklist /FO CSV /NH` so Windows test teardowns can surface
// processes holding inherited stdio handles open. The CSV parser tolerates
// `tasklist` quirks (`INFO: No tasks…` notices, CSV quoting, and CR/LF).
// ---------------------------------------------------------------------------

/// One row from a `tasklist /FO CSV /NH` enumeration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeakedDaemonInfo {
    pub image_name: String,
    pub pid: u32,
}

/// Names this helper considers "soldr-managed daemons" for the purposes
/// of #780 leak detection. Matched case-insensitively; the `.exe`
/// suffix is required because `tasklist` always reports it on Windows
/// and reporting a Unix-style name here would silently miss real
/// matches.
pub const SOLDR_DAEMON_IMAGE_NAMES: &[&str] = &["zccache-daemon.exe", "soldr-daemon.exe"];

/// Parse the output of `tasklist /FO CSV /NH /FI "IMAGENAME eq <name>"`
/// into a structured list. Tolerant of:
///
/// * the `INFO: No tasks are running which match the specified criteria.`
///   stderr/stdout line that ships when zero matches are found,
/// * extra surrounding whitespace + trailing CRLF,
/// * the standard 5-column CSV (`"name","pid","session","sessno","memuse"`).
///
/// Returns an empty Vec for empty or no-match output rather than
/// panicking so callers can use `.is_empty()` as the "all clean"
/// signal in their assertions.
pub fn parse_tasklist_csv(stdout: &str) -> Vec<LeakedDaemonInfo> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("INFO:") {
            continue;
        }
        // Expected: "name","pid","session","sessno","memuse"
        let mut fields = Vec::new();
        let mut current = String::new();
        let mut in_quote = false;
        for ch in trimmed.chars() {
            match ch {
                '"' => in_quote = !in_quote,
                ',' if !in_quote => {
                    fields.push(std::mem::take(&mut current));
                }
                _ => current.push(ch),
            }
        }
        fields.push(current);
        if fields.len() < 2 {
            continue;
        }
        let image_name = fields[0].trim().to_string();
        let Ok(pid) = fields[1].trim().parse::<u32>() else {
            continue;
        };
        if SOLDR_DAEMON_IMAGE_NAMES
            .iter()
            .any(|known| image_name.eq_ignore_ascii_case(known))
        {
            out.push(LeakedDaemonInfo { image_name, pid });
        }
    }
    out
}

/// Windows-only: enumerate leftover soldr-managed daemons via the typed
/// `ProcessOpsClient` `tasklist` manifest. Returns an empty Vec on non-Windows
/// so callers can write platform-independent diagnostic code that only fires
/// when actually relevant.
pub fn tasklist_snapshot_soldr_daemons() -> Vec<LeakedDaemonInfo> {
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Windows {
        return Vec::new();
    }
    use crate::platform::ops::process::{parse_windows_tasklist_csv, ProcessOpsClient};
    use crate::platform::ops::{CommandRunner as _, SystemRunner};

    let plan = ProcessOpsClient::new().plan_windows_tasklist();
    let Ok(output) = SystemRunner::new().execute(&plan) else {
        return Vec::new();
    };
    if !output.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_windows_tasklist_csv(&stdout)
        .into_iter()
        .filter(|entry| {
            SOLDR_DAEMON_IMAGE_NAMES
                .iter()
                .any(|known| entry.name.eq_ignore_ascii_case(known))
        })
        .map(|entry| LeakedDaemonInfo {
            image_name: entry.name,
            pid: entry.pid.get(),
        })
        .collect()
}

/// Render a list of leaked daemons in a CI-friendly multi-line block
/// that points the operator at #780 and #692. Returns `None` when the
/// list is empty so callers can write
/// `if let Some(diag) = format_leaked_daemons(&snap) { panic!("{diag}") }`.
pub fn format_leaked_daemons(daemons: &[LeakedDaemonInfo]) -> Option<String> {
    if daemons.is_empty() {
        return None;
    }
    let mut out = String::from(
        "Detected leftover soldr-managed daemon process(es) after test teardown. \
         This is the leading hypothesis for the Windows lib-test \
         STATUS_STACK_BUFFER_OVERRUN (0xc0000409) fast-fail described in #780. \
         Likely related to #692 stdio-handle inheritance. Suspects:\n",
    );
    for d in daemons {
        out.push_str(&format!("  - {} pid={}\n", d.image_name, d.pid));
    }
    Some(out)
}

/// The one process-wide barrier for environment mutation in tests.
///
/// soldr#1663 established that two mutexes guarding one variable provide no
/// mutual exclusion at all: a crate's unit tests share a process, so each
/// module's private mutex only excludes its own tests.
///
/// soldr#1994 showed the same failure across a *crate* boundary. `soldr-cli`
/// serialized `PATH` under its own `TEST_PROCESS_ENV_LOCK` while
/// `soldr-core`'s `cargo_path_check` mutated `PATH` under nothing — and
/// soldr-core cannot reach a barrier that lives downstream of it. This is the
/// only crate every other one depends on, so this is where the barrier has to
/// live for it to be genuinely shared.
///
/// Deliberately not `#[cfg(test)]`: that attribute applies when *this* crate
/// is under test, so a gated static would vanish for every downstream crate
/// that needs it. The rest of this module is un-gated for the same reason.
///
/// Deliberately a raw `std::sync::Mutex`: tests hold it for their whole body,
/// which the `soldr_platform::sync` critical-section watchdog (15 s) must not
/// bound, and every acquisition happens in test-harness builds, outside
/// `ban_raw_sync_primitive`'s scope (soldr#3836).
#[cfg_attr(
    dylint_lib = "soldr_dylints",
    expect(ban_raw_sync_primitive, reason = "reviewed soldr_dylints exception")
)]
pub static TEST_PROCESS_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The one panic-safe test env guard (soldr#1663, soldr#4856): sets or
/// removes a typed name and restores the previous value on drop, unwinding
/// included. Hold [`TEST_PROCESS_ENV_LOCK`] for the guard's whole lifetime;
/// this type makes restoration safe, not the mutation atomic.
///
/// Takes an [`EnvName`](crate::core::EnvName) -- a registered `EnvKey` or a
/// computed family name -- so test env mutation stays on the typed surface.
#[must_use = "the variable is restored when the guard drops"]
pub struct ScopedEnv {
    name: crate::core::EnvName,
    previous: Option<std::ffi::OsString>,
}

impl ScopedEnv {
    /// Set `name` to `value` until the guard drops.
    pub fn set(name: impl Into<crate::core::EnvName>, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let name = name.into();
        let previous = name.get_os();
        name.set_var(value);
        Self { name, previous }
    }

    /// Remove `name` until the guard drops.
    pub fn remove(name: impl Into<crate::core::EnvName>) -> Self {
        let name = name.into();
        let previous = name.get_os();
        name.remove_var();
        Self { name, previous }
    }

    /// Restore `name` to `previous` on drop, without changing it now.
    pub fn restore_on_drop(name: impl Into<crate::core::EnvName>) -> Self {
        let name = name.into();
        let previous = name.get_os();
        Self { name, previous }
    }
}

impl Drop for ScopedEnv {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => self.name.set_var(value),
            None => self.name.remove_var(),
        }
    }
}

// ---------------------------------------------------------------------------
// Synthetic ELF / Mach-O / PE cdylib fixtures for Dylint library tests
// (soldr#5656).
// ---------------------------------------------------------------------------

/// Build a minimal valid 64-bit little-endian ELF shared library that either
/// exports `dylint_version` (`export_dylint_version = true`) or is a
/// symbol-less stub (`export_dylint_version = false`), with optional trailing
/// payload bytes (for distinct content-hash or size tests).
#[must_use]
pub fn synthetic_elf_cdylib(export_dylint_version: bool, extra_payload: &[u8]) -> Vec<u8> {
    let ehsize = 64usize;
    let shentsize = 64usize;
    let shnum = 3usize; // null, .dynsym, .dynstr
    let shoff = ehsize;
    let dynsym_off = shoff + shnum * shentsize;
    let sym_count = if export_dylint_version {
        2usize
    } else {
        1usize
    };
    let dynsym_size = sym_count * 24;
    let dynstr_off = dynsym_off + dynsym_size;
    let dynstr: &[u8] = if export_dylint_version {
        b"\0dylint_version\0"
    } else {
        b"\0"
    };

    let mut out = Vec::with_capacity(dynstr_off + dynstr.len() + extra_payload.len());
    out.extend_from_slice(b"\x7fELF");
    out.extend_from_slice(&[2, 1, 1, 0]); // 64-bit, LE, version 1
    out.resize(16, 0);
    out.extend_from_slice(&3u16.to_le_bytes()); // ET_DYN
    out.extend_from_slice(&62u16.to_le_bytes()); // EM_X86_64
    out.extend_from_slice(&1u32.to_le_bytes()); // e_version
    out.extend_from_slice(&0u64.to_le_bytes()); // e_entry
    out.extend_from_slice(&0u64.to_le_bytes()); // e_phoff
    out.extend_from_slice(&(shoff as u64).to_le_bytes()); // e_shoff
    out.extend_from_slice(&0u32.to_le_bytes()); // e_flags
    out.extend_from_slice(&(ehsize as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // e_phentsize
    out.extend_from_slice(&0u16.to_le_bytes()); // e_phnum
    out.extend_from_slice(&(shentsize as u16).to_le_bytes());
    out.extend_from_slice(&(shnum as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // e_shstrndx
    debug_assert_eq!(out.len(), ehsize);

    // Section 0: SHT_NULL
    out.resize(out.len() + shentsize, 0);

    // Section 1: SHT_DYNSYM (type 11), sh_link = 2 (.dynstr)
    let mut dynsym_shdr = [0u8; 64];
    dynsym_shdr[4..8].copy_from_slice(&11u32.to_le_bytes());
    dynsym_shdr[24..32].copy_from_slice(&(dynsym_off as u64).to_le_bytes());
    dynsym_shdr[32..40].copy_from_slice(&(dynsym_size as u64).to_le_bytes());
    dynsym_shdr[40..44].copy_from_slice(&2u32.to_le_bytes());
    dynsym_shdr[56..64].copy_from_slice(&24u64.to_le_bytes());
    out.extend_from_slice(&dynsym_shdr);

    // Section 2: SHT_STRTAB (type 3)
    let mut dynstr_shdr = [0u8; 64];
    dynstr_shdr[4..8].copy_from_slice(&3u32.to_le_bytes());
    dynstr_shdr[24..32].copy_from_slice(&(dynstr_off as u64).to_le_bytes());
    dynstr_shdr[32..40].copy_from_slice(&(dynstr.len() as u64).to_le_bytes());
    out.extend_from_slice(&dynstr_shdr);
    debug_assert_eq!(out.len(), dynsym_off);

    // Symbol 0: STN_UNDEF
    out.resize(out.len() + 24, 0);
    if export_dylint_version {
        let mut sym = [0u8; 24];
        sym[0..4].copy_from_slice(&1u32.to_le_bytes()); // st_name -> "dylint_version"
        sym[4] = (1 << 4) | 2; // STB_GLOBAL | STT_FUNC
        sym[6..8].copy_from_slice(&1u16.to_le_bytes()); // defined in section 1
        out.extend_from_slice(&sym);
    }
    debug_assert_eq!(out.len(), dynstr_off);
    out.extend_from_slice(dynstr);
    out.extend_from_slice(extra_payload);
    out
}

/// Build a minimal valid 64-bit little-endian Mach-O dylib that either exports
/// `_dylint_version` (`export_dylint_version = true`) or is a symbol-less stub
/// (`export_dylint_version = false`, matching `nm -gU` empty from soldr#5656).
#[must_use]
pub fn synthetic_macho_cdylib(export_dylint_version: bool, extra_payload: &[u8]) -> Vec<u8> {
    let header_len = 32usize;
    let lc_symtab_len = 24usize;
    let symoff = header_len + lc_symtab_len;
    let nsyms = if export_dylint_version { 1u32 } else { 0u32 };
    let stroff = symoff + (nsyms as usize) * 16;
    let strtab: &[u8] = if export_dylint_version {
        b"\0_dylint_version\0"
    } else {
        b"\0"
    };

    let mut out = Vec::with_capacity(stroff + strtab.len() + extra_payload.len());
    out.extend_from_slice(&0xfeed_facfu32.to_le_bytes()); // MH_MAGIC_64
    out.extend_from_slice(&0x0100_000cu32.to_le_bytes()); // CPU_TYPE_ARM64
    out.extend_from_slice(&0u32.to_le_bytes()); // cpusubtype
    out.extend_from_slice(&6u32.to_le_bytes()); // MH_DYLIB
    out.extend_from_slice(&1u32.to_le_bytes()); // ncmds
    out.extend_from_slice(&(lc_symtab_len as u32).to_le_bytes()); // sizeofcmds
    out.extend_from_slice(&0u32.to_le_bytes()); // flags
    out.extend_from_slice(&0u32.to_le_bytes()); // reserved
    debug_assert_eq!(out.len(), header_len);

    // LC_SYMTAB (0x2)
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&(lc_symtab_len as u32).to_le_bytes());
    out.extend_from_slice(&(symoff as u32).to_le_bytes());
    out.extend_from_slice(&nsyms.to_le_bytes());
    out.extend_from_slice(&(stroff as u32).to_le_bytes());
    out.extend_from_slice(&(strtab.len() as u32).to_le_bytes());
    debug_assert_eq!(out.len(), symoff);

    if export_dylint_version {
        out.extend_from_slice(&1u32.to_le_bytes()); // n_strx -> "_dylint_version"
        out.push(0x0f); // N_SECT | N_EXT
        out.push(1); // n_sect = 1
        out.extend_from_slice(&0u16.to_le_bytes()); // n_desc
        out.extend_from_slice(&0x1000u64.to_le_bytes()); // n_value
    }
    debug_assert_eq!(out.len(), stroff);
    out.extend_from_slice(strtab);
    out.extend_from_slice(extra_payload);
    out
}

/// Build a minimal valid PE32+ DLL that either exports `dylint_version`
/// (`export_dylint_version = true`) or has an empty export table
/// (`export_dylint_version = false`).
#[must_use]
pub fn synthetic_pe_cdylib(export_dylint_version: bool, extra_payload: &[u8]) -> Vec<u8> {
    let pe_off = 0x40usize;
    let opt_size = 120usize; // PE32+ optional header with 1 data directory entry
    let sec_off = pe_off + 4 + 20 + opt_size;
    let edata_file_off = 0x200usize;
    let edata_rva = 0x1000u32;
    let edata_size = 0x100u32;

    let mut out = vec![0u8; edata_file_off + (edata_size as usize) + extra_payload.len()];
    out[0..2].copy_from_slice(b"MZ");
    out[0x3c..0x40].copy_from_slice(&(pe_off as u32).to_le_bytes());
    out[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");

    let coff = pe_off + 4;
    out[coff..coff + 2].copy_from_slice(&0x8664u16.to_le_bytes()); // AMD64
    out[coff + 2..coff + 4].copy_from_slice(&1u16.to_le_bytes()); // NumberOfSections
    out[coff + 16..coff + 18].copy_from_slice(&(opt_size as u16).to_le_bytes());

    let opt = coff + 20;
    out[opt..opt + 2].copy_from_slice(&0x020bu16.to_le_bytes()); // PE32+
    out[opt + 108..opt + 112].copy_from_slice(&1u32.to_le_bytes()); // NumberOfRvaAndSizes
    if export_dylint_version {
        out[opt + 112..opt + 116].copy_from_slice(&edata_rva.to_le_bytes());
        out[opt + 116..opt + 120].copy_from_slice(&edata_size.to_le_bytes());
    }

    // Section 0: .edata
    out[sec_off..sec_off + 6].copy_from_slice(b".edata");
    out[sec_off + 8..sec_off + 12].copy_from_slice(&edata_size.to_le_bytes());
    out[sec_off + 12..sec_off + 16].copy_from_slice(&edata_rva.to_le_bytes());
    out[sec_off + 16..sec_off + 20].copy_from_slice(&edata_size.to_le_bytes());
    out[sec_off + 20..sec_off + 24].copy_from_slice(&(edata_file_off as u32).to_le_bytes());

    if export_dylint_version {
        let names_rva = edata_rva + 40;
        let name_str_rva = edata_rva + 44;
        out[edata_file_off + 24..edata_file_off + 28].copy_from_slice(&1u32.to_le_bytes());
        out[edata_file_off + 32..edata_file_off + 36].copy_from_slice(&names_rva.to_le_bytes());
        out[edata_file_off + 40..edata_file_off + 44].copy_from_slice(&name_str_rva.to_le_bytes());
        let sym = b"dylint_version\0";
        out[edata_file_off + 44..edata_file_off + 44 + sym.len()].copy_from_slice(sym);
    }

    let tail = edata_file_off + (edata_size as usize);
    out[tail..tail + extra_payload.len()].copy_from_slice(extra_payload);
    out
}

// ---------------------------------------------------------------------------
// Bounded ETXTBSY retry helpers for tests that execute freshly written files.
// ---------------------------------------------------------------------------

/// How long to keep retrying a spawn that answers `ETXTBSY`.
///
/// Generous relative to the window it covers -- the fork/exec gap is
/// microseconds -- because the cost of being wrong is asymmetric: a few wasted
/// milliseconds against an intermittent failure of the whole Linux suite.
const ETXTBSY_RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);
const ETXTBSY_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(20);

fn retry_while_text_file_busy_with<T>(
    budget: std::time::Duration,
    interval: std::time::Duration,
    mut attempt: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let deadline = std::time::Instant::now() + budget;
    loop {
        match attempt() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(interval);
            }
            other => return other,
        }
    }
}

/// Retry `attempt` while it reports the executable as busy (`ETXTBSY`).
///
/// Matched through `ErrorKind::ExecutableFileBusy` rather than a raw errno and
/// a `#[cfg(unix)]` pair: the errno is `ETXTBSY` on Linux but `26` means
/// something unrelated on Windows, and a host `#[cfg]` outside
/// `crates/soldr-platform` is a boundary-ratchet violation. On platforms that
/// never produce `ExecutableFileBusy`, this is a plain passthrough.
pub fn retry_while_text_file_busy<T>(
    attempt: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    retry_while_text_file_busy_with(ETXTBSY_RETRY_BUDGET, ETXTBSY_RETRY_INTERVAL, attempt)
}

/// Run `command` with captured output for a program that was just materialized
/// by a test run, retrying Linux `ETXTBSY` (`ExecutableFileBusy`, soldr#2854).
///
/// Between another test thread's `fork()` and `exec()` (before `CLOEXEC`
/// closes descriptors), the child transiently inherits any open write FD held
/// by a concurrent `fs::write` / `fs::copy`, causing the kernel to reject
/// `exec` with `ETXTBSY`. Atomic sibling rename does not close this window
/// because rename republishes the same inode still referenced by that write
/// FD; bounded retry eliminates it. Only `ETXTBSY` is retried — all other
/// spawn errors return immediately.
///
/// Routes through [`crate::platform::wait::output_for`] with a bounded timeout
/// so no blocking wait is unbounded (soldr#3836).
pub fn output_staged(command: &mut std::process::Command) -> std::io::Result<std::process::Output> {
    retry_while_text_file_busy(|| {
        crate::platform::wait::output_for(command, crate::platform::wait::NETWORK_PROBE)
    })
}

/// `status()` form of [`output_staged`], for tests that only check the exit
/// status of a freshly written or copied executable.
pub fn status_staged(
    command: &mut std::process::Command,
) -> std::io::Result<std::process::ExitStatus> {
    retry_while_text_file_busy(|| {
        crate::platform::wait::status_for(command, crate::platform::wait::NETWORK_PROBE)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------
    // Leaked-daemon diagnostic parser (issue #780).
    // -----------------------------------------------------------------

    #[test]
    fn tasklist_parser_extracts_zccache_daemon_row() {
        // Actual `tasklist /FO CSV /NH /FI "IMAGENAME eq zccache-daemon.exe"`
        // output shape from a Windows host with one running daemon.
        let stdout = r#""zccache-daemon.exe","12345","Console","1","8,192 K""#;
        let parsed = parse_tasklist_csv(stdout);
        assert_eq!(
            parsed,
            vec![LeakedDaemonInfo {
                image_name: "zccache-daemon.exe".to_string(),
                pid: 12345,
            }]
        );
    }

    #[test]
    fn tasklist_parser_extracts_soldr_daemon_row() {
        let stdout = r#""soldr-daemon.exe","987","Services","0","4,096 K""#;
        let parsed = parse_tasklist_csv(stdout);
        assert_eq!(
            parsed,
            vec![LeakedDaemonInfo {
                image_name: "soldr-daemon.exe".to_string(),
                pid: 987,
            }]
        );
    }

    #[test]
    fn tasklist_parser_returns_empty_for_no_match_banner() {
        // When zero processes match the filter, tasklist writes its
        // banner to stdout, NOT stderr. Treat it as "all clean".
        let stdout = "INFO: No tasks are running which match the specified criteria.\r\n";
        assert!(parse_tasklist_csv(stdout).is_empty());
    }

    #[test]
    fn tasklist_parser_returns_empty_for_blank_output() {
        assert!(parse_tasklist_csv("").is_empty());
        assert!(parse_tasklist_csv("   \r\n\r\n").is_empty());
    }

    #[test]
    fn tasklist_parser_ignores_unrelated_image_names() {
        // A user might have other long-running processes whose names
        // happen to contain "daemon". The diagnostic must only flag
        // soldr-managed ones to avoid false-positive CI failures.
        let stdout = r#""my-other-daemon.exe","42","Console","1","100 K""#;
        assert!(parse_tasklist_csv(stdout).is_empty());
    }

    #[test]
    fn tasklist_parser_is_case_insensitive_on_image_name() {
        // Some Windows versions report camel-case ImageName values.
        // The diagnostic should fire regardless of case.
        let stdout = r#""ZCcache-Daemon.EXE","7","Console","1","100 K""#;
        let parsed = parse_tasklist_csv(stdout);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].pid, 7);
    }

    #[test]
    fn tasklist_parser_handles_multiple_rows() {
        let stdout = "\"zccache-daemon.exe\",\"1\",\"Console\",\"1\",\"100 K\"\r\n\
                      \"zccache-daemon.exe\",\"2\",\"Console\",\"1\",\"200 K\"\r\n";
        let parsed = parse_tasklist_csv(stdout);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].pid, 1);
        assert_eq!(parsed[1].pid, 2);
    }

    #[test]
    fn tasklist_parser_skips_malformed_pid() {
        // Defensive: a row whose pid field is non-numeric should not
        // panic; it should be silently skipped so the CI signal stays
        // clean if tasklist's format ever changes.
        let stdout = r#""zccache-daemon.exe","not-a-number","Console","1","100 K""#;
        assert!(parse_tasklist_csv(stdout).is_empty());
    }

    #[test]
    fn format_leaked_daemons_returns_none_when_empty() {
        assert!(format_leaked_daemons(&[]).is_none());
    }

    #[test]
    fn format_leaked_daemons_mentions_780_and_692_for_actionability() {
        let formatted = format_leaked_daemons(&[LeakedDaemonInfo {
            image_name: "zccache-daemon.exe".to_string(),
            pid: 4321,
        }])
        .expect("non-empty diagnostic");
        // Acceptance criterion: future 0xc0000409 exits should be
        // actionable. The diagnostic must name the suspect AND point
        // at the open investigation issues so triage starts from a
        // known baseline.
        assert!(formatted.contains("0xc0000409"), "{formatted}");
        assert!(formatted.contains("#780"), "{formatted}");
        assert!(formatted.contains("#692"), "{formatted}");
        assert!(formatted.contains("zccache-daemon.exe"), "{formatted}");
        assert!(formatted.contains("pid=4321"), "{formatted}");
    }

    // -----------------------------------------------------------------
    // ETXTBSY retry helper (soldr#2854).
    // -----------------------------------------------------------------

    #[test]
    fn retry_while_text_file_busy_retries_until_success() {
        let mut attempts = 0usize;
        let value = retry_while_text_file_busy_with(
            std::time::Duration::from_secs(1),
            std::time::Duration::from_millis(1),
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(std::io::Error::from(std::io::ErrorKind::ExecutableFileBusy))
                } else {
                    Ok(42usize)
                }
            },
        )
        .expect("transient ETXTBSY must retry until success");
        assert_eq!(value, 42);
        assert_eq!(attempts, 3);
    }

    #[test]
    fn retry_while_text_file_busy_returns_other_errors_immediately() {
        let mut attempts = 0usize;
        let err = retry_while_text_file_busy_with(
            std::time::Duration::from_secs(1),
            std::time::Duration::from_millis(1),
            || -> std::io::Result<()> {
                attempts += 1;
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            },
        )
        .expect_err("non-ETXTBSY error must propagate");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(attempts, 1, "non-ETXTBSY error must not be retried");
    }

    #[test]
    fn retry_while_text_file_busy_stops_when_budget_expires() {
        let mut attempts = 0usize;
        let err = retry_while_text_file_busy_with(
            std::time::Duration::from_millis(10),
            std::time::Duration::from_millis(2),
            || -> std::io::Result<()> {
                attempts += 1;
                Err(std::io::Error::from(std::io::ErrorKind::ExecutableFileBusy))
            },
        )
        .expect_err("persistent ETXTBSY must fail after budget expires");
        assert_eq!(err.kind(), std::io::ErrorKind::ExecutableFileBusy);
        assert!(attempts >= 2, "must retry before expiring, got {attempts}");
    }
}
