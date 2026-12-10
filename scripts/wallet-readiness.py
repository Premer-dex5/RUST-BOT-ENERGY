#!/usr/bin/env python3
"""Verify the licensed payer and estimate its funding floor from public finalized accounts."""
import argparse
import base64
import hashlib
import importlib
import json
from pathlib import Path
import subprocess
import sys
import tomllib

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))
import pay_license as pay

market = importlib.import_module("check-market")
SYSTEM = "11111111111111111111111111111111"
WSOL = "So11111111111111111111111111111111111111112"
CLASSIC = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA"
ASSOCIATED = "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL"
P = 2**255 - 19
D = -121665 * pow(121666, -1, P) % P


def key_bytes(s):
    n = 0
    for char in s:
        n = n * 58 + pay.ALPHABET.index(char)
    return n.to_bytes(32, "big")


def wsol_ata(payer):
    # These are the same public PDA seeds as maintenance::canonical_ata.
    prefix = key_bytes(payer) + key_bytes(CLASSIC) + key_bytes(WSOL)
    suffix = key_bytes(ASSOCIATED) + b"ProgramDerivedAddress"
    for bump in range(255, -1, -1):
        digest = hashlib.sha256(prefix + bytes([bump]) + suffix).digest()
        y = int.from_bytes(digest, "little") % 2**255
        yy = y * y % P
        # A compressed Edwards point exists iff (y²−1)/(d*y²+1) is a square.
        if pow((yy - 1) * (D * yy + 1) % P, (P - 1) // 2, P) == P - 1:
            n = int.from_bytes(digest, "big")
            chars = []
            while n:
                n, digit = divmod(n, 58)
                chars.append(pay.ALPHABET[digit])
            return "1" * (len(digest) - len(digest.lstrip(b"\0"))) + "".join(reversed(chars))
    raise ValueError("could not derive canonical WSOL ATA")


def number(value):
    if type(value) is not int or not 0 <= value <= market.U64_MAX:
        raise ValueError("expected an unsigned lamport amount")
    return value


def account(row, owner, size):
    if row["owner"] != owner or row["executable"] is not False:
        raise ValueError("unexpected account owner or executable flag")
    data, encoding = row["data"]
    if encoding != "base64" or not isinstance(data, str):
        raise ValueError("unexpected account encoding")
    raw = base64.b64decode(data, validate=True)
    if len(raw) != size:
        raise ValueError("unexpected account size")
    return number(row["lamports"]), raw


def snapshot(rpc, payer):
    if rpc.read("getGenesisHash", []) != market.MAINNET_GENESIS:
        raise market.CheckError("RPC is not Solana Mainnet")
    ata = wsol_ata(payer)
    result = rpc.read("getMultipleAccounts", [[payer, ata], {"commitment": "finalized", "encoding": "base64"}])
    slot = number(result["context"]["slot"])
    if not slot:
        raise ValueError("missing finalized slot")
    native, wrapped = result["value"]
    sol = 0 if native is None else account(native, SYSTEM, 0)[0]
    if wrapped is None:
        return slot, sol, ata, False, 0, 0
    backing, data = account(wrapped, CLASSIC, 165)
    # SPL Token Account, as checked by maintenance::read_ata and wsol_shortfall.
    if (data[:32] != key_bytes(WSOL) or data[32:64] != key_bytes(payer)
            or data[108] != 1 or data[109:113] != b"\1\0\0\0"):
        raise ValueError("invalid native WSOL token account")
    amount = int.from_bytes(data[64:72], "little")
    backing -= int.from_bytes(data[113:121], "little")
    if backing < amount:
        raise ValueError("insufficient WSOL backing")
    return slot, sol, ata, True, amount, backing


def assess(report, raw, expected, target, rpc):
    payer, token = pay.config_values(raw)
    pay.check_payer(payer)
    if expected is not None and payer != pay.check_payer(expected):
        report["activation"] = "payer_mismatch"
        raise ValueError("local public address differs from wallet.payer")
    pay.verify(token, payer)
    report.update(activation="verified", payer=payer)
    config = tomllib.loads(raw.decode())
    floor = number(config["routing"]["min_amount_in_lamports"])
    cap = number(config["routing"]["max_trade_input_lamports"])
    reserve = number(config["wallet"]["native_reserve_lamports"])
    selected = floor if target is None else number(target)
    if not 0 < floor <= selected <= cap:
        raise ValueError("target outside configured routing bounds")
    report.update(target_wsol_lamports=selected, target_source="configured_floor" if target is None else "explicit",
                  max_trade_input_lamports=cap, native_reserve_lamports=reserve)
    slot, sol, ata, exists, wsol, backing = snapshot(rpc, payer)
    wrap = max(0, selected - backing)
    report.update(slot=slot, native_sol_lamports=sol, wsol_ata=ata, wsol_ata_exists=exists,
                  wsol_lamports=wsol, wsol_unsynced_lamports=backing - wsol, wrap_lamports=wrap)
    rent = 0
    if not exists:
        rent = number(rpc.read("getMinimumBalanceForRentExemption", [165, {"commitment": "finalized"}]))
        if not rent:
            raise ValueError("missing rent estimate")
    report.update(status="observed", wsol_ata_rent_lamports=rent,
                  native_topup_lower_bound_lamports=max(0, reserve + wrap + rent - sol))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, default=Path("config.toml"))
    parser.add_argument("--expect-payer", help="public address shown by the buyer's local wallet")
    parser.add_argument("--target-wsol-lamports", type=market.integer,
                        help="use a size admitted by your strategy; default is the stock TOML lower bound")
    args = parser.parse_args()
    report = dict(status="unavailable", activation="not_verified", local_probe_required_sol_lamports=0,
                  local_probe_required_wsol_lamports=0, exact_live_topup_lamports=None,
                  native_topup_lower_bound_lamports=None, wsol_ata_rent_lamports=None,
                  unpriced=["other_token_accounts", "lookup_tables", "setup_message_fees",
                            "first_trade_network_fee_and_tip", "router_deployment_if_needed"])
    try:
        raw = pay.private_read(args.config)
        assess(report, raw, args.expect_payer, args.target_wsol_lamports, market.PublicRpc(market.PUBLIC_RPC))
    except market.CheckError as error:
        report["error"] = str(error)  # sanitized at the RPC boundary
    except pay.CheckoutError:
        report["error"] = "Check configuration permissions, wallet.payer and the installed wallet-bound license."
    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError):
        # TOML parser errors and subprocess diagnostics can contain private config values.
        report["error"] = ("Public wallet does not match wallet.payer." if report["activation"] == "payer_mismatch"
                           else "Incomplete or incompatible config, verifier, RPC account data, or WSOL target.")
    print(json.dumps(report, indent=2))
    return 0 if report["status"] == "observed" else 2


if __name__ == "__main__":
    sys.exit(main())
