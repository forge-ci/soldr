#!/usr/bin/env bash
# Run inside the soldr-aarch64-musl-cross docker image.
# Cross-compiles the soldr binary to aarch64-unknown-linux-musl using
# `cargo zigbuild` (zig 0.13.0 pre-installed in the image bundles a
# hermetic x86_64-native musl toolchain — no musl.cc or third-party
# CDN dependency at build time).
#
# Output verification: asserts the produced binary is a valid
# ELF 64-bit LSB aarch64 executable. The NO CHEATING gate that
# proves the cross-compile actually worked.

set -euo pipefail

TARGET="${1:-aarch64-unknown-linux-musl}"
STAGING="${STAGING:-$PWD/staging}"
mkdir -p "$STAGING"

# The channel is the repository pin (soldr#4846); a literal here went stale.
CHANNEL="$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml)"
test -n "$CHANNEL" || { echo "no channel in rust-toolchain.toml" >&2; exit 1; }
echo "::group::rustup + target install"
rustup toolchain install "$CHANNEL" --profile minimal --no-self-update
rustup default "$CHANNEL"
rustup target add "$TARGET"
echo "::endgroup::"

echo "::group::env probe"
echo "PATH=$PATH"
echo "zig version: $(zig version)"
echo "cargo-zigbuild version: $(cargo-zigbuild --version)"
echo "::endgroup::"

echo "::group::Build soldr-cli for $TARGET via cargo zigbuild"
# `cargo zigbuild` delegates to cargo build but routes C/C++/linker
# invocations through zig's bundled musl toolchain. Hermetic — no
# host C compiler involved for the cross-compile.
cargo zigbuild --release \
    --target "$TARGET" \
    -p soldr-cli \
    --bin soldr
echo "::endgroup::"

echo "::group::Stage + verify"
BIN="target/$TARGET/release/soldr"
if [ ! -f "$BIN" ]; then
    echo "ERROR: $BIN missing after build" >&2
    exit 1
fi
cp "$BIN" "$STAGING/soldr"
desc="$(file "$STAGING/soldr")"
echo "  $desc"
if ! echo "$desc" | grep -qE "ELF 64-bit LSB.*aarch64"; then
    echo "ERROR: expected ELF 64-bit aarch64 binary; got: $desc" >&2
    exit 1
fi
size=$(stat -c%s "$STAGING/soldr")
echo "  size: $size bytes ($((size / 1024 / 1024)) MiB)"
echo "::endgroup::"

echo
echo "OK: soldr cross-compiled to $TARGET successfully."
echo "Output: $STAGING/soldr"
