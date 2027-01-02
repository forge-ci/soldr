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
- [CI Jam Retrospective & Proactive Sentinel Skill](ci-jam-sentinel-retrospective.md) — Why 28/31 PRs jammed behind repeating failures, three prevention strategies, and the soldr-ci-sentinel watchdog.
- [Concurrency-Group Collisions Across Workflows](concurrency-group-collisions-across-workflows.md) — Why shared concurrency groups, inherited workflow_call names, and ref-only main keys silently cancel live CI runs with 0 log lines
- [Decentralized Agent Docs & OKF Knowledge Bundle (GEN-044)](decentralized-agent-docs.md) — Keep root AGENTS.md under 16 KiB / 300 lines so critical rules never fall below harness truncation folds
- [Dylint Driver Eviction & Nightly Concurrency Traps](dylint-driver-eviction-and-nightly-concurrency.md) — Why Dylint nightlies come only from lint libraries, why target/dylint/tests is never cached, and how driver pins stay race-free
- [First Command on a Fresh Install Must Start the Broker](first-command-broker-start.md) — Why 0.9.71 shipped commands that only worked after another command had started the broker, and the checks that now run first in a fresh home
- [Forge-Quick Routing & Merge-Queue Throughput](forge-quick-routing-and-merge-queue-throughput.md) — Keep control-plane jobs stdlib-only inside forge-quick's 256 MiB / 120 s envelope and keep PR/merge_group runs minimal
- [GitHub Actions Transitive Skip & Base-SHA Traps](github-actions-transitive-skip-and-base-sha-traps.md) — Why skipped upstream needs silently cascade across jobs and why diff ratchets must use explicit merge-base SHAs
- [Integration Test Binary Explosion & Static-Link Relink Tax (OKF-008)](integration-test-binary-explosion.md) — Why per-folder Rust integration test binaries multiply link time and disk bloat, and how RUST-037 caps crates at <= 2 binaries
- [Push Attestation & Local-to-CI Lint Parity](push-attestation-local-ci-parity.md) — Why ./push preflight must mirror the exact remote Lint lane and pin tool versions identically to CI
- [Self-Hosting Bootstrap Blast Radius & Stop-the-Line](self-hosting-stop-the-line.md) — Why red main or red Auto Release strands fixes across the entire fleet and must halt feature PRs immediately
- [Single-Attempt Network Calls Fail Releases](single-attempt-network-calls.md) — Why one dropped connection failed Auto Release 53147378239, and why network calls must go through a shared client
- [SPD Test Speed & Anti-Log-Spam CI Ergonomics Retrospective (OKF-010)](spd-test-speed-and-log-ergonomics.md) — Measured Wave-1 & Wave-2 timings, console log line counts, SPD-1..7 + #5739-#5741 lessons, and the forge-ci/ci.yml Proto-Policy
- [Target-Run Ownership & Mandatory Sibling Sweeps](target-run-ownership-and-sibling-sweeps.md) — Register every new integration test module in target-run ownership and sibling-sweep all workflows/crates before merging
- [TERM=dumb compiletest_rs Silent False-Pass & dylint_testing Retirement (OKF-009)](term-dumb-compiletest-silent-false-pass.md) — Why compiletest_rs/dylint_testing exit 0 silently on ColorOutOfRange under TERM=dumb and how soldr_dylints retired dylint_testing
- [Transitive Skipped-Ancestor Poisoning & Actionable Skip Diagnostics (OKF-007)](transitive-skipped-ancestor-poisoning.md) — How status-bridged skipped ancestors silently skip downstream jobs, how GEN-043e catches DAG chains, and the #5433 before/after first-screen diagnostic
- [Two-Stage Typed Workflow Decision Gates (GEN-043)](two-stage-workflow-gates.md) — Keep GitHub Actions YAML if: gates flat by evaluating complex event/needs logic in unit-tested Python planners
- [Zero-Stringly Values: Parse at the Edge, Enums Internally](zero-stringly-values.md) — Ban stringly-typed closed sets, hand-rolled env-flag parsers, and untyped dicts across Rust, Python, and YAML
<!-- /concepts -->
