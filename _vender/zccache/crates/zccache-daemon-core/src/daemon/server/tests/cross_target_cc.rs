//! zccache#2275 bug 1: a cc-rs compile of registry sources into `OUT_DIR`.
//!
//! cc-rs runs the compiler from the package directory (a registry checkout
//! with no `.git`) and writes the object under the build script's `OUT_DIR`,
//! with `-I$OUT_DIR/...` for generated headers. Two target directories must
//! share the object; before the fix the key named each target's `OUT_DIR`
//! and every fresh `CARGO_TARGET_DIR` missed (libdbus-sys, 47 misses).
//!
//! soldr#3860 extends the same sharing to the shapes Soldr actually sends:
//! `ZCCACHE_WORKTREE_ROOT` set on every compile, a build script that copies
//! its C sources into `OUT_DIR` and compiles them there (openssl-src), and
//! `-D` values that carry the `OUT_DIR` path without embedding it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::super::*;
use super::CacheDirEnvGuard;

struct Target {
    out_dir: PathBuf,
}

fn registry(parent: &Path) -> PathBuf {
    let package = parent.join("registry/src/index/libdemo-sys-0.2.7");
    std::fs::create_dir_all(package.join("vendor")).unwrap();
    std::fs::write(
        package.join("vendor/unit.c"),
        "#include \"config.h\"\nconst char *where(void) { return __FILE__; }\n\
         int value(void) { return DEMO_VALUE; }\n",
    )
    .unwrap();
    package
}

fn target(parent: &Path, name: &str, value: u32) -> Target {
    let out_dir = parent
        .join(name)
        .join("debug/build/libdemo-sys-0123456789abcdef/out");
    std::fs::create_dir_all(out_dir.join("include")).unwrap();
    std::fs::write(
        out_dir.join("include/config.h"),
        format!("#define DEMO_VALUE {value}\n"),
    )
    .unwrap();
    Target { out_dir }
}

fn cc_rs_args(package: &Path, target: &Target, extra: &[String]) -> Vec<String> {
    let mut args = vec![
        "-O0".to_string(),
        "-ffunction-sections".to_string(),
        "-fPIC".to_string(),
        "-g".to_string(),
        format!("-I{}", target.out_dir.join("include").display()),
        format!("-I{}", package.join("vendor").display()),
    ];
    args.extend(extra.iter().cloned());
    args.extend([
        "-o".to_string(),
        target
            .out_dir
            .join("0123abcd-unit.o")
            .to_string_lossy()
            .into_owned(),
        "-c".to_string(),
        package.join("vendor/unit.c").to_string_lossy().into_owned(),
    ]);
    args
}

/// One compile through `handle_compile_ephemeral`; returns `cached`.
async fn run(
    state: &std::sync::Arc<SharedState>,
    cc: &Path,
    cwd: &Path,
    out_dir: &Path,
    args: Vec<String>,
    worktree_root: Option<&Path>,
) -> bool {
    let mut env = vec![
        ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
        (
            "OUT_DIR".to_string(),
            out_dir.to_string_lossy().into_owned(),
        ),
    ];
    if let Some(root) = worktree_root {
        env.push((
            "ZCCACHE_WORKTREE_ROOT".to_string(),
            root.to_string_lossy().into_owned(),
        ));
    }
    let response = handle_compile_ephemeral(
        state,
        std::process::id(),
        cwd,
        cc,
        &args,
        cwd,
        Some(env),
        Vec::new(),
    )
    .await;
    let cached = match response {
        Response::CompileResult {
            exit_code,
            cached,
            stderr,
            ..
        } => {
            assert_eq!(
                exit_code,
                0,
                "compile into {} failed: {}",
                out_dir.display(),
                String::from_utf8_lossy(&stderr)
            );
            cached
        }
        other => panic!("expected CompileResult, got {other:?}"),
    };
    assert!(
        pending_writes::await_all(&state.pending_cache_writes, Duration::from_secs(30)).await,
        "the artifact must publish"
    );
    cached
}

async fn compile(
    state: &std::sync::Arc<SharedState>,
    cc: &Path,
    package: &Path,
    target: &Target,
    extra: &[String],
) -> bool {
    compile_with_root(state, cc, package, target, extra, None).await
}

