//! `RUSTC_WRAPPER` invocation path: forwards rustc / clippy-driver through
//! the daemon's embedded zccache compile service via the broker SESSION
//! route, spills stdin to a temp file when cargo passes `-`. Extracted
//! from `main.rs` as part of issue #339. The legacy fork-zccache.exe
//! wrapper path was removed in #980 L1 second pass — embedded is mandatory.

use crate::core::SoldrError;
use crate::resolve_toolchain_binary;
use crate::startup_profile::WrapperProfile;
use kernal_api::log::tracing;

/// Known toolchain binaries that cargo may invoke through RUSTC_WRAPPER
/// or RUSTC_WORKSPACE_WRAPPER. When soldr is set as a wrapper, cargo
/// passes: `soldr <toolchain-binary> <rustc-args...>`
const WRAPPER_PASSTHROUGH_TOOLS: &[&str] = &["rustc", "clippy-driver"];

pub(crate) fn is_wrapper_invocation(arg: &str) -> bool {
    let stem = std::path::Path::new(arg)
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or(arg);

    WRAPPER_PASSTHROUGH_TOOLS.contains(&stem) || stem == "dylint-driver"
}

/// Detect rustc-style compiler invocations cargo issues through
/// `RUSTC_WRAPPER` that can never benefit from zccache (issue #980, L2):
///
///   * Any `--print`/`--print=...` probe — these don't compile, they
///     just print metadata (e.g. `--print sysroot`, `--print cfg`).
///   * `--emit` invocations whose emit-kind list is exclusively
///     `dep-info` — cargo's dep-graph refresh pass produces no object
///     code, so caching it via the wrapper is pure overhead.
///
/// `args` is the full argv as received in wrapper mode: `args[0]` is
/// the soldr binary, `args[1]` is the tool path (rustc / clippy-driver),
/// and `args[2..]` are the rustc-style arguments. With nested
/// `RUSTC_WRAPPER` + `RUSTC_WORKSPACE_WRAPPER=clippy-driver`,
/// `args[2]` is the real rustc path and `args[3..]` are the crate
/// arguments; scanning the whole tail still detects the no-op probes.
pub(crate) fn is_non_cacheable_rustc(args: &[String]) -> bool {
    if args.len() < 3 {
        return false;
    }
    let rest = &args[2..];

    // `--print <mode>` or `--print=<mode>` never compiles.
    if rest
        .iter()
        .any(|a| a == "--print" || a.starts_with("--print="))
    {
        return true;
    }

    // Version probes never compile. Cargo's very first call when it
    // resolves a toolchain is `rustc -vV`; the wrapper must direct-exec
    // it instead of routing through the daemon (which doesn't help and
    // costs the daemon-spawn latency on cold startups).
    if rest
        .iter()
        .any(|a| a == "-vV" || a == "-V" || a == "--version")
    {
        return true;
    }

    // Collect every emit-kind across all `--emit`/`--emit=` occurrences.
    // Cargo can spell either form (and may pass multiple), so accumulate
    // the union before deciding.
    let mut has_emit = false;
    let mut emit_kinds: Vec<&str> = Vec::new();
    let mut iter = rest.iter();
    while let Some(a) = iter.next() {
        if a == "--emit" {
            if let Some(v) = iter.next() {
                has_emit = true;
                emit_kinds.extend(v.split(','));
            }
        } else if let Some(v) = a.strip_prefix("--emit=") {
            has_emit = true;
            emit_kinds.extend(v.split(','));
        } else if a == "-o" && iter.next().is_some_and(|v| v == "-") {
            // `-o -` writes compiled bytes to stdout rather than a cacheable
            // on-disk artifact (used by cap-primitives/cap-std build probes).
            return true;
        }
    }
    if has_emit && !emit_kinds.is_empty() {
        // `--emit=dep-info=foo.d` is still a dep-info-only emit; strip
        // the optional `=path` suffix before classifying.
        let only_dep_info = emit_kinds
            .iter()
            .all(|k| k.trim().split('=').next().unwrap_or("") == "dep-info");
        if only_dep_info {
            return true;
        }
    }

    // soldr#5798: Cargo never passes stdin (`-`) as a Rust source for normal
    // crate compilations; only build-script feature probes (rustix,
    // io-lifetimes, cap-primitives, cap-std, autocfg) do. Many deliberately
    // exit non-zero on stable Rust (E0554) and would otherwise pay daemon IPC
    // only to record bogus zccache `compile_errors`.
    reads_stdin_source(rest)
}

