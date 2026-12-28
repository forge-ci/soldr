//! Best-effort compiler-unit observations for `soldr ci-test` (#2869).
//!
//! The compiler request arrives here over the existing protobuf SESSION wire.
//! This module only writes a local, explicitly requested JSONL artifact; it
//! never affects Cargo's freshness decision or the compiler result.

use crate::compiler_command::CompilerCommand;
use crate::daemon::protocol::CompileRequest;
use crate::line_appender::{reopening_sink, LineAppender};
use kernal_api::hash::Sha256Hasher;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;
use zccache::compiler::CompilerFamily;

use crate::core::{NormalizedPath, CI_TEST_REPORT_PATH_ENV_VAR, CI_TEST_STAGE_ENV_VAR};

/// One writer for every report file, so records never interleave (soldr#5255).
static REPORT_WRITER: OnceLock<Option<LineAppender>> = OnceLock::new();

/// How long a compile reply waits for its record to reach a stalled disk.
const REPORT_WAIT: Duration = Duration::from_secs(10);

fn writer() -> Option<&'static LineAppender> {
    REPORT_WRITER
        .get_or_init(|| LineAppender::start("soldr-ci-report", reopening_sink()).ok())
        .as_ref()
}

/// Write out queued records before the daemon exits.
pub(crate) async fn flush() {
    if let Some(Some(writer)) = REPORT_WRITER.get() {
        writer.flush().await;
    }
}

#[derive(Serialize)]
struct Event {
    schema_version: u32,
    stage: String,
    cache_outcome: i32,
    identity: Identity,
}

#[derive(Serialize)]
struct Identity {
    digest: String,
    compiler: String,
    crate_name: Option<String>,
    crate_types: Vec<String>,
    target: Option<String>,
    source: Option<String>,
    cfg: Vec<String>,
    codegen: Vec<String>,
    cargo_features: Vec<String>,
    rustflags: Option<String>,
}

/// The request details needed after zccache has consumed the request body.
pub(crate) struct PreparedReport {
    path: PathBuf,
    stage: String,
    identity: Identity,
}

/// Capture a report's semantic identity before the compiler service consumes
/// the request's owned stdin/environment payload.
pub(crate) fn prepare(request: &CompileRequest) -> Option<PreparedReport> {
    let env = |name: &str| {
        request
            .env
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    };
    let path = env(CI_TEST_REPORT_PATH_ENV_VAR)?;
    Some(PreparedReport {
        path: PathBuf::from(path),
        stage: env(CI_TEST_STAGE_ENV_VAR)
            .cloned()
            .unwrap_or_else(|| "unknown".into()),
        identity: normalized_identity(request),
    })
}

/// Append one observation. Diagnostics are deliberately suppressed: a report
/// must not turn a passing compiler invocation into a failed build.
pub(crate) async fn record(
    report: PreparedReport,
    cache_outcome: crate::daemon::protocol::CacheOutcome,
) {
    let event = Event {
        schema_version: 1,
        stage: report.stage,
        cache_outcome: cache_outcome.to_wire(),
        identity: report.identity,
    };
    let Ok(mut line) = serde_json::to_vec(&event) else {
        return;
    };
    line.push(b'\n');
    // Compiler replies can complete concurrently while ci-test overlaps its
    // stable and Dylint branches, so the whole JSONL record goes to the single
    // writer as one line. Wait for it: ci-test reads the report after Cargo.
    if let Some(writer) = writer() {
        writer
            .append_and_wait(&report.path, line, REPORT_WAIT)
            .await;
    }
}

