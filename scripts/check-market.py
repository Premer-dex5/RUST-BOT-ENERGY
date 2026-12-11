#!/usr/bin/env python3
"""Quote a small public Mainnet market using the bundled Linux core. No wallet."""
import argparse
import base64
import binascii
from collections import Counter
import http.client
import json
import os
from pathlib import Path
import socket
import ssl
import struct
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request


PUBLIC_RPC = "https://api.mainnet-beta.solana.com"
MAINNET_GENESIS = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d"
CLOCK = "SysvarC1ock11111111111111111111111111111111"
POOLS = [
    "2AXXcN6oN9bBT5owwmTH53C7QHUXvhLeu718Kqt8rvY2",  # Raydium WSOL/RAY
    "7DFVkReyQT52W1ocZ6Xuva1QSqa6KeGuk9boGALi9C4H",  # Raydium RAY/USDC
    "Czfq3xZZDmsdGdUyrNLtRhGc47cXcZtLG4crryfu44zE",  # Orca WSOL/USDC
    "3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv",  # Raydium WSOL/USDC
]
TOKENS = {
    "So11111111111111111111111111111111111111112": "WSOL",
    "4k3Dyjzvzp8eMZWUXbBCjEvwSkkk59S5iCNLY3QrkX6R": "RAY",
    "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v": "USDC",
}
HELPER = Path(__file__).resolve().parents[1] / "bin/musl/buyer_quote"
MAX_BYTES = 16 * 1024 * 1024
MAX_BANK_READS = 5
MAX_AGE_SECONDS = 90
CLOCK_SKEW_SECONDS = 15
U64_MAX = 2**64 - 1


class CheckError(Exception):
    """Public, actionable error description that never includes an RPC URL/token."""


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def transport_hint(error):
    if isinstance(error, ssl.SSLError):
        return "TLS handshake/certificate failure; check system trust or SSL_CERT_FILE"
    if isinstance(error, socket.gaierror):
        return "DNS resolution failed; check the RPC host and proxy"
    if isinstance(error, TimeoutError):
        return "network timeout; check HTTPS/proxy connectivity"
    if isinstance(error, ConnectionRefusedError):
        return "connection refused; check the RPC and HTTPS proxy"
    return f"{type(error).__name__}; check HTTPS connectivity and proxy settings"


class PublicRpc:
    def __init__(self, url):
        try:
            parts = urllib.parse.urlsplit(url)
            valid = parts.scheme == "https" and parts.hostname and not parts.fragment
            _ = parts.port
        except ValueError:
            valid = False
        if not valid:
            raise CheckError("ARB_PROBE_RPC_URL must be a valid HTTPS endpoint without a fragment")
        self.url = url
        self.opener = urllib.request.build_opener(NoRedirect())
        self.requests = 0

    def read(self, method, params):
        if method not in ("getGenesisHash", "getMultipleAccounts", "getMinimumBalanceForRentExemption"):
            raise CheckError("unsupported diagnostic RPC method")
        for attempt in range(3):
            self.requests += 1
            payload = {"jsonrpc": "2.0", "id": self.requests, "method": method, "params": params}
            req = urllib.request.Request(
                self.url, data=json.dumps(payload).encode(),
                headers={"Content-Type": "application/json", "Accept": "application/json"},
            )
            retry_delay = 1 << attempt
            try:
                with self.opener.open(req, timeout=8) as response:
                    raw = response.read(MAX_BYTES + 1)
                if len(raw) > MAX_BYTES:
                    raise CheckError(f"{method}: RPC response exceeds diagnostic size limit")
                reply = json.loads(raw)
            except urllib.error.HTTPError as error:
                code = error.code
                retry_header = error.headers.get("Retry-After", "")
                error.close()
                if retry_header.isascii() and retry_header.isdigit() and len(retry_header) < 6:
                    retry_delay = max(retry_delay, int(retry_header))
                if code not in (429, 502, 503, 504) or attempt == 2 or retry_delay > 5:
                    raise CheckError(f"{method}: HTTP {code}; check provider availability/rate limit") from None
            except (urllib.error.URLError, OSError, http.client.HTTPException) as error:
                reason = getattr(error, "reason", error)
                if attempt == 2 or isinstance(reason, ssl.SSLError):
                    raise CheckError(f"{method}: {transport_hint(reason)}") from None
            except (ValueError, UnicodeDecodeError):
                raise CheckError(f"{method}: invalid RPC or proxy configuration, or invalid JSON response") from None
            else:
                if not isinstance(reply, dict) or reply.get("jsonrpc") != "2.0" or reply.get("id") != self.requests:
                    raise CheckError(f"{method}: malformed JSON-RPC envelope")
                if "error" not in reply:
                    if "result" not in reply:
                        raise CheckError(f"{method}: missing RPC result")
                    return reply["result"]
                err = reply["error"]
                code = err.get("code") if isinstance(err, dict) else None
                code = code if type(code) is int else "unknown"
                if code != -32016 or attempt == 2:
                    raise CheckError(f"{method}: RPC error code {code}") from None
            time.sleep(retry_delay)