/// Detect Cargo build-script capability probes (e.g. `proc-macro2`,
/// `thiserror`, `anyhow`, `rustix`) that compile a throwaway non-link snippet
/// into `OUT_DIR` (soldr#5798).
///
/// Real Cargo crate compilations place `--out-dir` under `<target>/<profile>/deps`
/// (never inside `OUT_DIR`) and pass `-C metadata=...` / `-C extra-filename=...`.
/// Build-script probes intentionally fail on stable Rust (E0554) to detect
/// nightly compiler features; bypassing zccache avoids wasted IPC and prevents
/// expected probe failures from inflating `zccache` session `errors`.
pub(crate) fn is_build_script_probe_rustc(
    args: &[String],
    out_dir: Option<&std::path::Path>,
) -> bool {
    let Some(out_dir) = out_dir.filter(|path| !path.as_os_str().is_empty()) else {
        return false;
    };
    if args.len() < 3 {
        return false;
    }
    let rest = &args[2..];

    let mut has_emit = false;
    let mut emits_link = false;
    let mut has_cargo_unit_hash = false;
    let mut output_inside_out_dir = false;
    let mut i = 0;
    while i < rest.len() {
        let arg = &rest[i];
        if arg == "--emit" {
            if let Some(v) = rest.get(i + 1) {
                has_emit = true;
                emits_link |= emit_list_contains_link(v);
                i += 2;
                continue;
            }
        } else if let Some(v) = arg.strip_prefix("--emit=") {
            has_emit = true;
            emits_link |= emit_list_contains_link(v);
            i += 1;
            continue;
        } else if arg == "--out-dir" || arg == "-o" {
            if let Some(v) = rest.get(i + 1) {
                output_inside_out_dir |= std::path::Path::new(v).starts_with(out_dir);
                i += 2;
                continue;
            }
        } else if let Some(v) = arg.strip_prefix("--out-dir=") {
            output_inside_out_dir |= std::path::Path::new(v).starts_with(out_dir);
            i += 1;
            continue;
        } else if arg == "-C" || arg == "--codegen" {
            if let Some(v) = rest.get(i + 1) {
                has_cargo_unit_hash |=
                    v.starts_with("metadata=") || v.starts_with("extra-filename=");
                i += 2;
                continue;
            }
        } else if let Some(v) = arg.strip_prefix("-C") {
            has_cargo_unit_hash |= v.starts_with("metadata=") || v.starts_with("extra-filename=");
            i += 1;
            continue;
        }
        i += 1;
    }

    // `rustc` defaults to `--emit=link` when `--emit` is omitted, so only
    // invocations that explicitly request non-link output (e.g.
    // `--emit=metadata` or `--emit=dep-info,metadata`) are non-link probes.
    output_inside_out_dir && has_emit && !emits_link && !has_cargo_unit_hash
}

fn emit_list_contains_link(value: &str) -> bool {
    value
        .split(',')
        .any(|kind| kind.trim().split('=').next().unwrap_or("") == "link")
}

pub(crate) fn is_non_cacheable_rustc_for_current_env(args: &[String]) -> bool {
    if is_non_cacheable_rustc(args) {
        return true;
    }
    let out_dir = crate::core::EnvKey::OutDir
        .get_os()
        .map(std::path::PathBuf::from);
    is_build_script_probe_rustc(args, out_dir.as_deref())
}

fn routes_through_embedded_zccache(tool_stem: &str) -> bool {
    tool_stem == "dylint-driver" || WRAPPER_PASSTHROUGH_TOOLS.contains(&tool_stem)
}

