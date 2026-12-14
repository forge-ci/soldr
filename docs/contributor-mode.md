# Contributor mode

Run `soldr cargo build` with a local Rust toolchain. Ordinary builds work on
Linux, macOS, and Windows without running `soldr pair` or supplying Forge CI
credentials. Public dependencies and uncached toolchain assets can still
require network access.

## Available without owner registration

| Feature | When credentials or local state are absent | Diagnostic |
| --- | --- | --- |
| Local builds | Cargo compiles on the contributor's machine. | Normal Cargo progress. Soldr prints no registration warning. |
| Local cache | A fresh cache starts cold and fills as Cargo compiles. | The normal `soldr: cache … HIT, … MISS` build summary reports misses. |
| Embedded zccache | The local broker starts the Soldr daemon, which hosts zccache. If a cacheable compile loses the broker or daemon, Soldr retries a safe pre-output relay loss once and otherwise fails with recovery guidance. | `could not connect to the soldr broker` or `lost the connection to the soldr daemon`. Run `soldr --no-cache cargo build` to compile without the local compiler cache. |

## Optional services

| Feature | When it is absent | Diagnostic |
| --- | --- | --- |
| Remote cache | Local builds use the local cache. In CI, a missing remote cache restore leaves the job to rebuild the missing artifacts. Explicit snapshot fetch and pull operations report their own errors. | No remote-cache message for a local build without a remote cache configured. A CI restore can report `actions cache fallback missing on main for …`. |
| Fleet download mirrors | With no `SOLDR_DOWNLOAD_MIRROR`, Soldr fetches from the origin. With a mirror configured, transport errors, HTTP 404, and HTTP 5xx fall back to the origin once. | No message when no mirror is configured. On fallback, `SOLDR_DOWNLOAD_MIRROR: … failed (…); falling back to … once`. Unset `SOLDR_DOWNLOAD_MIRROR_STRICT` to allow origin fallback after a mirror error. |
| Paired workers | Local execution is the default. When `SOLDR_REMOTE_BUILD=1` requests delegation and a compatible worker is unavailable, the command builds locally. A recent failed probe can skip discovery. | One line such as `Forge CI worker unavailable (Forge CI registration is missing. Run soldr pair to connect this machine.); building locally.` or `no compatible paired Forge CI worker responded; building locally.` Omit `SOLDR_REMOTE_BUILD` to use local execution directly. |
| Signal | Local builds run independently of Signal. CI that can use hosted runners can proceed without a Signal lease. | No Signal message for local builds. CI exposes `FORGE_LEASED=0` and logs the selected runner or cache fallback. |

## Privileged features

| Feature | When it is absent | Diagnostic |
| --- | --- | --- |
| Dell runner pool | A contributor can build locally. CI lanes with a hosted option can use it. A Dell-dependent lane needs an eligible runner and lease. | No pool message for local builds. CI reports its runner selection and records the reason in `FORGE_REASON`. |
| Remote-only gates | `soldr lint --remote-only` (or `SOLDR_REMOTE_ONLY=1`) requires an available paired worker and fails if delegation or the remote session fails. | `lint --remote-only: no compatible remote worker available (…)` or `remote session … failed (…)`. Omit `--remote-only` and unset `SOLDR_REMOTE_ONLY` to allow local lint. |
| Signed fleet proofs | A local lint or build result is usable locally. A gate that requires signed fleet evidence fails if the worker cannot supply valid evidence. | `missing signed attestation-v2.json` for missing proof. Verification failures identify the rejected signature or missing evidence. See [remote builds and attestations](REMOTE_BUILD.md). |

## Local broker deadlines

Route acquisition defaults to **15 seconds** off fleet and **120 seconds** on
a Forge runner or worker (`FORGE_CI=1`, `FORGE_NODE_CACHE=1`, or the worker's
internal execution marker). Set `SOLDR_ROUTE_ACQUIRE_CEILING_MS` to a positive
number of milliseconds to override it. A positive
`SOLDR_CONNECT_DEADLINE_SECS` can tighten compile-session setup further.

Once the session starts, the compile reply defaults to **30 minutes**. Set
`SOLDR_COMPILE_REPLY_TIMEOUT_SECS` to a positive number of seconds to change
the budget. A silent or incomplete reply fails with
`SESSION compile reply did not complete within …` and names the setting.
`soldr doctor` reports the effective values. See [daemon timeouts](DAEMON_TIMEOUTS.md).
