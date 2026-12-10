#!/usr/bin/env bash
# Called by the supplied systemd unit. One immutable journal path per invocation.
set -euo pipefail
umask 077
if [[ ! "${INVOCATION_ID:-}" =~ ^[[:xdigit:]]{32}$ ]]; then
    echo "Missing systemd invocation ID" >&2
    exit 2
fi
root=/var/lib/solana-arb-pro
mkdir -p "$root/windows"
window="$root/windows/$INVOCATION_ID"
mkdir "$window"
: > "$window/live.jsonl"
ln -s "windows/$INVOCATION_ID" "$root/.current-$INVOCATION_ID"
mv -Tf "$root/.current-$INVOCATION_ID" "$root/current"
exec /opt/solana-arb-pro/bin/solana-arb-rust --live /etc/solana-arb-pro/config.toml > "$window/live.jsonl"