/// Cargo nests the workspace compiler inside the outer wrapper as
/// `<outer> <workspace-compiler> <real-compiler> <compile-args...>`.
/// Once soldr has selected the workspace compiler, that wrapper-only
/// compiler identity must be consumed rather than forwarded as a source
/// input. Restrict the rewrite to known executable basenames so direct
/// invocations and ordinary source paths remain byte-for-byte intact.
fn normalize_nested_workspace_wrapper_args<'a>(
    args: &'a [String],
    tool_stem: &str,
) -> std::borrow::Cow<'a, [String]> {
    if tool_stem != WRAPPER_PASSTHROUGH_TOOLS[1] || args.len() < 3 {
        return std::borrow::Cow::Borrowed(args);
    }

    let nested_tool_name = std::path::Path::new(&args[2])
        .file_name()
        .and_then(std::ffi::OsStr::to_str);
    let expected_name = WRAPPER_PASSTHROUGH_TOOLS[0];
    let is_real_compiler = nested_tool_name.is_some_and(|name| {
        name.eq_ignore_ascii_case(expected_name)
            || name.rsplit_once('.').is_some_and(|(stem, extension)| {
                stem.eq_ignore_ascii_case(expected_name)
                    && ["exe", "cmd", "bat"]
                        .iter()
                        .any(|known| extension.eq_ignore_ascii_case(known))
            })
    });
    if !is_real_compiler {
        return std::borrow::Cow::Borrowed(args);
    }

    let mut normalized = Vec::with_capacity(args.len() - 1);
    normalized.extend_from_slice(&args[..2]);
    normalized.extend_from_slice(&args[3..]);
    std::borrow::Cow::Owned(normalized)
}

/// Explicit opt-in that permits a one-time dylint-driver source build
/// through the wrapper (soldr#2484). Off by default: binary-or-exit.
pub(crate) const ALLOW_DYLINT_DRIVER_BUILD_ENV_VAR: &str = "SOLDR_ALLOW_DYLINT_DRIVER_BUILD";

/// soldr#2945 made this `pub(crate)`: the Dylint front door honours the very
/// same switch, and two guards released by two spellings of "yes" would be the
/// soldr#2740 defect all over again.
pub(crate) fn allow_dylint_driver_build() -> bool {
    crate::core::flag(ALLOW_DYLINT_DRIVER_BUILD_ENV_VAR)
}

/// Detect a rustc invocation that compiles the `dylint_driver` crate
/// itself (as opposed to *executing* an installed dylint-driver against
/// user crates, where the crate names are the user's). Returns the
/// requested driver version when the registry source path reveals it.
pub(crate) fn nested_dylint_driver_build(rustc_args: &[String]) -> Option<String> {
    let mut is_driver_crate = false;
    for (index, arg) in rustc_args.iter().enumerate() {
        if arg == "--crate-name"
            && rustc_args.get(index + 1).map(String::as_str) == Some("dylint_driver")
        {
            is_driver_crate = true;
            break;
        }
        if arg == "--crate-name=dylint_driver" {
            is_driver_crate = true;
            break;
        }
    }
    if !is_driver_crate {
        return None;
    }
    let version = rustc_args
        .iter()
        .find_map(|arg| {
            let start = arg.find("dylint_driver-")?;
            let tail = &arg[start + "dylint_driver-".len()..];
            let end = tail
                .find(|c: char| c != '.' && !c.is_ascii_digit())
                .unwrap_or(tail.len());
            let candidate = &tail[..end];
            candidate
                .contains('.')
                .then(|| candidate.trim_end_matches('.').to_string())
        })
        .unwrap_or_else(|| "unknown".to_string());
    Some(version)
}

fn nested_dylint_driver_diagnostic(requested_version: &str) -> String {
    format!(
        concat!(
            "soldr: refusing a nested dylint-driver source build ",
            "(requested dylint_driver v{}). Soldr's contract is ",
            "binary-or-exit (soldr#2432/#2484): an uncached compiler ",
            "plugin must not silently turn a lint/test run into a long ",
            "source build. Prepare the prebuilt driver first by running ",
            "`soldr cargo dylint --all` once in this workspace (it ",
            "resolves and verifies the exact version + nightly + host ",
            "driver under DYLINT_DRIVER_PATH), or explicitly permit the ",
            "one-time source build with {}=1."
        ),
        requested_version, ALLOW_DYLINT_DRIVER_BUILD_ENV_VAR
    )
}

