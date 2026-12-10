#!/usr/bin/env bash
# Build the customer's open on-chain program outside the main Cargo workspace.
set -euo pipefail
umask 077
root=$(cd -- "$(dirname -- "$0")/.." && pwd)
out=${1:-"$root/dist/arb_router.so"}
mkdir -p -- "$(dirname -- "$out")"
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
mkdir -p "$scratch/router"
cp -R "$root/programs/arb-router/src" "$scratch/router/"
cp "$root/programs/arb-router/Cargo.toml" "$root/programs/arb-router/Cargo.lock" "$scratch/router/"
(cd "$scratch/router" && CARGO_TARGET_DIR="$scratch/target" cargo build-sbf --arch v3 --sbf-out-dir "$scratch/out" -- --locked)
install -m 0644 "$scratch/out/arb_router.so" "$out"
sha256sum "$out"