async fn compile_with_root(
    state: &std::sync::Arc<SharedState>,
    cc: &Path,
    package: &Path,
    target: &Target,
    extra: &[String],
    worktree_root: Option<&Path>,
) -> bool {
    run(
        state,
        cc,
        package,
        &target.out_dir,
        cc_rs_args(package, target, extra),
        worktree_root,
    )
    .await
}

fn file_names(file: &Path, path: &Path) -> bool {
    let bytes = std::fs::read(file).unwrap();
    let needle = path.to_string_lossy();
    bytes
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

fn object_names(target: &Target, path: &Path) -> bool {
    file_names(&target.out_dir.join("0123abcd-unit.o"), path)
}

/// A daemon bound to a private cache under `tmp`, plus the host gcc.
fn server(tmp: &Path) -> Option<(DaemonServer, crate::core::NormalizedPath)> {
    let Some(cc) = crate::test_support::find_on_path("gcc") else {
        eprintln!("skipping: gcc is not on PATH");
        return None;
    };
    let cache_root: crate::core::NormalizedPath = tmp.join("zccache-cache").into();
    let server =
        DaemonServer::bind_with_cache_dir(&crate::ipc::unique_test_endpoint(), &cache_root)
            .unwrap();
    Some((server, cc))
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn cc_rs_registry_compile_hits_in_a_second_target_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let _env_lock = CacheDirEnvGuard::lock();
    let Some((server, cc)) = server(tmp.path()) else {
        return;
    };
    let cc = cc.as_path();
    let package = registry(tmp.path());
    let first = target(tmp.path(), "lokr-target", 7);
    let second = target(tmp.path(), "scratch/fresh-target-longer", 7);

    assert!(!compile(&server.state, cc, &package, &first, &[]).await);
    assert!(
        compile(&server.state, cc, &package, &second, &[]).await,
        "the same registry unit compiled into a second target dir must hit"
    );
    assert!(
        !object_names(&second, &first.out_dir),
        "the restored object must not name the first target dir"
    );

    // A different generated header is a different input: it must miss.
    let third = target(tmp.path(), "third-target", 8);
    assert!(!compile(&server.state, cc, &package, &third, &[]).await);

    // An OUT_DIR baked into the object through a define is never shared:
    // the object proves it embeds the path, so it is stored per OUT_DIR.
    let embed = |target: &Target| {
        vec![
            format!("-DDEMO_OUT=\"{}\"", target.out_dir.to_string_lossy()),
            "-include".to_string(),
            target
                .out_dir
                .join("include/embed.h")
                .to_string_lossy()
                .into_owned(),
        ]
    };
    let fourth = target(tmp.path(), "fourth-target", 7);
    let fifth = target(tmp.path(), "fifth-target", 7);
    for t in [&fourth, &fifth] {
        std::fs::write(
            t.out_dir.join("include/embed.h"),
            "static const char *demo_out __attribute__((used)) = DEMO_OUT;\n",
        )
        .unwrap();
    }
    assert!(!compile(&server.state, cc, &package, &fourth, &embed(&fourth)).await);
    assert!(
        !compile(&server.state, cc, &package, &fifth, &embed(&fifth)).await,
        "a define the object embeds must not be shared"
    );
    assert!(object_names(&fifth, &fifth.out_dir));
    assert!(!object_names(&fifth, &fourth.out_dir));
    // Same OUT_DIR again: the exact entry serves it.
    assert!(
        compile(&server.state, cc, &package, &fifth, &embed(&fifth)).await,
        "an embedding unit still hits in its own OUT_DIR"
    );
    assert!(object_names(&fifth, &fifth.out_dir));
}

/// soldr#3860 cause 1: Soldr sets `ZCCACHE_WORKTREE_ROOT` on every compile.
/// The registry compile must still key relative to `OUT_DIR`.
#[cfg(target_os = "linux")]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn cc_rs_registry_compile_hits_with_an_explicit_worktree_root() {
    let tmp = tempfile::tempdir().unwrap();
    let _env_lock = CacheDirEnvGuard::lock();
    let Some((server, cc)) = server(tmp.path()) else {
        return;
    };
    let cc = cc.as_path();
    let package = registry(tmp.path());
    let first = target(tmp.path(), "lokr-target", 7);
    let second = target(tmp.path(), "scratch/fresh-target-longer", 7);
    let root = Some(package.as_path());

    assert!(!compile_with_root(&server.state, cc, &package, &first, &[], root).await);
    assert!(
        compile_with_root(&server.state, cc, &package, &second, &[], root).await,
        "an explicit ZCCACHE_WORKTREE_ROOT must not re-key a registry unit per target dir"
    );
    assert!(!object_names(&second, &first.out_dir));
}

