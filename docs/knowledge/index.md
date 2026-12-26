---
type: index
description: "Open Knowledge Format (OKF) wiki of durable engineering traps, precedents, and enforced checks in forge-ci/soldr"
---

# Soldr Knowledge Base

Durable engineering traps, architectural precedents, and the automated checks that enforce them. Every concept note follows the OKF discipline: *"if it can be a check, the check is the rule."*

- Root agent instructions: [`AGENTS.md`](../../AGENTS.md)
- Full quality standards: [`docs/QUALITY_POLICIES.md`](../QUALITY_POLICIES.md)
- Regenerate the concept list below after adding or editing notes: `ci-lint agent-docs --repo . --fix`

## Concepts

<!-- concepts: generated, `ci-lint agent-docs --fix` writes this list -->
- [Decentralized Agent Docs & OKF Knowledge Bundle (GEN-044)](decentralized-agent-docs.md) — Keep root AGENTS.md under 16 KiB / 300 lines so critical rules never fall below harness truncation folds
- [Self-Hosting Bootstrap Blast Radius & Stop-the-Line](self-hosting-stop-the-line.md) — Why red main or red Auto Release strands fixes across the entire fleet and must halt feature PRs immediately
- [Two-Stage Typed Workflow Decision Gates (GEN-043)](two-stage-workflow-gates.md) — Keep GitHub Actions YAML if: gates flat by evaluating complex event/needs logic in unit-tested Python planners
- [Zero-Stringly Values: Parse at the Edge, Enums Internally](zero-stringly-values.md) — Ban stringly-typed closed sets, hand-rolled env-flag parsers, and untyped dicts across Rust, Python, and YAML
<!-- /concepts -->
