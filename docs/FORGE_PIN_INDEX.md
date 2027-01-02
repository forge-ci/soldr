# Forge pin index

Adopt a new Forge codegen release without a new Soldr release.

## Using it

Commit two files at or above your manifest:

- `soldr-forge.lock.json`: the index.
- `soldr-forge.lock.json.minisig`: its signature.

The lock replaces the built-in pins entirely. Soldr never fetches a newer one,
so the backend changes only when these files change. A listed plugin that the
catalogue does not have is an error, even with `SOLDR_CODEGEN_BACKEND=auto`.

`SOLDR_FORGE_INDEX=builtin` ignores the lock. `SOLDR_FORGE_INDEX=<path>` uses
another signed index. `SOLDR_CODEGEN_BACKEND=llvm` reads neither.

## Schema

```json
{
  "schema_version": 1,
  "tool": "rustc-codegen-forge",
  "serial": 1,
  "expires": "2027-07-01T00:00:00Z",
  "pins": [
    {
      "version": "v0.3.0",
      "host": "x86_64-unknown-linux-gnu",
      "commit": "<rustc commit, 40 hex>",
      "archive": "<bundle SHA-256>",
      "plugin": "<plugin SHA-256>",
      "plugin_contract": 1
    }
  ]
}
```

Rows with another `plugin_contract` are skipped. `serial` below the value built
into Soldr is refused, which is how a bad index is revoked. `expires` is for a
future update command; builds ignore it so that old commits keep building.

## Signing

The plugin is native code loaded into rustc, so Soldr accepts only a prehashed
minisign signature from a key compiled into it (`TRUSTED_KEYS` in
`forge_index.rs`). The private key belongs to a maintainer, offline, never in CI
secrets:

```sh
minisign -S -H -s forge-index.key -m soldr-forge.lock.json \
    -x soldr-forge.lock.json.minisig
```

**No key is trusted yet**, so every lock file is currently refused.

## What still needs a Soldr release

A new host, or a plugin that needs different load flags (`plugin_contract`).