/// A build script that copies its C source into `OUT_DIR` and compiles it
/// there, with both target dirs inside the worktree root (openssl-src's
/// shape, and a first-party build.rs that stages sources).
fn staged_out_dir(root: &Path, target_name: &str) -> PathBuf {
    let out_dir = root
        .join(target_name)
        .join("debug/build/demo-c-0123456789abcdef/out");
    let src = out_dir.join("build/src");
    std::fs::create_dir_all(src.join("include")).unwrap();
    std::fs::write(src.join("include/demo.h"), "#define DEMO_VALUE 3\n").unwrap();
    std::fs::write(
        src.join("staged.c"),
        "#include \"demo.h\"\nconst char *where(void) { return __FILE__; }\n\
         int value(void) { return DEMO_VALUE; }\n",
    )
    .unwrap();
    out_dir
}

fn staged_args(out_dir: &Path, extra: &[String], object: &str) -> Vec<String> {
    let mut args = vec![
        "-O0".to_string(),
        "-g".to_string(),
        "-fPIC".to_string(),
        format!("-I{}", out_dir.join("build/src/include").display()),
    ];
    args.extend(extra.iter().cloned());
    args.extend([
        "-o".to_string(),
        object.to_string(),
        "-c".to_string(),
        "staged.c".to_string(),
    ]);
    args
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn source_staged_in_out_dir_hits_in_a_second_in_tree_target_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let _env_lock = CacheDirEnvGuard::lock();
    let Some((server, cc)) = server(tmp.path()) else {
        return;
    };
    let cc = cc.as_path();
    let root = tmp.path().join("ws");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    let first = staged_out_dir(&root, "tA");
    let second = staged_out_dir(&root, "target/fresh-longer");

    for (out_dir, expect_hit) in [(&first, false), (&second, true)] {
        let cwd = out_dir.join("build/src");
        let args = staged_args(out_dir, &[], "staged.o");
        let hit = run(&server.state, cc, &cwd, out_dir, args, Some(&root)).await;
        assert_eq!(hit, expect_hit, "compile in {}", out_dir.display());
    }
    let object = second.join("build/src/staged.o");
    assert!(
        !file_names(&object, &first),
        "object names the first OUT_DIR"
    );
    assert!(
        !file_names(&object, &second),
        "object names its own OUT_DIR"
    );
}

/// soldr#3860 cause 2: openssl passes `-DENGINESDIR="<OUT_DIR>/..."` to every
/// compile, but only a couple of objects embed it. The rest share; the one
/// that embeds it misses and names its own `OUT_DIR`.
#[cfg(target_os = "linux")]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn out_dir_define_is_shared_only_by_objects_that_omit_it() {
    let tmp = tempfile::tempdir().unwrap();
    let _env_lock = CacheDirEnvGuard::lock();
    let Some((server, cc)) = server(tmp.path()) else {
        return;
    };
    let cc = cc.as_path();
    let root = tmp.path().join("ws");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    let first = staged_out_dir(&root, "tA");
    let second = staged_out_dir(&tmp.path().join("elsewhere"), "fresh-target");
    for out_dir in [&first, &second] {
        let src = out_dir.join("build/src");
        for index in 0..20 {
            let body = if index == 7 {
                "const char *dir(void) { return DIR; }\n".to_string()
            } else {
                format!("int unit_{index}(void) {{ return {index}; }}\n")
            };
            std::fs::write(src.join(format!("u{index}.c")), body).unwrap();
        }
    }
    let first_hits = compile_units(&server.state, cc, &first, &root).await;
    assert!(first_hits.iter().all(|hit| !hit));
    let hits = compile_units(&server.state, cc, &second, &root).await;
    let expected: Vec<bool> = (0..20).map(|index| index != 7).collect();
    assert_eq!(hits, expected, "19 hits; u7 embeds DIR and must miss");
    let embedding = second.join("build/src/u7.o");
    assert!(
        file_names(&embedding, &second),
        "u7.o must name its own OUT_DIR"
    );
    assert!(!file_names(&embedding, &first));
}

