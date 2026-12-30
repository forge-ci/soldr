//! Fleet launcher regressions for #5939.
use super::analyze;
use soldr_core::core::env::EnvKey;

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
        (
            "lint.py",
            "env.setdefault(EnvKey.CARGO_BUILD_JOBS.value, '2')",
        ),
        ("lint.py", "env.set_key(EnvKey.SOLDR_JOBS, '4')"),
        ("Makefile", "\t@soldr --no-cache cargo build"),
        ("Makefile", "\t$(SOLDR) build -j2"),
        ("lint.sh", "uv run soldr build -- --jobs 4"),
        (
            "lint.py",
            "env.update({'KEEP':'yes', 'SOLDR_CACHE_ENABLED': '0'})",
        ),
        ("lint.py", "env.update(CARGO_BUILD_JOBS=str(n))"),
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
        (
            "lint.sh",
            "soldr rustc -Zunstable-options --jobs-frontend=3 --print cfg",
        ),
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
    let disable = EnvKey::ZccacheDisable.name();
    for (path, line) in [
        ("ci.yml", "matrix:\n  CARGO_BUILD_JOBS: [1,2]"),
        ("ci.yml", "outputs:\n  SOLDR_JOBS: ${{ steps.x.outputs.limit }}"),
        ("lint.sh", "RUST_TEST_THREADS=1 soldr cargo test --test shared"),
        ("ci.yml", "name: soldr --no-cache cargo build"),
        ("ci.yml", "env:\n  MY_CARGO_BUILD_JOBS: 1\n  SOLDR_NATIVE_CACHE: true"),
        ("ci.yml", "with:\n  cache: false\n  target-cache: false"),
        ("lint.sh", &format!("unset CARGO_BUILD_JOBS SOLDR_JOBS; env -u {disable} soldr build")),
        ("lint.sh", &format!("echo 'soldr build -j1'; rg {disable}=1")),
        ("lint.sh", &format!("export RUSTC_WRAPPER=soldr; {disable}=off soldr --no-cache-states build")),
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
    let disable = EnvKey::ZccacheDisable.name();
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
        ("bosn.toml", &format!("cmd = 'env {disable}=1 soldr build'")),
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

const FOLLOWUP_CASES: &[(&str, &str, bool)] = &[
    ("ci.sh", "soldr cargo nextest run --build-jobs \"$N\"", true),
    (
        "ci.sh",
        "soldr cargo nextest run --build-jobs=1 -E 'test(x)'",
        true,
    ),
    ("ci.sh", "soldr cargo nextest run --no-capture", true),
    ("ci.sh", "soldr cargo nextest run -- --nocapture", true),
    (
        "ci.sh",
        "soldr cargo nextest run --filterset 'all()' --test-threads=1",
        true,
    ),
    (
        "ci.sh",
        "soldr cargo nextest run --profile ci --test-threads=1",
        true,
    ),
    (
        "ci.sh",
        "soldr cargo nextest run --filterset 'test(shared)' --test-threads=1",
        false,
    ),
    (
        "ci.sh",
        "soldr cargo nextest run shared --no-capture",
        false,
    ),
    (
        "ci.sh",
        "soldr cargo nextest run --test-threads 1 shared",
        false,
    ),
    (
        "ci.sh",
        "soldr cargo test shared -- --test-threads=1",
        false,
    ),
    ("ci.sh", "soldr cargo test -- --nocapture", false),
    (
        "ci.sh",
        "soldr cargo build --config 'build.rustflags=[\"-Zthreads=1\"]'",
        true,
    ),
    (
        "ci.sh",
        "soldr cargo build --config 'build.rustc-wrapper=\"\"'",
        true,
    ),
    (
        "ci.sh",
        "soldr cargo build --config \"build.jobs=$N\"",
        true,
    ),
    (
        "ci.sh",
        "soldr cargo build --config 'build.jobs_hint=1'",
        false,
    ),
    (
        "ci.sh",
        "printf 'SOLDR_NATIVE_CACHE=0\\n' >> \"$GITHUB_ENV\"",
        true,
    ),
    (
        "ci.sh",
        "printf \"RUST_TEST_THREADS=1\\n\" >> \"$GITHUB_ENV\"",
        true,
    ),
    (
        "ci.sh",
        "printf 'SOLDR_NATIVE_CACHE=%s\\n' 0 >> \"$GITHUB_ENV\"",
        true,
    ),
    ("ci.sh", "printf 'SOLDR_NATIVE_CACHE=0\\n'", false),
    ("Dockerfile", "ENV CARGO_BUILD_JOBS 1", true),
    ("Dockerfile", "ENV SOLDR_NATIVE_CACHE 0", true),
    (
        "ci.yml",
        "env:\n  SOLDR_NATIVE_CACHE: ${{ matrix.apple && '0' || '1' }}",
        true,
    ),
    (
        "ci.yml",
        "env:\n  SOLDR_NATIVE_CACHE: ${{ matrix.apple == '0' && '1' || 'true' }}",
        false,
    ),
    (
        "ci.sh",
        "cmd=(\n soldr build\n --jobs 1\n --no-cache\n)\n\"${cmd[@]}\"",
        true,
    ),
    (
        "ci.sh",
        "cmd=(\n soldr build\n --jobs 1\n)\necho \"${cmd[@]}\"",
        false,
    ),
    (
        "bosn.toml",
        "[linux]\ncmd = \"\"\"\nsoldr build --jobs 1\n\"\"\"",
        true,
    ),
    ("ci.py", "print({'SOLDR_JOBS':'parallelism'})", false),
    ("ci.py", "metadata = {'SOLDR_JOBS':'1'}", false),
    (
        "ci.py",
        "config: dict[str,str] = {'SOLDR_JOBS':'1'}\nsubprocess.run(cmd,env=config)",
        true,
    ),
    (
        "ci.py",
        "env: dict[str,str] = {'SOLDR_NATIVE_CACHE':'0'}",
        true,
    ),
    (
        "ci.py",
        "subprocess.run(cmd,env=dict(os.environ,SOLDR_JOBS='1'))",
        true,
    ),
];

#[test]
fn managed_followup_5939() {
    let mut failures = Vec::new();
    for &(path, text, deny) in FOLLOWUP_CASES {
        if rejects(path, text) != deny {
            failures.push(text);
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn managed_locations_5939() {
    for (path,text,lines) in [
        ("bosn.toml","[a]\n# soldr-lint-ci: allow managed-build-defaults -- control\ncmd='soldr build -j1'\n[b]\ncmd=\"\"\"\nsoldr build -j2\n\"\"\"",vec![6]),
        ("ci.sh","a=(--jobs 2)\nz=(--release)\nsoldr build \"${a[@]}\" \"${z[@]}\"",vec![3]),
        ("ci.sh","cmd=(soldr build --jobs 1)\necho \"${cmd[@]}\"",vec![]),
        ("ci.sh","soldr cargo nextest run --no-fail-fast --test-threads 1",vec![1]),
        ("ci.sh","printf '%s\\n' KEEP=1 SOLDR_NATIVE_CACHE=0 >> \"$GITHUB_ENV\"",vec![1]),
        ("ci.py","settings = _env.snapshot()\nsettings['SOLDR_JOBS']='2'\nsubprocess.run(cmd,env=_env.child_env(settings))",vec![2]),
        ("ci.py","print(os.environ.get('PATH'), {'SOLDR_JOBS':'metadata'})",vec![]),
    ] {
        let file=super::scan::scan_text(path.into(),text);
        let hits=super::analyze_files(&[file]).findings.into_iter().filter(|f|f.rule=="managed-build-defaults").map(|f|f.line).collect::<Vec<_>>();
        assert_eq!(hits,lines,"{text}");
    }
}

const COMMAND_BOUNDARIES: &[(&str,&str,bool)] = &[
    ("ci/check.sh", "printf 'SOLDR_NATIVE_CACHE=%d\\n' 0 >> \"$GITHUB_ENV\" ", true),
    ("ci/check.sh", "printf 'RUST_TEST_THREADS=%d\\n' 1 >> \"$GITHUB_ENV\" ", true),
    ("ci/check.sh", "printf 'NEXTEST_TEST_THREADS=%d\\n' 4 >> \"$GITHUB_ENV\" ", false),
    ("ci/check.sh", "printf 'SOLDR_NATIVE_CACHE=%d\\n' 1 >> \"$GITHUB_ENV\" ", false),
    ("ci/check.sh", "bash <<< 'soldr cargo build -j2'", true),
    ("ci/check.sh", "cat <<< 'SOLDR_NATIVE_CACHE=0' >> \"$GITHUB_ENV\" ", true),
    ("ci/check.sh", "cat <<< 'SOLDR_NATIVE_CACHE=0'", false),
    ("ci/check.sh", "soldr cargo test -- --test-threads=1 <<< 'data'", true),
    ("ci/check.sh", "soldr cargo build --target $(host_triple) --jobs 2", true),
    ("ci/check.sh", "echo $(soldr cargo build --jobs 2)", true),
    ("ci/check.sh", "soldr ci-test -- shared --nocapture", false),
    ("ci/check.sh", "soldr cargo nextest run --no-tests warn --test-threads 1", true),
    ("ci/check.sh", "soldr test -- shared --nocapture", false),
    ("ci/check.sh", "soldr test -- --nocapture", true),
    ("ci/run.py", "opts={\"SOLDR_JOBS\":\"2\"}\n_env.child_env(base=opts)", true),
    ("ci/run.py", "await asyncio.create_subprocess_exec(\"soldr\",\"cargo\",\"nextest\",\"run\",\"--test-threads=1\",cwd=root)", true),
    ("ci/run.py", "subprocess.run([\"bash\",\"-lc\",\"echo hi\\nsoldr build -j1\"])", true),
    ("ci/run.py", "values: dict[EnvKey, str] = {\n    EnvKey.CARGO_BUILD_JOBS: \"2\",\n    EnvKey.SOLDR_JOBS: \"2\",\n}\nenv = _env.child_env(base, values=values)", true),
    ("ci/run.py", "values = {EnvKey.SOLDR_JOBS:\"2\"}\nprint(values)", false),
    ("ci/run.py", "values = {EnvKey.SOLDR_JOBS:\"2\"}\nreport(values=values)", false),
    ("ci/run.py", "opts = {EnvKey.SOLDR_JOBS:str(n)}\n_env.child_env(base, remove=(key,), values=opts)", true),
    ("ci/run.py", "subprocess.run([\"soldr\",\"cargo\",\"build\",\"--config\",\"build.jobs = 2\"])", true),
    ("ci/run.py", "subprocess.run(['soldr','cargo','build','--config','build.rustflags = [\"-Zthreads=1\"]'])", true),
    ("ci/run.py", "subprocess.run(['soldr','cargo','build','--config','build.rustc-wrapper = \"\"'])", true),
    ("ci/run.py", "subprocess.run([\"soldr\",\"cargo\",\"build\",\"--config\",f\"build.jobs = {n}\"])", true),
    ("ci/run.py", "subprocess.run([\"soldr\",\"cargo\",\"build\",\"--config\",\"build.target-dir = '--jobs 2'\"])", false),
    ("ci/run.py", "subprocess.run([\"soldr\",\"cargo\",\"nextest\",\"run\",\"--filterset\",\"test(foo) | test(bar)\",\"--test-threads=1\"])", false),
    ("ci/run.py", "subprocess.run([\"bash\",\"-lc\",\"(soldr cargo build -j2)\"])", true),
    ("ci/run.py", "subprocess.run([\"soldr\",\"cargo\",\"test\",\">/dev/null\",\"--\",\"--test-threads=1\"])", false),
    ("ci/check.sh", "soldr cargo test -- --test-threads=1 >/dev/null", true),
    ("ci/check.sh", "(soldr cargo nextest run --no-fail-fast --test-threads 1 2>&1) | tee log", true),
    ("ci/check.sh", "soldr cargo nextest run --no-fail-fast shared --test-threads=1", false),
    ("ci/check.sh", "soldr cargo nextest run --no-fail-fast --test-threads=1", true),
    ("ci/check.sh", "soldr cargo test shared -- --test-threads=1 > log 2>&1", false),
    ("ci/check.sh", "soldr cargo test -- --test-threads=1>log", true),
    ("ci/check.sh", "echo \"SOLDR_NATIVE_CACHE=0\">>\"$GITHUB_ENV\"", true),
    ("ci/check.sh", "printf \"RUST_TEST_THREADS=1\\n\">>\"${GITHUB_ENV}\"", true),
    ("ci/check.sh", "echo \"SOLDR_NATIVE_CACHE=0\">>\"$GITHUB_OUTPUT\"", false),
    ("ci/check.sh", "(env -u CARGO_BUILD_JOBS soldr cargo build --jobs \"$N\")", true),
    ("ci/check.sh", "{ soldr cargo test -- --test-threads=1 >out; }", true),
    ("ci/check.sh", "soldr test -- --no-capture", true),
    ("ci/check.sh", "soldr test -- --no-fail-fast shared --test-threads=1", false),
    ("ci/check.sh", "soldr cargo test -- --nocapture", false),
    (".cargo/config.toml", "[alias]\nserial = [\"test\", \"--\", \"--test-threads=1\"]", true),
    (".cargo/config.toml", "[alias]\nslow = ['build', '--config', 'build.jobs = 1']", true),
    (".cargo/config.toml", "[alias]\nlocal = \"nextest run --no-fail-fast shared --test-threads=1\"", false),
    (".github/workflows/check.yml", "steps:\n  - run: >-\n      soldr cargo build\n      -j 2", true),
    (".github/workflows/check.yml", "steps:\n  - run: >\n      soldr build\n      --no-cache", true),
    (".github/workflows/check.yml", "steps:\n  - run: >+\n      soldr rustc -Zunstable-options\n      --jobs-frontend=2 --print cfg", true),
    (".github/workflows/check.yml", "steps:\n  - run: >-\n      soldr cargo build\n\n      docker build --no-cache .", false),
    (".github/workflows/check.yml", "steps:\n  - run: >-\n      echo begin\n\n      soldr cargo build\n      --jobs ${{ matrix.n }}", true),
    (".github/workflows/check.yml", "steps:\n  - run: |\n      soldr cargo build\n      docker build --no-cache .", false),
    (".github/workflows/check.yml", "steps:\n  - run: >-\n      soldr cargo build\n        docker build --no-cache .", false),
    (".github/workflows/check.yml", "env:\n  SOLDR_NATIVE_CACHE: ${{ matrix.apple && '0' || '1' }}", true),
    (".github/workflows/check.yml", "env:\n  CARGO_BUILD_JOBS: ${{ matrix.n && '1' || '4' }}", true),
    (".github/workflows/check.yml", "env:\n  SOLDR_CACHE_ENABLED: ${{ matrix.n && '1' || 'off' }}", true),
];

#[test]
fn managed_command_boundaries_5939() {
    let failures: Vec<_> = COMMAND_BOUNDARIES
        .iter()
        .filter(|(path, text, deny)| rejects(path, text) != *deny)
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn managed_local_config_5939() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = dir.path();
    std::fs::write(root.join("team.toml"), "[build]\njobs = 2\n").unwrap();
    for (cmd, want) in [
        ("echo soldr cargo build --config team.toml", false),
        ("soldr cargo run -- --config team.toml", false),
        ("soldr cargo build --config ./team.toml", true),
        ("soldr cargo --config=team.toml build", true),
    ] {
        std::fs::write(root.join("lint"), cmd).unwrap();
        assert_eq!(
            analyze(root)
                .findings
                .iter()
                .any(|hit| hit.file == "team.toml"
                    && hit.line == 2
                    && hit.rule == "managed-build-defaults"),
            want,
            "{cmd}"
        );
    }
}