def integer(value):
    try:
        number = int(value)
    except ValueError:
        raise argparse.ArgumentTypeError("expected an integer in lamports") from None
    if not 0 <= number <= U64_MAX:
        raise argparse.ArgumentTypeError(f"expected 0..{U64_MAX} lamports")
    return number


def clock_sample(bank, keys, minimum_slot):
    try:
        slot = bank["context"]["slot"]
        rows = bank["value"]
        if type(slot) is not int or slot <= 0 or slot < minimum_slot:
            raise ValueError()
        if not isinstance(rows, list) or len(rows) != len(keys):
            raise ValueError()
        clock = rows[keys.index(CLOCK)]
        if clock["owner"] != "Sysvar1111111111111111111111111111111111111" or clock["executable"] is not False:
            raise ValueError()
        encoded, encoding = clock["data"]
        data = base64.b64decode(encoded, validate=True)
        if encoding != "base64" or len(data) != 40 or struct.unpack_from("<Q", data)[0] != slot:
            raise ValueError()
        timestamp = struct.unpack_from("<q", data, 32)[0]
    except (ValueError, KeyError, TypeError, IndexError, struct.error, binascii.Error):
        raise CheckError("getMultipleAccounts: incomplete snapshot or Clock sysvar/context slot mismatch") from None
    age = time.time() - timestamp
    if age > MAX_AGE_SECONDS or age < -CLOCK_SKEW_SECONDS:
        raise CheckError(f"getMultipleAccounts: Clock at slot {slot} differs from local UTC by {age:.1f} s; verify RPC freshness and host time")
    return slot, timestamp


