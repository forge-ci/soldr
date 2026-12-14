//! soldr#4308: `SOLDR_SCOPE` isolates every writable path, and
//! `SOLDR_TOOLCHAIN_LOWER` is a read-only toolchain source.
//!
//! Two scopes share one `SOLDR_CACHE_DIR`, one `HOME` and one read-only lower.
//! Each runs `soldr toolchain install` (served from the lower) and a cargo
//! front-door command. Afterwards no file may be reachable from both scope
//! roots, the lower must hash identically, no symlink inside a scope root may
//! point outside it, and nothing may land in the shared `HOME`.
//!
//! Windows returns early: the fake toolchain is a `#!/bin/sh` script and the
//! read-only lower relies on Unix permission bits -- a runtime
//! `soldr-platform` fact check, never `#[cfg(unix)]` (soldr#3284).

use crate::common::*;
use soldr_cli::core::CommandEnvExt as _;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

const CHANNEL: &str = "1.98.1";

fn is_windows() -> bool {
    soldr_platform::host::facts::os() == soldr_platform::host::facts::HostOs::Windows
}

/// A lower holding a stamped `<channel>` toolchain with `rustc` and `cargo`
/// components and the host `rust-std`.
fn seed_lower(lower: &Path) {
    let toolchain = lower.join("toolchains").join(CHANNEL);
    let rustlib = toolchain.join("lib").join("rustlib");
    fs::create_dir_all(rustlib.join("x86_64-unknown-linux-gnu").join("lib"))
        .expect("create lower rustlib");
    fs::create_dir_all(toolchain.join("bin")).expect("create lower bin");
    fs::write(toolchain.join("bin").join("rustc"), "lower rustc\n").expect("seed rustc");
    fs::write(
        rustlib.join("components"),
        "cargo-x86_64-unknown-linux-gnu\nrustc-x86_64-unknown-linux-gnu\n\
         rust-std-x86_64-unknown-linux-gnu\n",
    )
    .expect("seed components");
    fs::write(toolchain.join(".soldr-toolchain-complete"), "ok\n").expect("seed stamp");
}

fn set_tree_read_only(root: &Path, read_only: bool) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let meta = fs::symlink_metadata(&path).expect("stat lower entry");
        if meta.is_dir() {
            for entry in fs::read_dir(&path).expect("read lower dir") {
                stack.push(entry.expect("lower entry").path());
            }
        }
        let mut perms = meta.permissions();
        perms.set_readonly(read_only);
        fs::set_permissions(&path, perms).expect("chmod lower entry");
    }
}

fn hash_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let meta = fs::symlink_metadata(&path).expect("stat entry");
        let rel = path.strip_prefix(root).expect("under root").to_path_buf();
        if meta.is_dir() {
            out.insert(rel, b"<dir>".to_vec());
            for entry in fs::read_dir(&path).expect("read dir") {
                stack.push(entry.expect("entry").path());
            }
        } else if meta.file_type().is_symlink() {
            let target = fs::read_link(&path).expect("read link");
            out.insert(rel, target.to_string_lossy().as_bytes().to_vec());
        } else {
            out.insert(rel, fs::read(&path).expect("read file"));
        }
    }
    out
}

/// Every entry under `root`: canonical paths of regular files, plus every
/// symlink with its resolved target.
fn walk(root: &Path) -> (BTreeSet<PathBuf>, Vec<(PathBuf, PathBuf)>) {
    let mut files = BTreeSet::new();
    let mut links = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&path).expect("read link");
            let resolved = path.parent().expect("link parent").join(&target);
            links.push((path.clone(), resolved.clone()));
            if let Ok(canonical) = fs::canonicalize(&resolved) {
                if canonical.is_file() {
                    files.insert(canonical);
                }
            }
        } else if meta.is_dir() {
            for entry in fs::read_dir(&path).expect("read dir") {
                stack.push(entry.expect("entry").path());
            }
        } else {
            files.insert(fs::canonicalize(&path).expect("canonicalize file"));
        }
    }
    (files, links)
}