fn normalized_identity(request: &CompileRequest) -> Identity {
    let (compiler, crate_name, crate_types, target, source, cfg, codegen) =
        match CompilerCommand::classify(&request.args) {
            Some(CompilerCommand::Cxx {
                compiler,
                family,
                args,
            }) => {
                let (target, source, cfg, codegen) = extract_c_identity_fields(family, args);
                (
                    compiler.to_string(),
                    None,
                    Vec::new(),
                    target,
                    source,
                    cfg,
                    codegen,
                )
            }
            Some(CompilerCommand::Rustc { compiler, args })
            | Some(CompilerCommand::NestedDriver {
                driver: compiler,
                args,
                ..
            }) => {
                let values = |flag: &str| flag_values(args, flag);
                (
                    compiler.to_string(),
                    values("--crate-name").into_iter().next(),
                    values("--crate-type"),
                    values("--target").into_iter().next(),
                    args.iter().find(|arg| arg.ends_with(".rs")).cloned(),
                    values("--cfg"),
                    values("-C"),
                )
            }
            None => (
                String::new(),
                None,
                Vec::new(),
                None,
                None,
                Vec::new(),
                Vec::new(),
            ),
        };
    let mut cargo_features: Vec<String> = request
        .env
        .iter()
        .filter(|(key, _)| key.starts_with("CARGO_FEATURE_"))
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    cargo_features.sort();
    let rustflags = request
        .env
        .iter()
        .find(|(key, _)| key == "CARGO_ENCODED_RUSTFLAGS" || key == "RUSTFLAGS")
        .map(|(_, value)| value.clone());
    let normalized_compiler = NormalizedPath::new(Path::new(&compiler));
    let normalized_source = source.as_deref().map(|s| NormalizedPath::new(Path::new(s)));
    let normalized_cwd = NormalizedPath::new(Path::new(&request.cwd));
    let mut hasher = Sha256Hasher::new();
    normalized_compiler.hash_into_sha256(&mut hasher);
    hasher.update([0]);
    for field in [
        crate_name.as_deref().unwrap_or_default(),
        &crate_types.join(","),
        target.as_deref().unwrap_or_default(),
    ] {
        hasher.update(field.as_bytes());
        hasher.update([0]);
    }
    if let Some(ref src) = normalized_source {
        src.hash_into_sha256(&mut hasher);
    }
    hasher.update([0]);
    for field in [
        cfg.join(","),
        codegen.join(","),
        cargo_features.join(","),
        rustflags.clone().unwrap_or_default(),
    ] {
        hasher.update(field.as_bytes());
        hasher.update([0]);
    }
    normalized_cwd.hash_into_sha256(&mut hasher);
    hasher.update([0]);
    Identity {
        digest: hasher.finalize().to_hex(),
        compiler,
        crate_name,
        crate_types,
        target,
        source,
        cfg,
        codegen,
        cargo_features,
        rustflags,
    }
}

const C_SOURCE_EXTENSIONS: &[&str] = &["c", "cc", "cpp", "cxx", "c++", "s", "m", "mm"];

fn is_c_source_path(arg: &str) -> bool {
    Path::new(arg)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            C_SOURCE_EXTENSIONS
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
}

/// Separate-value flags whose following argument is an output/depfile/search
/// path or non-semantic option rather than an input source file.
fn c_flag_consumes_ignored_value(flag: &str) -> bool {
    matches!(
        flag,
        "-o" | "-MF"
            | "-MT"
            | "-MQ"
            | "-MJ"
            | "-aux-info"
            | "-dumpbase"
            | "-dumpbase-ext"
            | "-dumpdir"
            | "-include"
            | "-imacros"
            | "-include-pch"
            | "-I"
            | "-isystem"
            | "-iquote"
            | "-idirafter"
            | "-iprefix"
            | "-iwithprefix"
            | "-iwithprefixbefore"
            | "-isysroot"
            | "--sysroot"
            | "-L"
            | "-F"
            | "-B"
            | "-T"
            | "-u"
            | "-e"
            | "-l"
            | "-wrapper"
            | "-specs"
            | "-param"
            | "--param"
            | "-Xpreprocessor"
            | "-Xassembler"
            | "-Xlinker"
            | "-Xclang"
            | "-arch"
            | "-framework"
            | "-filelist"
            | "-serialize-diagnostics"
    )
}

#[derive(Default)]
struct CIdentityAcc {
    target: Option<String>,
    sources: Vec<String>,
    saw_stdin_source: bool,
    cfg: Vec<String>,
    codegen: Vec<String>,
}

