# syntax=docker/dockerfile:1.7
# Docker BuildKit cache-mount fixture for soldr cook + lockfile bumps (soldr#4640).
#
# Key invariants:
# 1. `sharing=locked` on `/root/.soldr` prevents concurrent BuildKit RUN steps
#    from contending on soldr's per-root `root-owner.lock`.
# 2. `soldr daemon stop && soldr broker remove` runs before each RUN exits so
#    no background daemon survives the layer and the next RUN adopts the store
#    cleanly without lock/ownership errors.

FROM rust:1 AS base
WORKDIR /app
ENV SOLDR_CACHE_DIR=/root/.soldr
RUN cargo install soldr --locked

FROM base AS planner
COPY . .
RUN soldr cook --release --prepare-only --recipe-path recipe.json

FROM base AS builder
COPY --from=planner /app/recipe.json recipe.json
RUN --mount=type=cache,id=soldr-root,target=/root/.soldr,sharing=locked \
    --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git,sharing=locked \
    sh -c 'trap "soldr daemon stop || true; soldr broker remove || true" EXIT; soldr cook --release --cook-only --recipe-path recipe.json'

COPY . .
RUN --mount=type=cache,id=soldr-root,target=/root/.soldr,sharing=locked \
    --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git,sharing=locked \
    sh -c 'trap "soldr daemon stop || true; soldr broker remove || true" EXIT; soldr cargo build --release'
