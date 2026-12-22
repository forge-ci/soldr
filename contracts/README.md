# contracts

Versioned JSON contracts describing the soldr ↔ zccache runtime interface. `zccache-runtime.v1.json` is the authoritative source of `managed_version` and required-binary lists consumed by both `soldr-cli` and `setup-soldr`.

## soldr-host-contract.v1.json

The soldr <-> host contract that gh-runner (and the soldrix image lanes) build
their shared layout on: the read-only `SOLDR_TOOLCHAIN_LOWER` layout and
stamps, the host-shared tools root, `SOLDR_SCOPE` roots, the host-ci compiler
cache roots the repo-cache EROFS lower serves (`SharedLowerRoot` vs
`SlotScopedRoot`), the versioned Dylint driver root, which volume kinds may be
hardlinked from, runtime paths never sealed into a lower, and the asset CLI the
shared toolchain image is built from.

- Source of truth: `crates/soldr-fetch/src/fetch/host_contract.rs`
  (`HostContractRules::current()`), built from the constants the code uses.
- `host_contract_tests.rs` fails when this file differs from the code, and
  when a rule changes without a `HOST_CONTRACT_VERSION` bump
  (`RULES_FINGERPRINT`). Conformance tests run the real resolvers against a
  simulated host layout; `toolchain_store_tests.rs` and
  `tests/test_forge_env.py` check the hardlink and host-ci rules.
- `soldr host-contract` prints the contract plus this build's pins (soldr and
  cargo-dylint versions); `--file` prints exactly this file.
- gh-runner vendors this file (`contracts/soldr-host-contract.v1.json`) and
  refuses to pin or image a soldr whose dump has an unsupported
  `contract_version` or different rules.

Changing a rule: bump `HOST_CONTRACT_VERSION`, add
`soldr-host-contract.v<N>.json`, update `RULES_FINGERPRINT`, and land gh-runner
support for v<N> before any host pins the new soldr.