pub(crate) fn run_rustc_wrapper(
    raw_args: &[String],
    profile: WrapperProfile,
) -> Result<i32, SoldrError> {
    let validated = crate::soldr_main::ValidatedProcessEnv::capture()?;
    run_rustc_wrapper_validated(raw_args, profile, &validated)
}

pub(crate) fn run_rustc_wrapper_validated(
    raw_args: &[String],
    mut profile: WrapperProfile,
    _validated_env: &crate::soldr_main::ValidatedProcessEnv,
) -> Result<i32, SoldrError> {
    let tool_arg = raw_args
        .get(1)
        .ok_or_else(|| SoldrError::Other("missing tool path in wrapper mode".into()))?;

    let tool_stem = std::path::Path::new(tool_arg.as_str())
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or(tool_arg);

    profile.mark("tool_resolved");

    // soldr#2484: nested Dylint flows (dylint_testing and friends) launch
    // their own cargo build of the dylint-driver crate. The top-level
    // front door already refuses a missing/mismatched driver
    // (require_prebuilt_driver, soldr#2432), but a nested build re-enters
    // here as an ordinary rustc unit and would silently turn a lint/test
    // run into a long uncached source build. Fail closed before any
    // daemon contact; the one-time build needs an explicit opt-in.
    if let Some(requested) = nested_dylint_driver_build(&raw_args[2..]) {
        if !allow_dylint_driver_build() {
            return Err(SoldrError::Other(nested_dylint_driver_diagnostic(
                &requested,
            )));
        }
    }

    // Per-build target/ tracking for `soldr gc`. Best-effort: if we
    // can't resolve a workspace target dir cheaply, or the registry
    // upsert fails for any reason, skip silently — never fail a build.
    // The phase emitted afterwards tells `SOLDR_PROFILE_STARTUP=1`
    // consumers which target-touch path fired (`no_target`, `no_paths`,
    // `daemon`, or `memo`).
    if tool_stem == "rustc" {
        let path = record_target_dir_in_registry(&raw_args[2..]);
        let mark = match path {
            TargetTouchPath::NoTarget => "target_dir_recorded_no_target",
            TargetTouchPath::NoPaths => "target_dir_recorded_no_paths",
            TargetTouchPath::DaemonFirst => "target_dir_recorded_daemon",
            TargetTouchPath::MemoSkipped => "target_dir_recorded_memo",
        };
        profile.mark(mark);
    } else {
        profile.mark("target_dir_recorded");
    }

    // When the source argument is "-" (stdin), rustc reads the source from
    // the process's stdin. If we pass this invocation to zccache as-is,
    // zccache reads stdin to hash the source content, exhausting the pipe
    // before rustc is spawned. Rustc then receives an empty stdin, compiles
    // nothing, and exits 0 — masking any real compile error (e.g. E0554 from
    // build-script feature probes like rustix 0.37's `can_compile()`).
    //
    // Fix: spill stdin to a content-addressed temp file so both zccache and
    // rustc see a stable real path. This keeps zccache in the loop (it can
    // hash the file normally) while preserving the correct exit code, and it
    // lets identical feature probes converge on the same cache key.
    let stdin_tempfile = if reads_stdin_source(&raw_args[2..]) {
        Some(spill_stdin_to_content_addressed_file()?)
    } else {
        None
    };
    profile.mark("stdin_handled");

    // Build the effective arg list, replacing "-" with the temp file path.
    let effective_args: std::borrow::Cow<[String]> = if let Some(ref tmp) = stdin_tempfile {
        let tmp_str = tmp.path().to_string_lossy().into_owned();
        std::borrow::Cow::Owned(replace_stdin_source(raw_args, &tmp_str))
    } else {
        std::borrow::Cow::Borrowed(raw_args)
    };
    let compile_args = normalize_nested_workspace_wrapper_args(&effective_args, tool_stem);
    // soldr#1992: `SOLDR_LINKER=fast` injects rust-lld through
    // `CARGO_TARGET_<TRIPLE>_LINKER`, which cargo applies to every crate --
    // including proc-macros, which build as DLLs and reliably fail that link
    // on MSVC with a bare `exit code: 1`. Cargo decides who receives the flag,
    // so this is the first point that sees a per-crate argv and can decline it.
    let compile_args = crate::linker::strip_fast_linker_for_proc_macro(
        &compile_args,
        crate::pyo3_detect::host_triple(),
    );
    // soldr#4777: forbid `#![feature]` in the declaring workspace's own crates
    // only; dependencies and nested workspaces (Dylint libraries) keep theirs.
    let allow_features = matches!(tool_stem, "rustc" | "clippy-driver")
        .then(crate::allow_features::flag_for_current_unit)
        .flatten();
    let compile_args: std::borrow::Cow<[String]> = match allow_features {
        Some(flag) => {
            std::borrow::Cow::Owned(crate::allow_features::inject(&compile_args, Some(flag)))
        }
        None => compile_args,
    };

    // soldr#5173: the backend reaches code-generating units only, and each
    // such unit's dep-info records which backend built it.
    let (compile_args, backend_identity) = if tool_stem == "rustc" {
        crate::codegen::inject(compile_args)
    } else {
        (compile_args, None)
    };
    // L2 cold-build skip (issue #980): some rustc invocations cargo
    // issues through RUSTC_WRAPPER can NEVER hit the cache — `--print
    // sysroot` / `--print cfg` probes do not compile anything, and
    // `--emit=dep-info`-only runs only refresh the dep graph. Routing
    // those through zccache pays the full wrapper startup tax (process
    // spawn, daemon IPC) for guaranteed-zero benefit. Detect them here
    // and let the existing direct-exec tool-spawn path below handle
    // them instead of the zccache routing block.
    let zccache_routed_tool = routes_through_embedded_zccache(tool_stem);
    let non_cacheable = zccache_routed_tool
        && (stdin_tempfile.is_some() || is_non_cacheable_rustc_for_current_env(&compile_args));
    if non_cacheable {
        tracing::debug!("soldr: {tool_stem} invocation is non-cacheable; bypassing zccache");
        profile.mark("non_cacheable_bypass");
    }
    // Route rustc-like compiler invocations through the daemon's
    // embedded zccache compile service. This includes `clippy-driver`
    // when cargo nests `RUSTC_WORKSPACE_WRAPPER=clippy-driver` inside
    // soldr's `RUSTC_WRAPPER` for workspace crates.
    let cache_enabled = crate::soldr_main::cache_enabled_for_dispatch(
        false,
        crate::core::EnvKey::SoldrCacheEnabled.get_os().as_deref(),
    );
    if zccache_routed_tool && !non_cacheable && cache_enabled {
        // Resolve in the client context, exactly as direct execution does.
        // A bare compiler name reaching the daemon can select Soldr's own
        // PATH shim and recursively wait on the admission lease we hold.
        let compiler = resolve_wrapper_tool_path(tool_arg, tool_stem)?;
        let mut daemon_args = compile_args[1..].to_vec();
        daemon_args[0] = compiler.to_string_lossy().into_owned();
        // L1 (issue #977 / #980 L1): dispatch the rustc invocation to
        // the daemon's embedded zccache service over IPC. The legacy
        // `zccache.exe` fork was deleted in the L1 second pass.
        profile.finish("before_embedded_compile_ipc");
        // soldr#1081 — lifted to `crate::compile_dispatch` so the
        // dedicated `zccache-soldr` shim binary can share the same
        // hang-safe retry logic.
        //
        // Cacheable rustc invocations always use the broker SESSION route.
        // The broker owns daemon acquisition and placement; failure is hard.
        let code = crate::compile_dispatch::compile_via_daemon(&daemon_args)?;
        return record_backend_identity(code, backend_identity.as_ref());
    }

    let code = direct_exec_tool(tool_arg, tool_stem, &compile_args, Some(profile))?;
    record_backend_identity(code, backend_identity.as_ref())
}

