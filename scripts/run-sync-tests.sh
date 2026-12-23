#!/usr/bin/env bash

# The sync tests that need a real Postgres (tests/sync_test.rs, `#[ignore]`d in a
# plain `cargo test`).
#
#   ./scripts/run-sync-tests.sh          # all of them
#   ./scripts/run-sync-tests.sh lease    # only tests whose name contains "lease"
#
# Postgres comes from a throwaway `postgres:17-alpine` container (podman, else
# docker), removed on exit, unless TEST_POSTGRES_URL already points at a server
# whose user may CREATE DATABASE. Every test creates and drops its own
# `save_audio_test_*` database.
#
# Environment: TEST_POSTGRES_URL (no database name, e.g.
# postgres://postgres@localhost:5432) with TEST_POSTGRES_PASSWORD, or
# TEST_POSTGRES_PORT (default 55433) for the container.

set -euo pipefail

PG_IMAGE="docker.io/library/postgres:17-alpine"
pg_port="${TEST_POSTGRES_PORT:-55433}"
container_runtime=""
scratch="$(mktemp -d)"
# A relative TMPDIR gives a relative path, which the cd below would break.
[[ "$scratch" == /* ]] || scratch="${PWD}/${scratch}"
cid_file="${scratch}/postgres.cid"

cd "$(dirname "${BASH_SOURCE[0]}")/.."

info() {
    printf '[sync-tests] %s\n' "$*"
}

fail() {
    printf '[sync-tests] ERROR: %s\n' "$*" >&2
    exit 1
}

# Removes only the container this run created: the runtime writes its ID to
# cid_file on creation, so there is none when creating it failed.
cleanup() {
    if [[ -s "$cid_file" ]]; then
        "$container_runtime" rm --force "$(<"$cid_file")" >/dev/null 2>&1 || true
    fi
    rm -rf "$scratch"
}
trap cleanup EXIT

if [[ -z "${TEST_POSTGRES_URL:-}" ]]; then
    if command -v podman >/dev/null 2>&1; then
        container_runtime="podman"
    elif command -v docker >/dev/null 2>&1; then
        container_runtime="docker"
    else
        fail "podman or docker is required, or set TEST_POSTGRES_URL"
    fi
    info "starting Postgres (${PG_IMAGE}) on 127.0.0.1:${pg_port} via ${container_runtime}"
    "$container_runtime" run --detach --rm --cidfile "$cid_file" \
        --env POSTGRES_PASSWORD=test \
        --publish "127.0.0.1:${pg_port}:5432" \
        "$PG_IMAGE" >/dev/null
    pg_container="$(<"$cid_file")"
    TEST_POSTGRES_URL="postgres://postgres@127.0.0.1:${pg_port}"
    TEST_POSTGRES_PASSWORD="test"

    # pg_isready over TCP: the image's init phase serves only the unix socket.
    ready=false
    for _ in $(seq 1 60); do
        if "$container_runtime" exec "$pg_container" \
            pg_isready --host 127.0.0.1 --username postgres >/dev/null 2>&1; then
            ready=true
            break
        fi
        sleep 0.5
    done
    [[ "$ready" == true ]] || fail "Postgres did not become ready"
fi

export TEST_POSTGRES_URL
export TEST_POSTGRES_PASSWORD="${TEST_POSTGRES_PASSWORD:-}"

info "running the sync tests"
cargo test --locked --test sync_test -- --ignored "$@"
