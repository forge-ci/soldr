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


def test_warm_zero_hits_rejected_without_breaking_cold_or_fresh(tmp_path, capsys):
    log = tmp_path / "driver-cache.log"
    log.write_text(
        "soldr: cache \x1b[32m0 HIT\x1b[0m, \x1b[33m776 MISS\x1b[0m (0% hit rate)"
    )
    assert guard.main(log, matched_key="") == 0
    assert "soldr-build-under-test/cache/zccache" in capsys.readouterr().out
    assert guard.main(log, matched_key="prefix") == 1
    assert "zero hits" in capsys.readouterr().out
    log.write_text("soldr[cache] a [MISS]")
    assert guard.main(log, matched_key="exact") == 1
    log.write_text("soldr[cache] dep [HIT!]\nsoldr[cache] a [MISS]")
    assert guard.main(log, matched_key="prefix") == 0
    log.write_text("Finished `dev` profile [unoptimized] target(s) in 0.1s")
    assert guard.main(log, matched_key="exact") == 0


def test_trusted_seed_requires_a_published_payload(tmp_path):
    store = tmp_path / "daemon-state"
    root = store / "embedded-v1-schema-p26-c1/v1.15.29"
    staged = root / "artifacts/.staged-v2"
    generation = staged / "0000868d/0004620f"
    generation.mkdir(parents=True)
    (root / "artifacts/objects/00").mkdir(parents=True)
    (root / "index.bin").write_bytes(b"index")
    (staged / "0000868d.current").write_bytes(b"0004620f")
    (generation / "manifest.bin").write_bytes(b"manifest")
    assert not guard.seed_ready(store)
    (generation / "output-0").touch()
    assert not guard.seed_ready(store)
    (generation / "output-1").write_bytes(b"cached")
    assert guard.seed_ready(store)
