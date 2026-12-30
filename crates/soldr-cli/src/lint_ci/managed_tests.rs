//! Fleet launcher regressions for #5939.
use super::analyze;

fn rejects(path: &str, text: &str) -> bool {
    let file = super::scan::scan_text(path.into(), text);
    super::analyze_files(&[file])
        .findings
        .iter()
        .any(|hit| hit.rule == "managed-build-defaults")
}

#[test]
fn managed_pins_and_bypasses_5939() {
    for (path, line) in [
        ("action.yml", "env: {SOLDR_JOBS: 3}"),
        (
            "ci.yml",
            "jobs:\n  run:\n    env:\n      SOLDR_NATIVE_CACHE: 'false'",
        ),
        (
            "ci.yml",
            "steps:\n  - run: echo \"CARGO_BUILD_JOBS=$N\" >> \"$GITHUB_ENV\"",
        ),
        (
            "ci.yml",
            "steps:\n  - run: soldr build --jobs=${{ inputs.cores }}",
        ),
        ("ci.yml", "with:\n  native-cache: false"),
        ("lint.sh", "env ZCCACHE_FRONTEND_JOBS=adaptive soldr lint"),
        ("lint.sh", "RUSTFLAGS='-Z threads=8' soldr cargo check"),
        ("lint.sh", "soldr rustc --jobs-frontend=3 input.rs"),
        ("lint.sh", "env SOLDR_CACHE_ENABLED=off soldr build"),
        ("lint.sh", "soldr cargo build -j\"$(nproc)\""),
        ("lint.sh", "soldr cargo build --config 'build.jobs = 5'"),
        ("lint.sh", "soldr cargo nextest run -j1"),
        (
            "lint.sh",
            "soldr cargo nextest run --test-threads 1 -E 'all()'",
        ),
        ("lint.sh", "bash -c 'soldr build --jobs 8'"),
        ("lint.ps1", "$env:SOLDR_JOBS = $env:NUMBER_OF_PROCESSORS"),
        ("lint.py", "env['CARGO_BUILD_JOBS']=str(os.cpu_count())"),
        ("lint.py", "env.setdefault('SOLDR_JOBS', str(n))"),
        ("lint.py", "cmd = ['soldr', 'cargo', 'build', f'-j{n}']"),
        (
            "lint.py",
            "cmd = ['soldr', 'cargo', 'test', '--', '--test-threads=1']",
        ),
        (
            "lint.py",
            "subprocess.run(['soldr', 'build', '--no-cache'])",
        ),
        ("Dockerfile", "ENV ZCCACHE_MAX_PARALLEL_COMPILES=6"),
        (".cargo/config.toml", "build.rustc-wrapper = ''"),
        (
            ".cargo/config.toml",
            "[env]\nSOLDR_CACHE_ENABLED = { value = '0', force = true }",
        ),
        (".cargo/config.toml", "[alias]\nb = ['build', '--jobs=16']"),
        (
            ".cargo/config.toml",
            "[build]\nrustflags = [\n'-Zthreads=1',\n]",
        ),
    ] {
        assert!(rejects(path, line), "{path} {line}");
    }
}

#[test]
fn managed_controls_and_lookalikes_5939() {
    for (path,line) in [
        ("ci.yml", "name: soldr --no-cache cargo build"),
        ("ci.yml", "env:\n  MY_CARGO_BUILD_JOBS: 1\n  SOLDR_NATIVE_CACHE: true"),
        ("ci.yml", "with:\n  cache: false\n  target-cache: false"),
        ("lint.sh", "unset CARGO_BUILD_JOBS SOLDR_JOBS; env -u ZCCACHE_DISABLE soldr build"),
        ("lint.sh", "echo 'soldr build -j1'; rg ZCCACHE_DISABLE=1"),
        ("lint.sh", "export RUSTC_WRAPPER=soldr; ZCCACHE_DISABLE=off soldr --no-cache-states build"),
        ("lint.sh", "uv pip install --no-cache soldr; docker build --no-cache .; make -j2"),
        ("lint.sh", "soldr cargo run -- --jobs 1"),
        ("lint.sh", "soldr cargo test --test shared -- --test-threads=1"),
        ("lint.sh", "soldr cargo nextest run -E 'test(shared)' --test-threads 1"),
        ("lint.sh", "soldr cargo nextest run -j8"),
        ("lint.sh", "# soldr-lint-ci: allow managed-build-defaults -- negative control\nsoldr --no-cache build"),
        ("lint.py", "env.pop('CARGO_BUILD_JOBS', None)\nprint('soldr build --jobs 1')"),
        ("lint.py", "jobs = os.cpu_count()\nif env['SOLDR_JOBS'] == '2': pass"),
        (".config/nextest.toml", "[test-groups.db]\nmax-threads = 1"),
        (".cargo/config.toml", "[alias]\njobs = 'build'\n[build]\nrustc-wrapper = 'soldr'"),
    ] {
        assert!(!rejects(path,line), "{path} {line}");
    }
}

#[test]
fn managed_defaults_5939() {
    let cases = [
        (
            ".github/workflows/build.yml",
            "env:\n  CARGO_BUILD_JOBS: ${{ matrix.cpu }}",
        ),
        (
            ".github/actions/check/action.yml",
            "runs:\n  steps:\n    - run: soldr cargo build -j4",
        ),
        (
            "ci/build.py",
            "subprocess.run(['soldr', 'cargo', 'check', '--jobs', str(cpu)])",
        ),
        ("scripts/build.sh", "export SOLDR_JOBS=$(nproc)"),
        ("bosn.toml", "cmd = 'env ZCCACHE_DISABLE=1 soldr build'"),
        ("Makefile", "\tsoldr --no-cache cargo check"),
        (".cargo/config.toml", "[build]\njobs = -1"),
        (
            ".cargo/config",
            "[target.'cfg(unix)']\nrustflags = ['-Z', 'threads=8']",
        ),
        ("lint", "RUSTC_WRAPPER='' soldr cargo check"),
        ("test", "soldr cargo test -- --test-threads=1"),
        (
            ".config/nextest.toml",
            "[profile.default]\ntest-threads = 1",
        ),
    ];
    let mut missed = Vec::new();
    for (path, text) in cases {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let file = dir.path().join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
        if analyze(dir.path()).ok {
            missed.push(path);
        }
    }
    assert!(missed.is_empty(), "missed {missed:?}");
}
