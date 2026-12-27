"""Check whether the owner's PR head can reuse local lint receipts."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import importlib
import importlib.util
import re
import sys
import tempfile
import tomllib
from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Protocol, cast

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._process import (  # noqa: E402  # pylint: disable=wrong-import-position
    run_captured,
)

STDLIB_PYTHON_FLOOR = (3, 11)
WARNING = "UNATTESTED: running hosted soldr lint"
HOSTED_FALLBACK = "hosted soldr lint (ci.yml:lint -> ci/local_gate.py --lane lint)"
REGENERATE_PROOF_CMD = "./push --prove-only (or ./push)"
MAX_WARNING_GATES = 8
MAX_DETAIL_CHARS = 160

_GATE_FAILURE_RE = re.compile(
    r"^(?P<gate>[a-z]+/[A-Za-z0-9_.-]+/[a-z0-9][a-z0-9-]*):\s*"
    r"(?P<category>[a-z-]+)(?:\s+\((?P<detail>.*)\))?$"
)
_SENSITIVE_RECEIPT_RE = re.compile(
    r"(?is)"
    r"-----BEGIN [^-]+-----.*?-----END [^-]+-----"
    r"|Ci-(?:Remote-)?Attestation:\s*[^\r\n]*"
    r"|\{[^\r\n]*\}?"
    r"|\b(?:gh[pousr]_[A-Za-z0-9_]{10,}|github_pat_[A-Za-z0-9_]{10,})\b"
    r"|\bauthorization\s*[:=]\s*(?:(?:Bearer|Basic|Token)\s+)?['\"]?[^\s,'\";}]{4,}['\"]?"
    r"|\bBearer\s+[A-Za-z0-9._~+/=-]{8,}"
    r"|\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b"
    r"|\b(?:signature|sig|stamp|evidence|token|secret|password|"
    r"private_key|api_key|access_key|id_token)\s*[:=]\s*['\"]?[^\s,'\";}]{4,}['\"]?"
    r"|\b[0-9a-fA-F]{24,}\b"
)


class RejectionReason(Enum):
    """Classified reason why an owner lint receipt was rejected."""

    MISSING = "missing"
    UNDECLARED = "undeclared"
    BAD_STAMP = "bad-stamp"
    WRONG_TREE = "wrong-tree"
    WRONG_PARENTS = "wrong-parents"
    LANE_MISMATCH = "lane-mismatch"
    DUPLICATE = "duplicate"
    STALE = "stale"
    MALFORMED = "malformed"
    ERROR = "error"


@dataclass(frozen=True)
class RejectedReceipt:
    """One rejected receipt or verification error with sanitized details."""

    gate: str
    category: RejectionReason
    detail: str


@dataclass(frozen=True)
class VerificationReport:
    """Structured diagnostic emitted when owner lint verification falls back."""

    head_sha: str
    base_sha: str
    rejected: tuple[RejectedReceipt, ...]
    fallback: str
    regenerate_cmd: str


# stringly: edge
def parse_rejection_reason(raw: str) -> RejectionReason:
    cleaned = raw.strip().lower()
    for member in RejectionReason:
        if member.value == cleaned:
            return member
    return RejectionReason.ERROR


# stringly: edge
def rejection_reason_wire(category: RejectionReason) -> str:
    return category.value


def sanitize_receipt_detail(raw: str, *, max_chars: int = MAX_DETAIL_CHARS) -> str:
    """Strip signatures, stamps, tokens, and raw receipt payloads from details."""
    cleaned = _SENSITIVE_RECEIPT_RE.sub("[redacted]", raw)
    collapsed = " ".join(cleaned.split())
    if len(collapsed) > max_chars:
        return collapsed[:max_chars].rstrip() + "..."
    return collapsed


def parse_failure_entry(raw: str) -> RejectedReceipt:
    """Parse one `verify()` failure string into a typed `RejectedReceipt`."""
    stripped = raw.strip()
    match = _GATE_FAILURE_RE.match(stripped)
    if match is not None:
        return RejectedReceipt(
            gate=match.group("gate"),
            category=parse_rejection_reason(match.group("category")),
            detail=sanitize_receipt_detail(match.group("detail") or ""),
        )
    direct = parse_rejection_reason(stripped)
    if direct is not RejectionReason.ERROR:
        gate_label = (
            "commit-trailer"
            if direct is RejectionReason.MALFORMED
            else "owner-attestation"
        )
        return RejectedReceipt(gate=gate_label, category=direct, detail="")
    if "malformed" in stripped.lower():
        return RejectedReceipt(
            gate="commit-trailer",
            category=RejectionReason.MALFORMED,
            detail=sanitize_receipt_detail(stripped),
        )
    return RejectedReceipt(
        gate="owner-attestation",
        category=RejectionReason.ERROR,
        detail=sanitize_receipt_detail(stripped),
    )


def build_report(
    head_sha: str, base_sha: str, failures: Sequence[str]
) -> VerificationReport:
    return VerificationReport(
        head_sha=head_sha,
        base_sha=base_sha,
        rejected=tuple(parse_failure_entry(item) for item in failures),
        fallback=HOSTED_FALLBACK,
        regenerate_cmd=REGENERATE_PROOF_CMD,
    )


def format_short_reason(
    report: VerificationReport, *, max_gates: int = MAX_WARNING_GATES
) -> str:
    shown = report.rejected[:max_gates]
    entries = ", ".join(
        f"{item.gate} ({rejection_reason_wire(item.category)})" for item in shown
    )
    extra = len(report.rejected) - len(shown)
    if extra > 0:
        entries = f"{entries}, +{extra} more"
    return (
        f"rejected {len(report.rejected)} receipt(s) on {report.head_sha[:12]} "
        f"(base {report.base_sha[:12]}): {entries}"
    )


def format_warning(report: VerificationReport) -> str:
    return (
        f"{WARNING} — {format_short_reason(report)}; "
        f"fallback: {report.fallback}; regenerate: {report.regenerate_cmd}"
    )


def format_step_summary(report: VerificationReport) -> str:
    lines = [
        f"### {WARNING}",
        "",
        f"- **Revision:** `{report.head_sha}` (base `{report.base_sha}`)",
        f"- **Selected fallback:** {report.fallback}",
        f"- **Rejected receipts ({len(report.rejected)}):**",
    ]
    for item in report.rejected:
        reason_text = rejection_reason_wire(item.category)
        if item.detail:
            lines.append(f"  - `{item.gate}`: `{reason_text}` — {item.detail}")
        else:
            lines.append(f"  - `{item.gate}`: `{reason_text}`")
    lines.append(
        f"- **How to regenerate the exact proof:** run `{report.regenerate_cmd}` "
        f"on `{report.head_sha[:12]}` to re-attest and stamp the required lint gates locally."
    )
    return "\n".join(lines) + "\n\n"


class RustAttestationLoadSource(Enum):
    """Where `ci/rust_attestation.py` was loaded from during verification (soldr#5556)."""

    STAGED_CHECKOUT = "staged-checkout"
    TRUSTED_BASE_BLOB = "trusted-base-blob"
    UNAVAILABLE = "unavailable"


class _RustAttestationModule(Protocol):
    RUST_UNCHANGED_GATE: str

    def can_use_rust_unchanged(
        self,
        repo: Path,
        base: str,
        head: str,
        *,
        rules_rev: str | None = None,
        targets: Sequence[str] | None = None,
        check_clean: bool = False,
    ) -> bool: ...


@dataclass(frozen=True)
class LoadedRustAttestation:
    """Typed outcome of loading trusted `ci/rust_attestation.py`."""

    source: RustAttestationLoadSource
    module: _RustAttestationModule | None = None


def _exec_rust_attestation_file(
    module_name: str, file_path: Path
) -> _RustAttestationModule | None:
    spec = importlib.util.spec_from_file_location(module_name, file_path)
    if spec is None or spec.loader is None:
        return None
    mod = importlib.util.module_from_spec(spec)
    prev_bytecode = sys.dont_write_bytecode
    sys.dont_write_bytecode = True
    prev_module = sys.modules.get(module_name)
    sys.modules[module_name] = mod
    try:
        spec.loader.exec_module(mod)
    except (OSError, ImportError, SyntaxError, ValueError):
        if prev_module is None:
            sys.modules.pop(module_name, None)
        else:
            sys.modules[module_name] = prev_module
        return None
    finally:
        sys.dont_write_bytecode = prev_bytecode
    return cast(_RustAttestationModule, mod)


def load_rust_attestation(
    repo: Path, base: str, *, script_root: Path | None = None
) -> LoadedRustAttestation:
    """Load `ci/rust_attestation.py` strictly from trusted staged/base sources.

    Under `gh-runner/scripts/remote_gate_verify.py` isolated staging, older
    snapshots may stage only `.github/scripts/verify_owner_attestation.py` and
    `src/soldr/{__init__,_env,_env_keys,_process}.py`. Rather than crashing
    with `ModuleNotFoundError`, fall back to the immutable Git blob at
    `<base>:ci/rust_attestation.py`, and degrade fail-closed to full Rust
    gates if unavailable (soldr#5556). Never reads the untrusted PR worktree.
    """
    root = (
        script_root if script_root is not None else Path(__file__).resolve().parents[2]
    )
    staged = root / "ci" / "rust_attestation.py"
    if staged.is_file():
        loaded = _exec_rust_attestation_file("_soldr_staged_rust_attestation", staged)
        if loaded is not None:
            return LoadedRustAttestation(
                source=RustAttestationLoadSource.STAGED_CHECKOUT,
                module=loaded,
            )
    try:
        blob = run_captured(
            [
                "git",
                "-c",
                "safe.directory=*",
                "--no-optional-locks",
                "show",
                f"{base}:ci/rust_attestation.py",
            ],
            cwd=repo,
            capture_stdout=True,
            capture_stderr=True,
            text=True,
            check=False,
            timeout=30,
        )
    except OSError:
        return LoadedRustAttestation(source=RustAttestationLoadSource.UNAVAILABLE)
    if blob.returncode == 0 and blob.stdout:
        with tempfile.TemporaryDirectory(prefix="soldr-owner-attest-") as tmpdir:
            blob_path = Path(tmpdir) / "rust_attestation.py"
            blob_path.write_text(blob.stdout, encoding="utf-8")
            loaded = _exec_rust_attestation_file(
                "_soldr_base_rust_attestation", blob_path
            )
        if loaded is not None:
            return LoadedRustAttestation(
                source=RustAttestationLoadSource.TRUSTED_BASE_BLOB,
                module=loaded,
            )
    return LoadedRustAttestation(source=RustAttestationLoadSource.UNAVAILABLE)


def verify(repo: Path, base: str, head: str) -> list[str]:
    attest = importlib.import_module("ci_lint.attestations")
    proc = importlib.import_module("ci_lint.proc")
    python = importlib.import_module("ci_lint.python_attestation")
    python_gates = (
        python.PYTHON_LINT
        if python.python_changed(repo, base, head)
        else (python.PYTHON_UNCHANGED,)
    )
    targets: set[str] = set()
    for rev in (base, head):
        manifest = proc.run_captured(["git", "show", f"{rev}:Cargo.toml"], cwd=repo)
        if not manifest.ok:
            raise ValueError(f"cannot read the Rust lint targets at {rev}")
        declared = tomllib.loads(manifest.stdout)["workspace"]["metadata"]["soldr"][
            "targets"
        ]
        if not declared:
            raise ValueError(f"no Rust lint targets declared at {rev}")
        targets.update(declared)
    sorted_targets = sorted(targets)
    full_rust_gates = tuple(
        attest.GateDef(f"rust/{target}/{check}", "rust")
        for target in sorted_targets
        for check in ("clippy", "dylint")
    )
    rust_gates = full_rust_gates
    loaded_rust = load_rust_attestation(repo, base)
    rust_attest = loaded_rust.module
    if rust_attest is not None and rust_attest.can_use_rust_unchanged(
        repo,
        base,
        head,
        rules_rev=base,
        targets=sorted_targets,
    ):
        unchanged_gate = attest.GateDef(rust_attest.RUST_UNCHANGED_GATE, "rust")
        probe_def = attest.Definition(
            attest.VERSION, (unchanged_gate,), (), "soldr owner lint"
        )
        probe = attest.verify_commit(repo, head, probe_def, max_age_hours={})
        if not probe.malformed and any(
            status.gate == rust_attest.RUST_UNCHANGED_GATE
            and status.state == attest.VALID
            for status in probe.statuses
        ):
            rust_gates = (unchanged_gate,)
    gates = (
        *rust_gates,
        attest.GateDef("general/all/lint-policy", "rust"),
        *python_gates,
    )
    definition = attest.Definition(attest.VERSION, gates, (), "soldr owner lint")
    result = attest.verify_commit(repo, head, definition, max_age_hours={})
    required = {gate.path for gate in gates}
    out: list[str] = [sanitize_receipt_detail(str(item)) for item in result.malformed]
    for status in result.statuses:
        if status.gate in required and status.state != attest.VALID:
            detail = sanitize_receipt_detail(str(getattr(status, "detail", "") or ""))
            if detail:
                out.append(f"{status.gate}: {status.state} ({detail})")
            else:
                out.append(f"{status.gate}: {status.state}")
    return out


def main() -> int:
    if sys.version_info < STDLIB_PYTHON_FLOOR:
        raise SystemExit("owner attestation verification requires Python 3.11+")
    base_sha = _env.require(EnvKey.BASE_SHA)
    head_sha = _env.require(EnvKey.HEAD_SHA)
    try:
        failures = verify(Path.cwd(), base_sha, head_sha)
    except (KeyError, ValueError) as exc:
        failures = [sanitize_receipt_detail(str(exc))]
    reason_out = ""
    if failures:
        report = build_report(head_sha, base_sha, failures)
        reason_out = format_short_reason(report)
        for item in report.rejected:
            reason_text = rejection_reason_wire(item.category)
            detail_part = f" ({item.detail})" if item.detail else ""
            print(f"  {item.gate}: {reason_text}{detail_part}")
        print(f"::warning::{format_warning(report)}")
        with Path(_env.require(EnvKey.GITHUB_STEP_SUMMARY)).open(
            "a", encoding="utf-8"
        ) as summary:
            summary.write(format_step_summary(report))
    with Path(_env.require(EnvKey.GITHUB_OUTPUT)).open("a", encoding="utf-8") as output:
        output.write(f"verified={'false' if failures else 'true'}\n")
        if reason_out:
            output.write(f"reason={reason_out}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