struct Fixture {
    home: PathBuf,
    base: PathBuf,
    lower: PathBuf,
    workspace: PathBuf,
    cargo: PathBuf,
    rustc: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = unique_temp_dir("scope-home");
        let base = unique_temp_dir("scope-base");
        let lower = unique_temp_dir("scope-lower");
        let workspace = unique_temp_dir("scope-workspace");
        let tools = unique_temp_dir("scope-tools");
        let (cargo, rustc, _) = install_fake_version_toolchain(&tools, &tools.join("tool.log"));
        fs::write(
            workspace.join("rust-toolchain.toml"),
            format!("[toolchain]\nchannel = \"{CHANNEL}\"\n"),
        )
        .expect("write toolchain pin");
        seed_lower(&lower);
        Self {
            home,
            base,
            lower,
            workspace,
            cargo,
            rustc,
        }
    }

    fn soldr(&self, scope: &str, args: &[&str]) -> Output {
        self.soldr_command(scope, args).output().expect("run soldr")
    }

    fn soldr_command(&self, scope: &str, args: &[&str]) -> std::process::Command {
        let mut command = isolated_soldr_command();
        command
            .args(args)
            .current_dir(&self.workspace)
            .env_key(soldr_cli::core::EnvKey::Home, &self.home)
            .env_key(soldr_cli::core::EnvKey::Userprofile, &self.home)
            .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &self.base)
            .env_key(soldr_cli::core::EnvKey::SoldrScope, scope)
            .env_key(soldr_cli::core::EnvKey::SoldrToolchainLower, &self.lower)
            .env_key(soldr_cli::core::EnvKey::SoldrRealCargo, &self.cargo)
            .env_key(soldr_cli::core::EnvKey::SoldrRealRustc, &self.rustc)
            .env_key(
                soldr_cli::core::EnvKey::SoldrTestForbidToolchainInstall,
                "1",
            )
            .env_key(soldr_cli::core::EnvKey::Path, isolated_test_path())
            .env_remove_key(soldr_cli::core::EnvKey::CargoHome)
            .env_remove_key(soldr_cli::core::EnvKey::RustupHome)
            .env_remove_key(soldr_cli::core::EnvKey::RustupToolchain)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrTestRustupBin);
        command
    }
}