impl CIdentityAcc {
    /// Handle an MSVC `/`-prefixed argument; returns the number of argv slots
    /// consumed (`1` or `2`).
    fn consume_msvc_slash_arg(&mut self, rest: &str, arg: &str, next: Option<&String>) -> usize {
        if matches!(
            rest,
            "Fo" | "Fd" | "Fe" | "Fi" | "Fa" | "Fp" | "I" | "FI" | "FU" | "imsvc" | "external:I"
        ) {
            return 2;
        }
        if is_msvc_attached_ignored_flag(rest) {
            return 1;
        }
        if matches!(rest, "Tc" | "Tp") {
            if let Some(path) = next {
                self.sources.push(path.clone());
            }
            return 2;
        }
        if let Some(path) = rest.strip_prefix("Tc").or_else(|| rest.strip_prefix("Tp")) {
            if !path.is_empty() {
                self.sources.push(path.to_string());
                return 1;
            }
        }
        if let Some(step) = self.consume_msvc_semantic_flag(rest, arg, next) {
            return step;
        }
        if is_c_source_path(arg) {
            self.sources.push(arg.to_string());
        }
        1
    }

    fn consume_msvc_semantic_flag(
        &mut self,
        rest: &str,
        arg: &str,
        next: Option<&String>,
    ) -> Option<usize> {
        if rest == "D" || rest == "U" {
            if let Some(val) = next {
                self.cfg.push(format!("-{rest}{val}"));
            }
            return Some(2);
        }
        if let Some(val) = rest.strip_prefix('D') {
            self.cfg.push(format!("-D{val}"));
            return Some(1);
        }
        if let Some(val) = rest.strip_prefix('U') {
            self.cfg.push(format!("-U{val}"));
            return Some(1);
        }
        if rest.starts_with("std:") {
            self.cfg.push(arg.to_string());
            return Some(1);
        }
        if is_msvc_codegen_flag(rest) {
            self.codegen.push(arg.to_string());
            return Some(1);
        }
        None
    }

    /// Handle a GCC/Clang-style argument (also accepted by `clang-cl`); returns
    /// the number of argv slots consumed (`1` or `2`).
    fn consume_gnu_arg(&mut self, arg: &str, next: Option<&String>) -> usize {
        if c_flag_consumes_ignored_value(arg) {
            return 2;
        }
        if let Some(step) = self.consume_gnu_cfg_or_target(arg, next) {
            return step;
        }
        if arg == "-mllvm" {
            if let Some(val) = next {
                self.codegen.push(format!("-mllvm={val}"));
            }
            return 2;
        }
        if is_gnu_codegen_flag(arg) {
            self.codegen.push(arg.to_string());
            return 1;
        }
        if arg == "-" {
            self.saw_stdin_source = true;
        } else if !arg.starts_with('-') && is_c_source_path(arg) {
            self.sources.push(arg.to_string());
        }
        1
    }

    fn consume_gnu_cfg_or_target(&mut self, arg: &str, next: Option<&String>) -> Option<usize> {
        if arg == "-x" {
            if let Some(lang) = next {
                self.cfg.push(format!("-x={lang}"));
            }
            return Some(2);
        }
        if let Some(lang) = arg.strip_prefix("-x").filter(|s| !s.is_empty()) {
            self.cfg.push(format!("-x={lang}"));
            return Some(1);
        }
        if arg == "-target" || arg == "--target" {
            if let Some(val) = next {
                self.target = Some(val.clone());
            }
            return Some(2);
        }
        if let Some(val) = arg
            .strip_prefix("--target=")
            .or_else(|| arg.strip_prefix("-target="))
        {
            self.target = Some(val.to_string());
            return Some(1);
        }
        if arg == "-D" || arg == "-U" {
            if let Some(val) = next {
                self.cfg.push(format!("{arg}{val}"));
            }
            return Some(2);
        }
        if arg.starts_with("-D")
            || arg.starts_with("-U")
            || arg.starts_with("-std=")
            || arg.starts_with("--std=")
        {
            self.cfg.push(arg.to_string());
            return Some(1);
        }
        None
    }

    fn finish(mut self) -> (Option<String>, Option<String>, Vec<String>, Vec<String>) {
        self.cfg.sort();
        self.cfg.dedup();
        self.codegen.sort();
        self.codegen.dedup();
        let source = if !self.sources.is_empty() {
            Some(self.sources.join(","))
        } else if self.saw_stdin_source {
            Some("-".into())
        } else {
            None
        };
        (self.target, source, self.cfg, self.codegen)
    }
}

fn is_msvc_attached_ignored_flag(rest: &str) -> bool {
    const PREFIXES: &[&str] = &["Fo", "Fd", "Fe", "Fi", "Fa", "Fp", "FI", "FU", "I"];
    PREFIXES.iter().any(|prefix| rest.starts_with(prefix))
}