/// Stamp the backend into a successfully compiled unit's dep-info. Failing
/// to write it would let Cargo treat this unit as fresh for the other
/// backend, so the error fails the unit (soldr#5173).
fn record_backend_identity(
    code: i32,
    identity: Option<&crate::codegen::DepInfoIdentity>,
) -> Result<i32, SoldrError> {
    if code == 0 {
        if let Some(identity) = identity {
            identity.record().map_err(|error| {
                SoldrError::Other(format!("record the codegen backend in dep-info: {error}"))
            })?;
        }
    }
    Ok(code)
}

/// Direct (uncached) exec of the wrapped tool — the non-daemon path.
/// Used only for clippy-driver and non-cacheable rustc invocations.
/// Preserves rustc's stdout/stderr/exit-code passthrough exactly: the
/// child inherits the wrapper's stdio and the exit code is returned
/// to cargo unchanged.
fn direct_exec_tool(
    tool_arg: &str,
    tool_stem: &str,
    effective_args: &[String],
    profile: Option<WrapperProfile>,
) -> Result<i32, SoldrError> {
    let tool_path = resolve_wrapper_tool_path(tool_arg, tool_stem)?;
    // soldr#4639: memoize pure read-only rustc metadata probes (`-vV`,
    // `--print ...`) keyed on compiler binary identity + args + `RUST*` env.
    if routes_through_embedded_zccache(tool_stem)
        && crate::soldr_main::cache_enabled_for_dispatch(
            false,
            crate::core::EnvKey::SoldrCacheEnabled.get_os().as_deref(),
        )
        && crate::probe_cache::is_cacheable_probe_args(&effective_args[2..])
    {
        if let Ok(paths) = crate::core::SoldrPaths::new() {
            let env_vars = crate::probe_cache::current_process_env();
            let (output, hit) = crate::probe_cache::run_or_load_probe(
                &paths.cache,
                &tool_path,
                &effective_args[2..],
                &env_vars,
                || crate::probe_cache::spawn_probe_command(&tool_path, &effective_args[2..], true),
            )?;
            if let Some(profile) = profile {
                profile.finish(if hit {
                    "probe_cache_hit"
                } else {
                    "probe_cache_miss"
                });
            }
            use std::io::Write as _;
            let _ = std::io::stdout().write_all(&output.stdout);
            let _ = std::io::stderr().write_all(&output.stderr);
            return Ok(output.exit_code);
        }
    }
    crate::fallback_detach::detach_outputs_for_direct_exec(&effective_args[1..])?;

    let mut command = crate::core::tools::passthrough::PassthroughCommand::from_program(
        crate::core::tools::passthrough::PassthroughKind::ToolchainTrampoline,
        &tool_path,
    )?
    .render_strings(
        crate::core::ChildEnvPolicy::Passthrough,
        &effective_args[2..],
    );
    crate::binaries::apply_resolved_toolchain_homes(&mut command, &tool_path);
    if let Some(profile) = profile {
        profile.finish("before_tool_spawn");
    }
    let status =
        crate::platform::wait::status_for(&mut command, crate::platform::wait::LONG_CHILD)?;

    let exit_code = status.code().unwrap_or(1);
    // soldr#1974. The child inherits stdio here, so a process that dies at
    // DLL-init produces no diagnostics of its own and cargo reports only the
    // raw NTSTATUS. Name the condition before it gets mistaken for a broken
    // toolchain.
    crate::host_pressure::report_process_init_failure_to_stderr(tool_stem, exit_code);
    Ok(exit_code)
}