fn assert_success(output: &Output, what: &str) {
    assert!(
        output.status.success(),
        "{what} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn two_scopes_share_nothing_writable_and_never_touch_the_lower() {
    if is_windows() {
        return;
    }
    let fixture = Fixture::new();
    set_tree_read_only(&fixture.lower, true);
    let lower_before = hash_tree(&fixture.lower);

    for scope in ["scope-a", "scope-b"] {
        let install = fixture.soldr(scope, &["toolchain", "install"]);
        assert_success(&install, &format!("toolchain install as {scope}"));
        let build = fixture.soldr(scope, &["--no-cache", "cargo", "--version"]);
        assert_success(&build, &format!("cargo --version as {scope}"));
    }

    let lower_after = hash_tree(&fixture.lower);
    set_tree_read_only(&fixture.lower, false);
    assert_eq!(
        lower_before, lower_after,
        "the read-only lower was modified"
    );

    let root_a = fixture.base.join("scopes").join("scope-a");
    let root_b = fixture.base.join("scopes").join("scope-b");
    assert!(root_a.is_dir(), "scope A root {root_a:?} was not created");
    assert!(root_b.is_dir(), "scope B root {root_b:?} was not created");

    let base_entries: Vec<_> = fs::read_dir(&fixture.base)
        .expect("read base")
        .map(|entry| entry.expect("base entry").file_name())
        .filter(|name| name != "scopes")
        .collect();
    assert!(
        base_entries.is_empty(),
        "scoped runs wrote outside <root>/scopes/: {base_entries:?}"
    );
    assert!(
        !fixture.home.join(".soldr").exists(),
        "scoped runs wrote under the shared HOME's ~/.soldr"
    );

    let (files_a, links_a) = walk(&root_a);
    let (files_b, links_b) = walk(&root_b);
    assert!(!files_a.is_empty(), "scope A wrote no state");
    assert!(!files_b.is_empty(), "scope B wrote no state");
    let shared: Vec<_> = files_a.intersection(&files_b).collect();
    assert!(
        shared.is_empty(),
        "files reachable from both scopes: {shared:?}"
    );

    assert_links_stay_home(&fixture.lower, &[(&root_a, &links_a), (&root_b, &links_b)]);
}

/// Every link in a scope root is relative and resolves under that root or the
/// shared read-only lower, and the lower's stamped toolchain is mounted.
fn assert_links_stay_home(lower: &Path, scopes: &[(&PathBuf, &Vec<(PathBuf, PathBuf)>)]) {
    let canonical_lower = fs::canonicalize(lower).expect("canonical lower");
    for (root, links) in scopes {
        let canonical_root = fs::canonicalize(root).expect("canonical root");
        let mounted = canonical_root
            .join("rustup")
            .join("toolchains")
            .join(CHANNEL);
        assert!(
            links
                .iter()
                .any(|(link, _)| fs::canonicalize(link.parent().unwrap())
                    .unwrap()
                    .join(link.file_name().unwrap())
                    == mounted),
            "lower toolchain not mounted in {root:?}: {links:?}"
        );
        for (link, resolved) in *links {
            assert!(
                fs::read_link(link).expect("read link").is_relative(),
                "symlink {link:?} has an absolute target"
            );
            let target = fs::canonicalize(resolved).unwrap_or_else(|_| resolved.clone());
            assert!(
                target.starts_with(&canonical_root) || target.starts_with(&canonical_lower),
                "symlink {link:?} points outside its scope root and the lower: {target:?}"
            );
        }
    }
}

/// soldr#4308 RED: `soldr shims` as two scopes over one shared root and a
/// read-only lower. Fails on `main`, where `SOLDR_SCOPE` does nothing and both
/// runs write the same unscoped tree.
#[test]
fn two_scopes_over_a_read_only_lower_share_no_state() {
    if is_windows() {
        return;
    }
    let fixture = Fixture::new();
    let lower_before = hash_tree(&fixture.lower);
    set_tree_read_only(&fixture.lower, true);

    for scope in ["a", "b"] {
        let output = fixture.soldr(scope, &["shims", "--json"]);
        assert_success(&output, &format!("soldr shims as {scope}"));
    }

    set_tree_read_only(&fixture.lower, false);
    assert_eq!(
        lower_before,
        hash_tree(&fixture.lower),
        "the read-only lower was modified"
    );

    let root_a = fixture.base.join("scopes").join("a");
    let root_b = fixture.base.join("scopes").join("b");
    let (files_a, links_a) = walk(&root_a);
    let (files_b, links_b) = walk(&root_b);
    assert!(
        !files_a.is_empty(),
        "scope a wrote nothing under {root_a:?}"
    );
    assert!(
        !files_b.is_empty(),
        "scope b wrote nothing under {root_b:?}"
    );
    let shared: Vec<_> = files_a.intersection(&files_b).collect();
    assert!(
        shared.is_empty(),
        "files reachable from both scopes: {shared:?}"
    );
    for entry in fs::read_dir(&fixture.base).expect("read base") {
        let name = entry.expect("base entry").file_name();
        assert_eq!(name, "scopes", "unscoped state leaked into the shared root");
    }
    assert_links_stay_home(&fixture.lower, &[(&root_a, &links_a), (&root_b, &links_b)]);
}

#[test]
fn missing_component_in_read_only_lower_is_a_typed_error() {
    if is_windows() {
        return;
    }
    let fixture = Fixture::new();
    fs::write(
        fixture.workspace.join("rust-toolchain.toml"),
        format!("[toolchain]\nchannel = \"{CHANNEL}\"\ncomponents = [\"clippy\"]\n"),
    )
    .expect("write toolchain pin");
    set_tree_read_only(&fixture.lower, true);
    let output = fixture.soldr("scope-a", &["toolchain", "prepare"]);
    set_tree_read_only(&fixture.lower, false);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "prepare should fail: {stderr}");
    assert!(
        stderr.contains("read-only toolchain lower") && stderr.contains("clippy"),
        "expected the typed read-only-lower error, got:\n{stderr}"
    );
    assert!(
        !stderr.contains("test tripwire"),
        "soldr reached rustup instead of failing with the typed error:\n{stderr}"
    );
}

