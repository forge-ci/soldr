---
type: concept
title: "Decentralized Agent Docs & OKF Knowledge Bundle (GEN-044)"
description: "Keep root AGENTS.md under 16 KiB / 300 lines so critical rules never fall below harness truncation folds"
sources: "forge-ci/soldr#5411, forge-ci/soldr#5412, forge-ci/ci.yml GEN-044"
status: active
---

# Decentralized Agent Docs & OKF Knowledge Bundle (`GEN-044`)

## The trap

Treating root `CLAUDE.md` / `AGENTS.md` as an append-only encyclopedia for every subsystem, incident note, and historical design rationale. Agent harnesses silently truncate oversized root instruction files at turn 0 (Antigravity ~22 KiB, Codex 32 KiB, Claude ~40 KiB), so rules appended below the fold are **never read** while stale guidance near the bottom rots unchallenged.

## How it showed up

`soldr`'s `CLAUDE.md` grew to 76,111 bytes (661 lines). Over 54 KiB was silently dropped on turn 0 in agent sessions. Critical operational rules (serialization, test triage, push attestation, release rules) sat past line 400 where agents never saw them, while line 635 normalized red `main` timeouts without anyone noticing during the `soldr#5392` breakdown.

## The rule

Follow `forge-ci/ci.yml` `GEN-044`:

1. **Thin root (`GEN-044a`):** keep canonical root [`AGENTS.md`](../../AGENTS.md) within **`<= 16,384` bytes and `<= 300` lines**. Put highest-leverage operational rules (Stop-the-Line, Self-Hosting Blast Radius, Zero-Stringly, Skills Index) in the top 60–80 lines, followed only by universal invariants, build/lint/test commands, and a task-to-doc routing table.
2. **Single source (`GEN-044b`):** never maintain divergent `AGENTS.md` and `CLAUDE.md` files. In `soldr`, `AGENTS.md` is canonical and [`CLAUDE.md`](../../CLAUDE.md) symlinks to `AGENTS.md` so both paths stay readable and identical.
3. **Valid links (`GEN-044c`):** every relative Markdown link in `AGENTS.md`, `CLAUDE.md`, and `docs/knowledge/**/*.md` must resolve to an existing file with zero local machine paths.
4. **OKF knowledge bundle (`GEN-044d`):** record durable traps and precedents as one-concept-per-file notes in `docs/knowledge/` with flat YAML frontmatter (`type`, `title`, `description`, `sources`, `status`) and regenerate [`docs/knowledge/index.md`](index.md) with `ci-lint agent-docs --fix`.
5. **Thin subtrees (`GEN-044e`):** keep any nested `AGENTS.md` / `CLAUDE.md` within `<= 8,192` bytes and `<= 150` lines.

## Checks

- `ci-lint agent-docs --repo .` (`GEN-044a..e` static checker in `forge-ci/ci.yml`).
- [`tests/test_agent_docs_policy.py`](../../tests/test_agent_docs_policy.py) enforces root budget, top-of-file rule placement, single-source delegation, and OKF knowledge bundle structure.
- [`docs/QUALITY_POLICIES.md`](../QUALITY_POLICIES.md) documents the full `GEN-044` contract.
