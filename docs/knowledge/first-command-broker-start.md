---
type: concept
title: "First Command on a Fresh Install Must Start the Broker"
description: "Why 0.9.71 shipped commands that only worked after another command had started the broker, and the checks that now run first in a fresh home"
sources: "forge-ci/soldr#5951, forge-ci/soldr#5683"
status: active
---

# First Command on a Fresh Install Must Start the Broker

## The trap

The front door starts the broker before dispatch, for an allowlist of commands. A command outside that list can still need the daemon later. On a machine where a broker already runs, the mistake is invisible.

## How it showed up

`soldr#5683` replaced a denylist with the allowlist. `soldr dylint prepare`, `soldr lint rust` and the test capacity runner then asked for a daemon that nothing could launch. In 0.9.71 they failed, or ran without admission, as the first command after an install. The published Dylint smoke found it only after the release was on PyPI.

## Escape post-mortem

Why nothing caught it earlier:

- The tests for the allowlist checked which commands are on it, not whether the others need the daemon.
- The macOS release smoke ran `soldr daemon start` before anything else, which starts the broker. The Linux and Windows smokes never used the daemon.
- The test capacity runner only warns and exits 0 without a daemon.

The four questions of `QUALITY_POLICIES.md` 4.1:

1. **Dylint:** not needed. Every caller already goes through `start_daemon_route`, so fixing that function removes the class.
2. **Python or typing rule:** no. The fault is in runtime state, not in the source text.
3. **Types:** no. Whether a broker runs is only known at run time.
4. **Attestation scope:** no gap. The changed files were attested, but no gate ran the scenario.

## The rule

1. A command that finds no daemon calls `start_daemon_route`, which starts the broker. The allowlist only decides who starts it *early*.
2. A release check for first use runs nothing before its probe, in a private home.

## Checks

- `issue_5951_first_command_needing_the_daemon_starts_the_broker` in [`cli_broker_resurrection.rs`](../../crates/soldr-cli/tests/broker/cli_broker_resurrection.rs), which also proves that a running broker is kept. It is in the native target replay.
- `prove_first_command_starts_daemon` in [`smoke_published_dylint.py`](../../ci/smoke_published_dylint.py). The Linux wheel smoke and the macOS and Windows artifact smokes run it on the built package before publishing.
