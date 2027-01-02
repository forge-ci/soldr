"""Text of the hosted-lint fallback notice printed by `local_gate.py` (soldr#5453)."""

from __future__ import annotations

import re
from dataclasses import dataclass

_ATTESTATION_REDACTED_RE = re.compile(
    r"(?is)"
    r"-----BEGIN [^-]+-----.*?-----END [^-]+-----"
    r"|Ci-(?:Remote-)?Attestation:\s*[^\r\n]*"
    r"|\{[^}\r\n]*(?:signature|stamp|evidence|attestations|parents|tree)[^}\r\n]*\}?"
    r"|\b(?:gh[pousr]_[A-Za-z0-9_]{10,}|github_pat_[A-Za-z0-9_]{10,})\b"
    r"|\bauthorization\s*[:=]\s*(?:(?:Bearer|Basic|Token)\s+)?['\"]?[^\s,'\";}]{4,}['\"]?"
    r"|\bBearer\s+[A-Za-z0-9._~+/=-]{8,}"
    r"|\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b"
    r"|\b(?:signature|sig|stamp|evidence|token|secret|password|"
    r"private_key|api_key|access_key|id_token)\s*[:=]\s*['\"]?[^\s,'\";}]{4,}['\"]?"
    r"|\b[0-9a-fA-F]{32,}\b"
)


@dataclass(frozen=True)
class HostedAttestationNotice:
    revision: str
    detail: str
    fallback: str
    regenerate_cmd: str


def sanitize_hosted_attestation_detail(raw: str, *, max_chars: int = 320) -> str:
    """Remove raw receipts, signatures, and secrets from hosted fallback details."""
    cleaned = _ATTESTATION_REDACTED_RE.sub("[redacted]", raw)
    collapsed = " ".join(cleaned.split())
    if len(collapsed) > max_chars:
        return collapsed[:max_chars].rstrip() + "..."
    return collapsed


def format_hosted_attestation_warning(notice: HostedAttestationNotice) -> str:
    short_rev = notice.revision[:12] if notice.revision else "unknown"
    return (
        f"UNATTESTED: running hosted soldr lint — rev {short_rev}; "
        f"{notice.detail}; fallback: {notice.fallback}; "
        f"regenerate: {notice.regenerate_cmd}"
    )


def format_hosted_attestation_summary(notice: HostedAttestationNotice) -> str:
    short_rev = notice.revision[:12] if notice.revision else "unknown"
    return (
        "### UNATTESTED: running hosted soldr lint\n\n"
        f"- **Revision:** `{notice.revision}`\n"
        f"- **Rejected receipts / reason:** {notice.detail}\n"
        f"- **Selected fallback:** {notice.fallback}\n"
        f"- **How to regenerate the exact proof:** run `{notice.regenerate_cmd}`"
        f" on `{short_rev}` to attest and stamp the required lint gates locally.\n\n"
    )
