---
type: concept
title: "Single-Attempt Network Calls Fail Releases"
description: "Why one dropped connection failed Auto Release 53147378239, and why network calls must go through a shared client"
sources: "forge-ci/soldr#6003, forge-ci/soldr#6004, forge-ci/soldr#6005, forge-ci/soldr#6006, forge-ci/soldr#6007, forge-ci/soldr#6008"
status: enforced
enforced_by: .github/scripts/network_access_lint.py
---

# Single-Attempt Network Calls Fail Releases

## The trap

A script opens a URL once and treats any error as the answer. Connections drop now and then, so sooner or later a release fails for no reason of its own, or a lookup quietly reports "no". Helpers that retry do not help if nothing makes scripts use them.

## How it showed up

[Auto Release 53147378239](https://github.com/forge-ci/soldr/actions/runs/53147378239) (0.9.71, 2027-01-01) failed in `Windows x64 (Linux cross)`, step "Fetch support binaries from soldr-toolchain". Its only output was:

```text
<urlopen error [Errno 104] Connection reset by peer>
```

- **Cause:** `read_url()` in `fetch_release_support_binaries.py` made one attempt. The failed request was most likely the per-tool catalogue, which had neither retry nor another URL to try.
- **Who reset the connection is unproven.** It was the other end or a device in between.
- **Not the first time:** an HTTP 502 in the full-CI gate failed [run 46946514882](https://github.com/forge-ci/soldr/actions/runs/46946514882) the same way.
- **The message did not help:** it named no URL, attempt or kind of failure.

### Lint & Attestation Escape Post-Mortem

1. **Dylint:** could not have caught it. Dylint reads only Rust.
2. **Python AST lint:** yes, and none existed. `NET-001` now reports this file as it was at `d7dfbb442`. The call went through `open_url`, imported from `catalogue_http`, so a lint for `urlopen` alone would have missed it.
3. **Types:** partly. `NetworkFailure` now separates "the server said no" from "no usable answer", but a type cannot stop a script from calling `urlopen`.
4. **Attestation inputs:** not the gap. No check looked for this, so no input could have exposed it.

## The rule

- Make network calls through `HttpClient` in `.github/scripts/network_client.py`.
- Repeat only reads, unless the request states why repeating a write is safe.
- Never retry a wrong digest or a definite "no".
- If there is no answer, say so. Never report it as a verdict, and never as a yes.
- Prove a new lint on the file that escaped, not on a shortened copy.

## Checks

- [`.github/scripts/network_access_lint.py`](../../.github/scripts/network_access_lint.py) (`NET-001`) runs in `./push`, `soldr lint` and the CI Lint job. Its exceptions are exact counts with reasons.
- [`tests/test_network_client.py`](../../tests/test_network_client.py), [`tests/test_release_network_gates.py`](../../tests/test_release_network_gates.py) and [`tests/test_script_network_reads.py`](../../tests/test_script_network_reads.py) drop real connections on a local server.
- Rust has the same rule for every crate: `ban_raw_network_access` and [`docs/FETCH_NETWORK.md`](../FETCH_NETWORK.md).
- Known gaps are listed in [`docs/QUALITY_POLICIES.md`](../QUALITY_POLICIES.md).