/// Resolve a wrapper compiler identity before deriving its toolchain homes.
/// Cargo may pass an absolute path, a relative path with components, or a bare
/// tool name. Every wrapper execution path must classify and execute the same
/// compiler Cargo supplied.
fn resolve_wrapper_tool_path(
    tool_arg: &str,
    tool_stem: &str,
) -> Result<std::path::PathBuf, SoldrError> {
    let tool_path = std::path::Path::new(tool_arg);
    if tool_path.is_absolute() {
        Ok(tool_path.to_path_buf())
    } else if tool_path.components().count() > 1 {
        Ok(std::env::current_dir()?.join(tool_path))
    } else {
        resolve_toolchain_binary(tool_stem)
    }
}

struct StdinSourceFile {
    path: std::path::PathBuf,
}

impl StdinSourceFile {
    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

/// Whether `args[index]` is a `-` naming stdin as the *source*.
///
/// soldr#5186: in `-o -` the `-` is the output operand (stdout). Redirecting it
/// to the shared content-addressed source made rustc overwrite that source with
/// its output, so a concurrent identical feature probe read rmeta, failed, and
/// reported the feature missing.
fn is_stdin_source_operand(args: &[String], index: usize) -> bool {
    args[index] == "-" && (index == 0 || args[index - 1] != "-o")
}

/// Whether the compiler arguments name stdin (`-`) as the source.
fn reads_stdin_source(args: &[String]) -> bool {
    (0..args.len()).any(|index| is_stdin_source_operand(args, index))
}

/// `args` with the stdin source operand replaced by `path`; an `-o -` output
/// operand is kept, so the output still goes to stdout.
fn replace_stdin_source(args: &[String], path: &str) -> Vec<String> {
    (0..args.len())
        .map(|index| {
            if is_stdin_source_operand(args, index) {
                path.to_string()
            } else {
                args[index].clone()
            }
        })
        .collect()
}

/// Read all of stdin into a content-addressed source file and return it.
///
/// The file has a `.rs` extension so rustc accepts it without flags, and
/// lives in the system temp directory as `soldr-stdin-<short_blake3>.rs`.
/// It is intentionally retained so concurrent identical probes can share the
/// same stable path.
fn spill_stdin_to_content_addressed_file() -> Result<StdinSourceFile, SoldrError> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::io::stdin()
        .read_to_end(&mut buf)
        .map_err(|e| SoldrError::Other(format!("failed to read stdin: {e}")))?;
    materialize_stdin_source(&buf)
}

