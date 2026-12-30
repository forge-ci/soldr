"""The bootstrap cache contract permits cold compiles and fresh Cargo outputs."""

from conftest import load_script_module

guard = load_script_module(".github/scripts/verify_bootstrap_cache.py")
ratchet = load_script_module(".github/scripts/no_cache_ratchet.py")


def test_managed_cold_warm_and_cargo_fresh_paths() -> None:
    for line in (
        "soldr[cache] abc [MISS]",
        "soldr[cache] abc [HIT!]",
        "soldr: cache 0 HIT, 21 MISS",
        "Finished `dev` profile [unoptimized] target(s) in 0.1s",
    ):
        assert guard.verify(line)
    for line in (
        "",
        "soldr: cache 0 HIT, 0 MISS",
        "Compiling demo\nFinished `dev` profile [unoptimized] target(s) in 2s",
        "Compiling demo\nsoldr[cache] demo [UNCACHEABLE]",
    ):
        assert not guard.verify(line)


def test_compiler_cache_bypass_syntax() -> None:
    for line in (
        "SOLDR_RUSTC_WRAPPER: none",
        'SOLDR_RUSTC_WRAPPER: ""',
        "export SOLDR_RUSTC_WRAPPER='NONE'",
        'env = {"SOLDR_RUSTC_WRAPPER": "none"}',
        "RUSTC_WRAPPER: ''",
    ):
        assert ratchet.scan_source(
            "ci/demo.sh", line, ratchet.FileKind.SHELL_OR_YAML
        ), line
    for line in ('SOLDR_RUSTC_WRAPPER="$source_soldr"', "# SOLDR_RUSTC_WRAPPER: none"):
        assert not ratchet.scan_source(
            "ci/demo.sh", line, ratchet.FileKind.SHELL_OR_YAML
        )