/// soldr#4308: a stamped hit in `SOLDR_TOOLCHAIN_LOWER` resolves the
/// toolchain with zero network attempts. Every proxy variable points at a
/// local listener that counts connections; any HTTP(S) request soldr makes
/// (manifest, rustup, bundle download) would land there.
#[test]
fn lower_hit_makes_zero_network_attempts() {
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    if is_windows() {
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy listener");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let proxy = format!("http://{}", listener.local_addr().expect("proxy addr"));
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let counter = {
        let hits = Arc::clone(&hits);
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok(_) => {
                        hits.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                }
            }
        })
    };

    let fixture = Fixture::new();
    set_tree_read_only(&fixture.lower, true);
    let mut outputs = Vec::new();
    for args in [
        &["toolchain", "install"][..],
        &["--no-cache", "cargo", "--version"][..],
    ] {
        let output = fixture
            .soldr_command("scope-a", args)
            .env_key(soldr_cli::core::EnvKey::HttpProxy, &proxy)
            .env_key(soldr_cli::core::EnvKey::HttpsProxy, &proxy)
            .env_key(soldr_cli::core::EnvKey::AllProxy, &proxy)
            .env_key(soldr_cli::core::EnvKey::HttpProxyLower, &proxy)
            .env_key(soldr_cli::core::EnvKey::HttpsProxyLower, &proxy)
            .env_key(soldr_cli::core::EnvKey::AllProxyLower, &proxy)
            .env_remove_key(soldr_cli::core::EnvKey::NoProxy)
            .env_remove_key(soldr_cli::core::EnvKey::NoProxyLower)
            .output()
            .expect("run soldr");
        assert_success(&output, &format!("{args:?} over a lower hit"));
        outputs.push(output);
    }
    set_tree_read_only(&fixture.lower, false);
    stop.store(true, Ordering::SeqCst);
    counter.join().expect("join proxy counter");

    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "soldr made network attempts despite a stamped lower hit; stderr:\n{}",
        outputs
            .iter()
            .map(|o| String::from_utf8_lossy(&o.stderr).into_owned())
            .collect::<Vec<_>>()
            .join("\n---\n")
    );
}

fn seed_lower_build_tools(fixture: &Fixture) {
    // Seed stamped managed LLVM in the read-only lower (both exec + host-libs markers).
    let dummy_paths = soldr_cli::core::SoldrPaths::with_root(fixture.base.clone());
    let llvm_leaf = soldr_cli::fetch::managed_llvm_install_dir(&dummy_paths)
        .file_name()
        .expect("llvm leaf")
        .to_os_string();
    let lower_llvm = fixture.lower.join(&llvm_leaf);
    let lower_llvm_bin = lower_llvm.join("hardlinked").join("bin");
    fs::create_dir_all(&lower_llvm_bin).expect("create lower llvm bin");
    let fake_clang = lower_llvm_bin.join("clang");
    fs::write(&fake_clang, "#!/bin/sh\nexit 0\n").expect("seed lower clang");
    soldr_platform::fs::permissions::make_executable(&fake_clang).expect("chmod lower clang");
    fs::write(lower_llvm.join(".complete"), "exec-bits-v1\nhost-libs-v1\n")
        .expect("seed lower llvm stamp");

    // Seed stamped cmake and ninja bundles in the read-only lower.
    let host = soldr_cli::fetch::cmake_tools::current_host_triple();
    if let Some(slug) = soldr_cli::fetch::cmake_tools::host_slug_for(host) {
        for (tool, version) in [
            (
                "cmake",
                soldr_cli::fetch::cmake_tools::MANAGED_CMAKE_VERSION,
            ),
            (
                "ninja",
                soldr_cli::fetch::cmake_tools::MANAGED_NINJA_VERSION,
            ),
        ] {
            let install = fixture
                .lower
                .join("syslib")
                .join(tool)
                .join(version)
                .join(slug);
            let pkg = install.join("package");
            let exe = if tool == "cmake" {
                soldr_cli::fetch::cmake_tools::cmake_exe(&pkg)
            } else {
                soldr_cli::fetch::cmake_tools::ninja_exe(&pkg)
            };
            fs::create_dir_all(exe.parent().expect("tool bin parent")).expect("create tool bin");
            fs::write(&exe, "#!/bin/sh\nexit 0\n").expect("seed tool exe");
            soldr_platform::fs::permissions::make_executable(&exe).expect("chmod tool exe");
            fs::write(install.join(".complete"), "ok\n").expect("seed tool stamp");
        }
    }
}