fn materialize_stdin_source(bytes: &[u8]) -> Result<StdinSourceFile, SoldrError> {
    // soldr#1900: relocated off the OS temp dir (tmpfs on Linux). Note this
    // file is deliberately *reused* across invocations -- it is keyed by
    // content hash and `ensure_stdin_source_path` reports whether it already
    // existed -- so it is not a TempDir and must not auto-delete.
    materialize_stdin_source_in(&crate::core::ensure_temp_root(), bytes)
}

/// [`materialize_stdin_source`] against an explicit scratch root.
///
/// soldr#2006: `temp_root()` is memoized process-wide, so the first caller in
/// a test binary fixes the root for every later one. When that first call
/// happened while another test had `SOLDR_CACHE_DIR` pointed at its own
/// `TempDir`, the whole process's scratch root lived inside that `TempDir` and
/// vanished when it dropped -- failing unrelated tests that merely *read* the
/// global. `env_lock_lint` cannot see that: it tracks mutation sites, and
/// these tests mutate nothing.
///
/// Taking the root as a parameter removes the shared dependency rather than
/// synchronising around it, which is the same fix `build_env_block_in` made
/// for the ambient cwd in soldr#1929.
fn materialize_stdin_source_in(
    temp_dir: &std::path::Path,
    bytes: &[u8],
) -> Result<StdinSourceFile, SoldrError> {
    let hex = zccache::hash::hash_bytes(bytes).to_hex();
    let short_path = temp_dir.join(format!("soldr-stdin-{}.rs", &hex[..16]));
    if ensure_stdin_source_path(&short_path, bytes)? {
        return Ok(StdinSourceFile { path: short_path });
    }

    let full_path = temp_dir.join(format!("soldr-stdin-{hex}.rs"));
    if ensure_stdin_source_path(&full_path, bytes)? {
        return Ok(StdinSourceFile { path: full_path });
    }

    // soldr#4100: a 256-bit BLAKE3 collision is cryptographically impossible;
    // a mismatched pre-existing file at `full_path` is stale or truncated from
    // an interrupted write. Replace it atomically instead of failing the build.
    overwrite_stale_stdin_source(&full_path, bytes)?;
    Ok(StdinSourceFile { path: full_path })
}

fn overwrite_stale_stdin_source(path: &std::path::Path, bytes: &[u8]) -> Result<(), SoldrError> {
    use std::io::Write as _;

    let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let _ = std::fs::create_dir_all(parent);
    let mut tmp = kernal_api::fs::TemporaryFile::new_in(parent).map_err(|e| {
        SoldrError::Other(format!(
            "failed to create replacement stdin temp file in {}: {e}",
            parent.display()
        ))
    })?;
    tmp.write_all(bytes).map_err(|e| {
        SoldrError::Other(format!("failed to write replacement stdin temp file: {e}"))
    })?;
    tmp.persist(path).map_err(|e| {
        SoldrError::Other(format!(
            "failed to replace stale stdin temp file {}: {}",
            path.display(),
            e.error
        ))
    })?;
    Ok(())
}

