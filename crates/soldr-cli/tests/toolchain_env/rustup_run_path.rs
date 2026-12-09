use std::path::Path;
use std::time::Duration;

use crate::common::{isolated_soldr_command, write_fake_script};

#[test]
fn explicit_rustup_run_prioritizes_the_requested_toolchain() {
    if soldr_platform::host::facts::os() == soldr_platform::host::facts::HostOs::Windows {
        return;
    }
    let rustup = soldr_cli::fetch::discover_rustup(&soldr_cli::core::SoldrPaths::new().unwrap())
        .expect("the Rust test toolchain needs rustup");
    let fixture = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = fixture.path();
    let chosen = root.join("chosen");
    let chosen_bin = chosen.join("bin");
    let ambient_bin = root.join("ambient");
    let compiler = concat!("rust", "c");
    std::fs::create_dir_all(&chosen_bin).unwrap();
    std::fs::create_dir_all(chosen.join("lib")).unwrap();
    std::fs::create_dir_all(&ambient_bin).unwrap();
    for bin in [&chosen_bin, &ambient_bin] {
        write_fake_script(&bin.join(compiler), "#!/bin/sh\nexit 0\n");
    }
    let inherited = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths(
        std::iter::once(ambient_bin.clone()).chain(std::env::split_paths(&inherited)),
    )
    .unwrap();
    let invoke = |args: &[&str]| {
        soldr_platform::wait::output_for(
            isolated_soldr_command()
                .args(args)
                .env("SOLDR_TEST_RUSTUP_BIN", &rustup)
                .env("SOLDR_BROKER_AUTOSPAWN", "0")
                .env("SOLDR_CACHE_DIR", root.join("soldr"))
                .env("RUSTUP_HOME", root.join("rustup"))
                .env("CARGO_HOME", root.join("fresh-cargo"))
                .env("PATH", &path),
            Duration::from_secs(15),
        )
        .unwrap()
    };
    let link = invoke(&[
        "rustup",
        "toolchain",
        "link",
        "ci-nightly",
        chosen.to_str().unwrap(),
    ]);
    assert!(
        link.status.success(),
        "{}",
        String::from_utf8_lossy(&link.stderr)
    );

    let program = r#"command -v "$1"; printf '%s\n' "${PATH%%:*}""#;
    let run = invoke(&[
        "rustup",
        "run",
        "ci-nightly",
        "sh",
        "-c",
        program,
        "sh",
        compiler,
    ]);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let stdout = String::from_utf8(run.stdout).unwrap();
    let mut paths = stdout.lines().map(Path::new);
    let expected = chosen_bin.canonicalize().unwrap();
    assert_eq!(
        paths.next().unwrap().canonicalize().unwrap(),
        expected.join(compiler)
    );
    assert_eq!(paths.next().unwrap().canonicalize().unwrap(), expected);

    let missing = invoke(&["rustup", "run", "ci-toolchain-absent", "sh", "-c", "exit 0"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("ci-toolchain-absent"));
}