/// soldr#4319: when `SOLDR_TOOLCHAIN_LOWER` provides the stamped toolchain and
/// every build tool the build needs (managed LLVM, cmake, ninja), both
/// `soldr toolchain prepare` and `soldr cargo build` make zero network
/// attempts (never reaching `catalogue_transport` / `manifest_lookup`).
#[test]
fn build_and_prepare_with_complete_lower_make_zero_network_attempts() {
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    if is_windows() {
        return;
    }

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind origin listener");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let origin = format!("http://{}", listener.local_addr().expect("origin addr"));
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let counter = {
        let hits = Arc::clone(&hits);
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let _ = std::io::Write::write_all(
                            &mut stream,
                            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                }
            }
        })
    };

    let fixture = Fixture::new();
    fs::write(
        fixture.workspace.join("Cargo.toml"),
        "[package]\nname = \"offline-demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write Cargo.toml");
    fs::write(
        fixture.workspace.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"cmake\"\nversion = \"0.1.54\"\n",
    )
    .expect("write Cargo.lock");
    seed_lower_build_tools(&fixture);

    let target_dir = fixture.workspace.join("target");
    let target_dir_arg = target_dir.to_string_lossy().into_owned();
    let build_args = [
        "--no-cache",
        "cargo",
        "build",
        "--target-dir",
        &target_dir_arg,
    ];
    set_tree_read_only(&fixture.lower, true);
    let mut outputs = Vec::new();
    for args in [&["toolchain", "prepare"][..], &build_args[..]] {
        let output = fixture
            .soldr_command("scope-offline", args)
            .env_key(soldr_cli::core::EnvKey::SoldrToolchainOrigin, &origin)
            .env_key(soldr_cli::core::EnvKey::HttpProxy, &origin)
            .env_key(soldr_cli::core::EnvKey::HttpsProxy, &origin)
            .env_key(soldr_cli::core::EnvKey::AllProxy, &origin)
            .env_key(soldr_cli::core::EnvKey::HttpProxyLower, &origin)
            .env_key(soldr_cli::core::EnvKey::HttpsProxyLower, &origin)
            .env_key(soldr_cli::core::EnvKey::AllProxyLower, &origin)
            .env_remove_key(soldr_cli::core::EnvKey::Cmake)
            .env_remove_key(soldr_cli::core::EnvKey::CmakeGenerator)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrUseSystemCmake)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrLlvmDir)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrLinker)
            .env_remove_key(soldr_cli::core::EnvKey::NoProxy)
            .env_remove_key(soldr_cli::core::EnvKey::NoProxyLower)
            .output()
            .expect("run soldr");
        assert_success(&output, &format!("{args:?} over complete lower"));
        outputs.push(output);
    }
    set_tree_read_only(&fixture.lower, false);
    stop.store(true, Ordering::SeqCst);
    counter.join().expect("join origin counter");

    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "soldr#4319: expected 0 network attempts when SOLDR_TOOLCHAIN_LOWER provides \
         toolchain + LLVM + cmake/ninja; stderr:\n{}",
        outputs
            .iter()
            .map(|o| String::from_utf8_lossy(&o.stderr).into_owned())
            .collect::<Vec<_>>()
            .join("\n---\n")
    );
}