def core_quote(payload):
    try:
        proc = subprocess.run(
            [str(HELPER)], input=json.dumps(payload), text=True, capture_output=True,
            timeout=15, check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        raise CheckError(f"buyer_quote: {type(error).__name__}; use the complete Linux x86-64 archive with executable permissions") from None
    if proc.returncode:
        raise CheckError(f"buyer_quote exited {proc.returncode}: {proc.stderr.strip()[:360]}")
    try:
        result = json.loads(proc.stdout)
    except ValueError:
        raise CheckError("buyer_quote: invalid JSON output") from None
    if not isinstance(result, dict):
        raise CheckError("buyer_quote: incomplete response")
    return result


def check(rpc, options):
    genesis = rpc.read("getGenesisHash", [])
    if genesis != MAINNET_GENESIS:
        raise CheckError("getGenesisHash: RPC is not Solana Mainnet")
    keys = [CLOCK, *POOLS]
    floor = 0
    for read_number in range(1, MAX_BANK_READS + 1):
        config = {"commitment": "finalized", "encoding": "base64"}
        if floor:
            config["minContextSlot"] = floor
        bank = rpc.read("getMultipleAccounts", [keys, config])
        slot, timestamp = clock_sample(bank, keys, floor)
        result = core_quote({"pools": POOLS, "keys": keys, "bank": bank, **options})
        if result.get("status") == "need_accounts":
            requested = result.get("keys")
            if not isinstance(requested, list) or not all(isinstance(k, str) for k in requested):
                raise CheckError("buyer_quote: malformed account request")
            if (not 0 < len(requested) <= 100 or len(set(requested)) != len(requested)
                    or not set([CLOCK, *POOLS]).issubset(requested) or set(requested) == set(keys)):
                raise CheckError("buyer_quote: no valid next finalized account set (maximum 100)")
            keys, floor = requested, slot
            continue
        if (result.get("status") != "complete" or result.get("slot") != slot
                or result.get("clock_unix_timestamp") != timestamp):
            raise CheckError("buyer_quote: unexpected result or slot")
        counts = {"2": 0, "3": 0}
        for route in result["routes"]:
            legs = route["legs"]
            if route["decision"] != "unavailable":
                counts[str(len(legs))] += 1
            for leg in legs:
                for side in ("in", "out"):
                    symbol = TOKENS.get(leg[f"mint_{side}"])
                    if symbol:
                        leg[f"symbol_{side}"] = symbol
        return {
            "status": "complete", "cluster": "mainnet-beta", "commitment": "finalized",
            "slot": slot, "bank_age_seconds": round(time.time() - timestamp, 3),
            "quotes_calculated": result["quotes_calculated"], "quoted_by_legs": counts,
            "candidates_passing": result["candidates_passing"], "reasons": result["reasons"],
            "submitted": 0, "genesis_hash": genesis, "bank_reads": read_number,
            "rpc_requests": rpc.requests, "bank_accounts": len(keys), **result,
        }
    raise CheckError(f"account dependencies kept changing across {MAX_BANK_READS} finalized reads")


def print_summary(result):
    minimum = result["cost_model"]["min_net_lamports"]
    explanations = {
        "NET_MEETS_MINIMUM": f"passed: net after modeled costs was positive and met the {minimum:,}-lamport minimum.",
        "GROSS_NONPOSITIVE": "rejected: output was at or below input before network fees and tips.",
        "COSTS_CONSUME_GROSS": "rejected: modeled costs used up the gain from the swaps.",
        "NET_BELOW_MINIMUM": f"rejected: positive net was below the {minimum:,}-lamport minimum.",
        "QUOTE_UNAVAILABLE": "unavailable: the engine could not quote every swap.",
    }
    print(f"Finalized Solana Mainnet slot {result['slot']} | "
          f"Pools available: {result['pools_available']}/{result['pools_requested']}")
    for swaps in (2, 3):
        print(f"{swaps}-swap routes: {result['quoted_by_legs'][str(swaps)]} calculated")
        reasons = Counter(route["reason"] for route in result["routes"] if len(route["legs"]) == swaps)
        for reason, count in reasons.most_common():
            print(f"  {count} {explanations.get(reason, reason)}")
    if result["status"] == "no_complete_quotes":
        print("No complete quotes were available.")
    print(f"Transactions submitted: {result['submitted']} (read-only check).")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.ArgumentDefaultsHelpFormatter)
    parser.add_argument("--format", choices=("auto", "summary", "json"), default="auto",
                        help="auto prints a summary in a terminal and JSON when piped or redirected")
    for flag, default, meaning in (
        ("input", 10_000_000, "WSOL input per closed route"),
        ("base-fee", 5_000, "modeled base network fee"),
        ("priority-fee", 0, "modeled total priority fee"),
        ("tip", 15_000, "modeled tip"),
        ("min-net", 5_000, "minimum modeled net to pass this check"),
    ):
        parser.add_argument(f"--{flag}-lamports", type=integer, default=default, help=meaning)
    options = vars(parser.parse_args())
    output_format = options.pop("format")
    summary = output_format == "summary" or (output_format == "auto" and sys.stdout.isatty())
    options["amount_in_lamports"] = options.pop("input_lamports")
    if not options["amount_in_lamports"]:
        parser.error("--input-lamports must be positive")
    try:
        result = check(PublicRpc(os.environ.get("ARB_PROBE_RPC_URL", PUBLIC_RPC)), options)
    except CheckError as error:
        if summary:
            print(f"Market check unavailable: {error}", file=sys.stderr)
        else:
            print(json.dumps({"status": "unavailable", "error": str(error), "submitted": 0}), file=sys.stderr)
        return 2
    success = result["quotes_calculated"] > 0
    if not success:
        result["status"] = "no_complete_quotes"
    if summary:
        print_summary(result)
    else:
        print(json.dumps(result, indent=2, ensure_ascii=False))
    return 0 if success else 2


if __name__ == "__main__":
    sys.exit(main())