/// Compile `u0.c`..`u19.c` in `out_dir`, each with `-DDIR="<OUT_DIR>/x"`.
async fn compile_units(
    state: &std::sync::Arc<SharedState>,
    cc: &Path,
    out_dir: &Path,
    root: &Path,
) -> Vec<bool> {
    let cwd = out_dir.join("build/src");
    let define = format!("-DDIR=\"{}/x\"", out_dir.display());
    let mut hits = Vec::new();
    for index in 0..20 {
        // openssl's shape: `-MMD` folds every argument, the define included,
        // into the depfile contract.
        let extra = [
            define.clone(),
            "-MMD".to_string(),
            "-MF".to_string(),
            format!("u{index}.d"),
        ];
        let mut args = staged_args(out_dir, &extra, &format!("u{index}.o"));
        *args.last_mut().unwrap() = format!("u{index}.c");
        hits.push(run(state, cc, &cwd, out_dir, args, Some(root)).await);
    }
    hits
}

/// soldr#4979: OpenSSL perlasm generates lowercase `.s` files staged in
/// `OUT_DIR` and compiles them without `-MMD` (`$CC $CFLAGS -c -o foo.o foo.s`).
/// Because GCC/Clang skips the C preprocessor on `.s`, injecting `-MMD -MF` +
/// `-H` previously produced no depfile, setting `has_computed = true` and
/// causing every subsequent build across target dirs to miss with
/// `input_fingerprint_mismatch`.
#[cfg(target_os = "linux")]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn plain_assembly_staged_in_out_dir_hits_across_target_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let _env_lock = CacheDirEnvGuard::lock();
    let Some((server, cc)) = server(tmp.path()) else {
        return;
    };
    let cc = cc.as_path();
    let root = tmp.path().join("ws");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    let first = staged_out_dir(&root, "tA");
    let second = staged_out_dir(&root, "target/fresh-longer");
    let asm = ".text\n.globl perlasm_demo\nperlasm_demo:\n\tret\n";
    for out_dir in [&first, &second] {
        let src = out_dir.join("build/src");
        std::fs::write(src.join("perlasm_demo.s"), asm).unwrap();
    }

    for (out_dir, expect_hit) in [(&first, false), (&second, true)] {
        let cwd = out_dir.join("build/src");
        let args = vec![
            "-fPIC".to_string(),
            "-O3".to_string(),
            "-c".to_string(),
            "-o".to_string(),
            "perlasm_demo.o".to_string(),
            "perlasm_demo.s".to_string(),
        ];
        let hit = run(&server.state, cc, &cwd, out_dir, args, Some(&root)).await;
        assert_eq!(
            hit,
            expect_hit,
            "lowercase .s compile in {} must match expected cache verdict",
            out_dir.display()
        );
    }
}

/// soldr#4979 safety: a `.s` file containing an assembler `.include` directive
/// must fail closed (`has_computed = true`) so edits to included assembly
/// fragments can never serve stale objects.
#[cfg(target_os = "linux")]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn plain_assembly_with_dot_include_fails_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let _env_lock = CacheDirEnvGuard::lock();
    let Some((server, cc)) = server(tmp.path()) else {
        return;
    };
    let cc = cc.as_path();
    let root = tmp.path().join("ws");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    let first = staged_out_dir(&root, "tA");
    let second = staged_out_dir(&root, "tB");
    for out_dir in [&first, &second] {
        let src = out_dir.join("build/src");
        std::fs::write(src.join("frag.inc"), ".nop\n").unwrap();
        std::fs::write(
            src.join("with_inc.s"),
            ".text\n.globl inc_demo\ninc_demo:\n\t.include \"frag.inc\"\n\tret\n",
        )
        .unwrap();
    }

    for out_dir in [&first, &second] {
        let cwd = out_dir.join("build/src");
        let args = vec![
            "-fPIC".to_string(),
            "-c".to_string(),
            "-o".to_string(),
            "with_inc.o".to_string(),
            "with_inc.s".to_string(),
        ];
        let hit = run(&server.state, cc, &cwd, out_dir, args, Some(&root)).await;
        assert!(
            !hit,
            ".s file with .include directive must fail closed in {}",
            out_dir.display()
        );
    }
}