fn is_msvc_codegen_flag(rest: &str) -> bool {
    rest.starts_with('O')
        || rest.starts_with('Z')
        || rest.starts_with('M')
        || rest.starts_with('G')
        || rest.starts_with("arch:")
}

fn is_gnu_codegen_flag(arg: &str) -> bool {
    arg.starts_with("-O") || arg.starts_with("-g") || arg.starts_with("-f") || arg.starts_with("-m")
}

/// Extract semantic C/C++/ASM identity fields while ignoring output/depfile
/// paths (`-o`, `-MF`, `-MT`, `-MQ`, `/Fo`, ...) so relocating the same
/// translation unit across target directories yields the same digest.
fn extract_c_identity_fields(
    family: CompilerFamily,
    args: &[String],
) -> (Option<String>, Option<String>, Vec<String>, Vec<String>) {
    let mut acc = CIdentityAcc::default();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let next = args.get(index + 1);
        let step = if family == CompilerFamily::Msvc {
            if let Some(rest) = arg.strip_prefix('/') {
                acc.consume_msvc_slash_arg(rest, arg, next)
            } else {
                acc.consume_gnu_arg(arg, next)
            }
        } else {
            acc.consume_gnu_arg(arg, next)
        };
        index += step;
    }
    acc.finish()
}