/// How many times to rebuild the scratch file when the directory under it is
/// reclaimed mid-operation (soldr#2006).
///
/// One retry, not a loop: a single disappearance is a reclaimed scratch root
/// and is worth surviving; a second in immediate succession means something is
/// actively deleting the tree, and spinning would hide that rather than fix it.
const STDIN_PUBLISH_ATTEMPTS: u32 = 2;

fn ensure_stdin_source_path(path: &std::path::Path, bytes: &[u8]) -> Result<bool, SoldrError> {
    let mut last_err = None;
    for _ in 0..STDIN_PUBLISH_ATTEMPTS {
        match try_publish_stdin_source(path, bytes) {
            // soldr#2006: the scratch root can be reclaimed between creating
            // the temp file and renaming it into place -- `new_in` succeeds,
            // then `persist` reports the path is gone. Scratch is reclaimable
            // by design, so a vanished directory is a condition to recover
            // from, not a reason to fail the compile.
            Err(PublishError::RootVanished) => {
                let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
                let _ = std::fs::create_dir_all(parent);
                last_err = Some(PublishError::RootVanished);
            }
            other => return other.map_err(PublishError::into_soldr_error),
        }
    }
    Err(last_err
        .unwrap_or(PublishError::RootVanished)
        .into_soldr_error())
}

/// Failure modes of a single publish attempt.
enum PublishError {
    /// The scratch directory disappeared mid-operation -- retryable.
    RootVanished,
    /// Anything else -- not retryable.
    Fatal(SoldrError),
}

impl PublishError {
    fn into_soldr_error(self) -> SoldrError {
        match self {
            PublishError::Fatal(err) => err,
            PublishError::RootVanished => SoldrError::Other(
                "the soldr scratch directory was repeatedly removed while publishing the                  stdin source file; something is deleting it concurrently (soldr#2006)"
                    .to_string(),
            ),
        }
    }
}

fn try_publish_stdin_source(path: &std::path::Path, bytes: &[u8]) -> Result<bool, PublishError> {
    use std::io::Write as _;

    match std::fs::read(path) {
        Ok(existing) => return Ok(existing == bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(PublishError::Fatal(SoldrError::Other(format!(
                "failed to read existing stdin temp file {}: {err}",
                path.display()
            ))));
        }
    }

    let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let mut tmp = kernal_api::fs::TemporaryFile::new_in(parent).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            return PublishError::RootVanished;
        }
        PublishError::Fatal(SoldrError::Other(format!(
            "failed to create stdin temp file in {}: {e}",
            parent.display()
        )))
    })?;
    tmp.write_all(bytes).map_err(|e| {
        PublishError::Fatal(SoldrError::Other(format!(
            "failed to write stdin temp file: {e}"
        )))
    })?;

    match tmp.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = err.file.close();
            let existing = std::fs::read(path).map_err(|e| {
                PublishError::Fatal(SoldrError::Other(format!(
                    "failed to read raced stdin temp file {}: {e}",
                    path.display()
                )))
            })?;
            Ok(existing == bytes)
        }
        // Windows reports the missing directory as NotFound; some layers
        // surface it as os error 3 (path) rather than 2 (file). Both mean the
        // scratch root went away under us.
        Err(err) if err.error.kind() == std::io::ErrorKind::NotFound => {
            Err(PublishError::RootVanished)
        }
        Err(err) => Err(PublishError::Fatal(SoldrError::Other(format!(
            "failed to publish stdin temp file {}: {}",
            path.display(),
            err.error
        )))),
    }
}

// Routing logic + `TargetTouchPath` live in `wrapper_target.rs` so the
// integration tests in `tests/cargo_front_door/cli_wrapper_perf.rs` can drive
// `record_target_dir_in_registry` in-process via `pub mod wrapper_target;`.
pub(crate) use crate::wrapper_target::{record_target_dir_in_registry, TargetTouchPath};

#[cfg(test)]
#[path = "wrapper_tests.rs"]
mod tests;
