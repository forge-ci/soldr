//! `soldr cc --print-widl` and `--print-dmg-tools` (soldr#5299): host programs
//! that stand in for `midl.exe` and `hdiutil` on a Linux x86_64 build host.
//!
//! The first tests seed a finished bundle and stay offline. The last one
//! fetches both published bundles and runs them; opt in with
//! `SOLDR_TEST_NETWORK=1 soldr cargo nextest run -p soldr-cli --test fetch_tools --run-ignored all -E 'test(/^cli_cross_tools::/)'`.

use crate::common;
use soldr_cli::core::{CommandEnvExt as _, EnvKey};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const WIDL: &str = "syslib/widl/13.0.0/linux-x64-gnu";
const DMG_TOOLS: &str = "syslib/libdmg-hfsplus/20261207-fa1f1561/linux-x64-gnu";

fn can_run_glibc_bundles() -> bool {
    use soldr_cli::fetch::catalogue_linux_host::{current_host_fitness, GNU_BUNDLE_HOST};
    let fit = current_host_fitness(GNU_BUNDLE_HOST).is_runnable();
    if !fit {
        eprintln!("skipping: the bundles need an x86_64 glibc Linux host");
    }
    fit
}

fn query(root: &Path, target: &str, flag: &str) -> Command {
    let mut command = common::isolated_soldr_command();
    command
        .args(["cc", "--target", target, flag])
        .env_key(EnvKey::SoldrCacheDir, root);
    command
}

fn output(mut command: Command) -> Output {
    command.output().expect("run soldr cc")
}

/// Any fetch would fail: the catalogue and the network are off.
fn offline_query(root: &Path, target: &str, flag: &str) -> Output {
    let mut command = query(root, target, flag);
    command
        .env_key(EnvKey::SoldrManifestDisable, "1")
        .env_key(EnvKey::SoldrTestNoNetwork, "1");
    output(command)
}

/// The shared helper turns the catalogue off; this query needs it.
fn fetching_query(root: &Path, target: &str, flag: &str) -> Output {
    let mut command = query(root, target, flag);
    command.env_remove_key(EnvKey::SoldrManifestDisable);
    output(command)
}

fn printed_path(output: &Output) -> PathBuf {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{}: {stderr}", output.status);
    let stdout = String::from_utf8(output.stdout.clone()).expect("UTF-8 path");
    let line = stdout.trim();
    assert!(!line.is_empty() && !line.contains('\n'), "{stdout:?}");
    PathBuf::from(line)
}

fn seed(root: &Path, bundle: &str, programs: &[&str]) -> PathBuf {
    let install = root.join("bin").join(bundle);
    let bin = install.join("package/bin");
    std::fs::create_dir_all(&bin).expect("create bundle");
    for program in programs {
        std::fs::write(bin.join(program), b"fixture").expect("write program");
    }
    std::fs::write(install.join(".complete"), b"").expect("write stamp");
    bin
}

#[test]
fn a_cached_bundle_is_printed_without_preparing_a_compiler() {
    if !can_run_glibc_bundles() {
        return;
    }
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let widl = seed(root.path(), WIDL, &["widl"]).join("widl");
    let dmg = seed(root.path(), DMG_TOOLS, &["mkfs.hfsplus", "hfsplus", "dmg"]);
    for target in ["x86_64-pc-windows-msvc", "win-arm64"] {
        let output = offline_query(root.path(), target, "--print-widl");
        assert_eq!(printed_path(&output), widl, "{target}");
    }
    for target in ["aarch64-apple-darwin", "mac-x64"] {
        let output = offline_query(root.path(), target, "--print-dmg-tools");
        assert_eq!(printed_path(&output), dmg, "{target}");
    }
}

#[test]
fn a_tool_for_another_system_is_refused_before_any_fetch() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    for (target, flag, wanted) in [
        ("aarch64-apple-darwin", "--print-widl", "Windows"),
        ("x86_64-pc-windows-msvc", "--print-dmg-tools", "Apple"),
    ] {
        let output = offline_query(root.path(), target, flag);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success() && output.stdout.is_empty());
        assert!(
            stderr.contains(flag) && stderr.contains(wanted) && stderr.contains(target),
            "{stderr}"
        );
    }
}

fn run(program: &Path, args: &[&str], cwd: &Path) {
    let output = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap_or_else(|error| panic!("run {}: {error}", program.display()));
    assert!(
        output.status.success(),
        "{} {args:?}: {}{}",
        program.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "network-touching; opt in with SOLDR_TEST_NETWORK=1 and --run-ignored all"]
fn published_bundles_compile_an_idl_and_make_a_dmg() {
    if EnvKey::SoldrTestNetwork.get_os().is_none() {
        eprintln!("skipping: SOLDR_TEST_NETWORK not set");
        return;
    }
    if !can_run_glibc_bundles() {
        return;
    }
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let work = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");

    let widl = printed_path(&fetching_query(
        root.path(),
        "x86_64-pc-windows-msvc",
        "--print-widl",
    ));
    std::fs::write(
        work.path().join("probe.idl"),
        "import \"unknwn.idl\";\n\
         [object, uuid(9b2c1d6e-3f4a-4b5c-8d7e-0123456789ab)]\n\
         interface IProbe : IUnknown { HRESULT Ping([in] int value); };\n",
    )
    .expect("write IDL");
    run(
        &widl,
        &["--win64", "-h", "-o", "probe.h", "probe.idl"],
        work.path(),
    );
    let header = std::fs::read_to_string(work.path().join("probe.h")).expect("read header");
    assert!(header.contains("IProbe"), "{header}");
    assert!(
        !root.path().join("bin").join(DMG_TOOLS).exists(),
        "asking for widl fetched the DMG tools"
    );

    let bin = printed_path(&fetching_query(
        root.path(),
        "aarch64-apple-darwin",
        "--print-dmg-tools",
    ));
    make_and_read_dmg(&bin, work.path());
}

fn make_and_read_dmg(bin: &Path, work: &Path) {
    use soldr_platform::{fs::permissions, process::test_child::link_dir};
    let tool = |name: &str| bin.join(name);
    let stage = work.join("stage");
    std::fs::create_dir_all(&stage).expect("create stage");
    std::fs::write(stage.join("program"), b"content").expect("write program");
    permissions::make_executable(&stage.join("program")).expect("chmod");
    let applications = Path::new("/Applications");
    link_dir(applications, &stage.join("Applications")).expect("symlink");
    std::fs::File::create(work.join("raw"))
        .and_then(|file| file.set_len(16 << 20))
        .expect("create raw image");

    run(&tool("mkfs.hfsplus"), &["-v", "Probe", "raw"], work);
    let links = ["--symlinks", "clone_link", "--special-modes", "no"];
    let add = [&links[..], &["raw", "addall", "stage"]].concat();
    run(&tool("hfsplus"), &add, work);
    let build = ["--compression", "bzip2", "build", "raw", "probe.dmg"];
    run(&tool("dmg"), &build, work);
    run(&tool("dmg"), &["extract", "probe.dmg", "back"], work);
    std::fs::create_dir_all(work.join("out")).expect("create out");
    run(&tool("hfsplus"), &["back", "extractall", "/", "out"], work);

    let out = work.join("out");
    assert_eq!(std::fs::read(out.join("program")).unwrap(), b"content");
    let mode = permissions::mode(&out.join("program")).expect("read mode");
    assert_eq!(mode & 0o777, 0o755);
    assert_eq!(
        std::fs::read_link(out.join("Applications")).unwrap(),
        applications
    );
}