fn flag_values(args: &[String], flag: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut index = 0;
    while index < args.len() {
        if args[index] == flag {
            if let Some(value) = args.get(index + 1) {
                values.push(value.clone());
            }
            index += 2;
        } else if let Some(value) = args[index].strip_prefix(&format!("{flag}=")) {
            values.push(value.to_string());
            index += 1;
        } else {
            index += 1;
        }
    }
    values.sort();
    values.dedup();
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_excludes_output_location_but_keeps_semantic_flags() {
        let request = CompileRequest {
            args: vec![
                "rustc".into(),
                "--crate-name".into(),
                "one".into(),
                "src/lib.rs".into(),
                "--out-dir".into(),
                "target/a".into(),
                "-C".into(),
                "opt-level=2".into(),
            ],
            cwd: "/repo".into(),
            env: vec![],
            stdin: vec![],
            lifecycle: None,
            ipc_busy_retries: 0,
        };
        let mut relocated = request.clone();
        relocated.args[5] = "target/b".into();
        assert_eq!(
            normalized_identity(&request).digest,
            normalized_identity(&relocated).digest
        );
        relocated.args[7] = "opt-level=3".into();
        assert_ne!(
            normalized_identity(&request).digest,
            normalized_identity(&relocated).digest
        );
    }

    #[kernal_api::rt::tokio::test(
        crate = "kernal_api::rt::tokio",
        flavor = "multi_thread",
        worker_threads = 4
    )]
    async fn concurrent_compiler_replies_leave_parseable_jsonl_records() {
        let directory = kernal_api::fs::TemporaryDirectory::new().expect("report directory");
        let path = directory.path().join("events.jsonl");
        let mut threads = Vec::new();
        for index in 0..64 {
            let path = path.clone();
            threads.push(kernal_api::rt::tokio::spawn(async move {
                let request = CompileRequest {
                    args: vec![
                        "rustc".into(),
                        "--crate-name".into(),
                        format!("crate_{index}"),
                        "src/lib.rs".into(),
                    ],
                    cwd: "/repo".into(),
                    env: vec![
                        (
                            CI_TEST_REPORT_PATH_ENV_VAR.into(),
                            path.display().to_string(),
                        ),
                        (CI_TEST_STAGE_ENV_VAR.into(), format!("stage-{index}")),
                    ],
                    stdin: vec![],
                    lifecycle: None,
                    ipc_busy_retries: 0,
                };
                record(
                    prepare(&request).expect("prepared report"),
                    crate::daemon::protocol::CacheOutcome::from_wire(index),
                )
                .await;
            }));
        }
        for thread in threads {
            thread.await.expect("compiler reply task");
        }

        let contents = std::fs::read_to_string(path).expect("compiler report");
        let lines: Vec<_> = contents.lines().collect();
        assert_eq!(lines.len(), 64);
        for line in lines {
            serde_json::from_str::<serde_json::Value>(line)
                .unwrap_or_else(|error| panic!("invalid concurrent JSONL record: {error}: {line}"));
        }
    }

    fn cc_request(args: &[&str]) -> CompileRequest {
        CompileRequest {
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
            cwd: "/repo/libgit2-sys".into(),
            env: vec![
                ("CARGO_FEATURE_HTTPS".into(), "1".into()),
                ("RUSTFLAGS".into(), "-Clinker=dylint-link".into()),
            ],
            stdin: vec![],
            lifecycle: None,
            ipc_busy_retries: 0,
        }
    }

    #[test]
    fn c_units_with_different_sources_produce_distinct_identities() {
        let a = cc_request(&[
            "/usr/bin/cc",
            "-O2",
            "-ffunction-sections",
            "-fPIC",
            "-m64",
            "-DFOO=1",
            "-c",
            "src/a.c",
            "-o",
            "target/dir1/a.o",
        ]);
        let b = cc_request(&[
            "/usr/bin/cc",
            "-O2",
            "-ffunction-sections",
            "-fPIC",
            "-m64",
            "-DFOO=1",
            "-c",
            "src/b.c",
            "-o",
            "target/dir1/b.o",
        ]);

        let id_a = normalized_identity(&a);
        let id_b = normalized_identity(&b);
        assert_eq!(id_a.source.as_deref(), Some("src/a.c"));
        assert_eq!(id_b.source.as_deref(), Some("src/b.c"));
        assert_ne!(id_a.digest, id_b.digest);
    }

    #[test]
    fn c_identity_ignores_output_and_depfile_paths_when_relocated() {
        let base = cc_request(&[
            "/usr/bin/cc",
            "-O2",
            "-g",
            "-std=c11",
            "-DFOO=1",
            "-UDEBUG",
            "-fPIC",
            "-m64",
            "-target",
            "x86_64-unknown-linux-gnu",
            "-I",
            "include/fake.c",
            "-isystem",
            "sys/fake.c",
            "-include",
            "forced/header.c",
            "-L",
            "libs/fake.c",
            "-MD",
            "-MF",
            "target/dir1/a.d",
            "-MT",
            "target/dir1/a.o",
            "-MQ",
            "target/dir1/a.o",
            "-o",
            "target/dir1/a.o",
            "-c",
            "src/a.c",
        ]);
        let relocated = cc_request(&[
            "/usr/bin/cc",
            "-O2",
            "-g",
            "-std=c11",
            "-D",
            "FOO=1",
            "-U",
            "DEBUG",
            "-fPIC",
            "-m64",
            "--target=x86_64-unknown-linux-gnu",
            "-I",
            "include/fake.c",
            "-isystem",
            "sys/fake.c",
            "-include",
            "forced/header.c",
            "-L",
            "libs/fake.c",
            "-MD",
            "-MF",
            "target/dir2/a.d",
            "-MT",
            "target/dir2/a.o",
            "-MQ",
            "target/dir2/a.o",
            "-o",
            "target/dir2/a.o",
            "-c",
            "src/a.c",
        ]);

        let id_base = normalized_identity(&base);
        let id_relocated = normalized_identity(&relocated);
        assert_eq!(id_base.source.as_deref(), Some("src/a.c"));
        assert_eq!(id_base.target.as_deref(), Some("x86_64-unknown-linux-gnu"));
        assert_eq!(
            id_base.digest, id_relocated.digest,
            "relocating -o / -MF / -MT / -MQ across target dirs must preserve the digest"
        );
    }

    #[test]
    fn c_identity_distinguishes_semantic_flags_and_asm_units() {
        let base = normalized_identity(&cc_request(&[
            "/usr/bin/cc",
            "-O2",
            "-g",
            "-std=c11",
            "-DFOO=1",
            "-UDEBUG",
            "-fPIC",
            "-m64",
            "-target",
            "x86_64-unknown-linux-gnu",
            "-o",
            "target/dir1/a.o",
            "-c",
            "src/a.c",
        ]));

        let opt_o0 = cc_request(&[
            "/usr/bin/cc",
            "-O0",
            "-g",
            "-std=c11",
            "-DFOO=1",
            "-UDEBUG",
            "-fPIC",
            "-m64",
            "-target",
            "x86_64-unknown-linux-gnu",
            "-o",
            "target/dir1/a.o",
            "-c",
            "src/a.c",
        ]);
        assert_ne!(base.digest, normalized_identity(&opt_o0).digest);

        let def_two = cc_request(&[
            "/usr/bin/cc",
            "-O2",
            "-g",
            "-std=c11",
            "-DFOO=2",
            "-UDEBUG",
            "-fPIC",
            "-m64",
            "-target",
            "x86_64-unknown-linux-gnu",
            "-o",
            "target/dir1/a.o",
            "-c",
            "src/a.c",
        ]);
        assert_ne!(base.digest, normalized_identity(&def_two).digest);

        let debug_off = cc_request(&[
            "/usr/bin/cc",
            "-O2",
            "-g0",
            "-std=c11",
            "-DFOO=1",
            "-UDEBUG",
            "-fPIC",
            "-m64",
            "-target",
            "x86_64-unknown-linux-gnu",
            "-o",
            "target/dir1/a.o",
            "-c",
            "src/a.c",
        ]);
        assert_ne!(base.digest, normalized_identity(&debug_off).digest);

        let asm_unit = cc_request(&[
            "/usr/bin/cc",
            "-x",
            "assembler-with-cpp",
            "-O2",
            "-c",
            "asm/aes.S",
            "-o",
            "target/dir1/aes.o",
        ]);
        let id_asm = normalized_identity(&asm_unit);
        assert_eq!(id_asm.source.as_deref(), Some("asm/aes.S"));
        assert!(id_asm
            .cfg
            .iter()
            .any(|flag| flag == "-x=assembler-with-cpp"));
        assert_ne!(base.digest, id_asm.digest);
    }

    #[test]
    fn c_identity_handles_cpp_msvc_stdin_probes_and_keeps_clippy_on_rustc_path() {
        let cpp = cc_request(&[
            "/usr/bin/clang++",
            "-std=c++20",
            "-O2",
            "-c",
            "src/engine.cpp",
            "-o",
            "target/a/engine.o",
        ]);
        let id_cpp = normalized_identity(&cpp);
        assert_eq!(id_cpp.source.as_deref(), Some("src/engine.cpp"));
        assert!(id_cpp.cfg.iter().any(|flag| flag == "-std=c++20"));

        let msvc_a = cc_request(&[
            r"C:\MSVC\bin\cl.exe",
            "/c",
            "/O2",
            "/DFOO=1",
            "/Fotarget\\dir1\\foo.obj",
            r"src\foo.c",
        ]);
        let msvc_relocated = cc_request(&[
            r"C:\MSVC\bin\cl.exe",
            "/c",
            "/O2",
            "/D",
            "FOO=1",
            "/Fotarget\\dir2\\foo.obj",
            r"src\foo.c",
        ]);
        let msvc_od = cc_request(&[
            r"C:\MSVC\bin\cl.exe",
            "/c",
            "/Od",
            "/DFOO=1",
            "/Fotarget\\dir1\\foo.obj",
            r"src\foo.c",
        ]);
        let id_msvc_a = normalized_identity(&msvc_a);
        assert_eq!(id_msvc_a.source.as_deref(), Some(r"src\foo.c"));
        assert_eq!(
            id_msvc_a.digest,
            normalized_identity(&msvc_relocated).digest
        );
        assert_ne!(id_msvc_a.digest, normalized_identity(&msvc_od).digest);

        let stdin_probe = cc_request(&["/usr/bin/cc", "-x", "c", "-E", "-"]);
        let id_probe = normalized_identity(&stdin_probe);
        assert_eq!(id_probe.source.as_deref(), Some("-"));
        assert!(id_probe.cfg.iter().any(|flag| flag == "-x=c"));

        let clippy = CompileRequest {
            args: vec![
                "clippy-driver".into(),
                "rustc".into(),
                "--crate-name".into(),
                "demo".into(),
                "--crate-type".into(),
                "lib".into(),
                "src/lib.rs".into(),
            ],
            cwd: "/repo".into(),
            env: vec![],
            stdin: vec![],
            lifecycle: None,
            ipc_busy_retries: 0,
        };
        let id_clippy = normalized_identity(&clippy);
        assert_eq!(id_clippy.crate_name.as_deref(), Some("demo"));
        assert_eq!(id_clippy.source.as_deref(), Some("src/lib.rs"));
    }
}
