"""Mainnet-only purchase messages. No signing material is used by this module."""
import base64
import hashlib
import json
from pathlib import Path
import struct
import urllib.request

PROFILE = {
    "provider": "solana-program", "network": "mainnet-beta", "currency": "USDC",
    "mint": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v", "amount_atomic": 299_000_000,
    "merchant": "DNyBUb8kpev1rHAH4nbeRUKBY3LwYePJZj1YcKNG2Dj3",
    "destination": "BufQ2xxv9J5Uk4HeNSKLBusqkN9Y6LwGZhcCbALDhuP4",
    "program": "Epkj9d6m2kvFmdAtCugaae6zdecfJxi1bbPnSwd4e1Dy",
    "program_sha256": "01eaba6893486bf06aed56f54e821df215199fa1aa1d80ec13dcb33b79538fbf"
}
ROOT = Path(__file__).resolve().parents[1]
PROGRAM, MINT, DEST = (PROFILE[k] for k in ("program", "mint", "destination"))
PRICE, MERCHANT = PROFILE["amount_atomic"], PROFILE["merchant"]
LEGACY_PRICE = 49_000_000
LEGACY_PROGRAM_SHA256 = "48b71e321cee2644ed8e88aa071d788795ab3daf8928a19c0889bfc8a6452b4a"
LICENSE_PRICES = (PRICE, LEGACY_PRICE)
TOKEN = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA"
ATA = "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL"
LOADER = "BPFLoaderUpgradeab1e11111111111111111111111"
SYSTEM = "11111111111111111111111111111111"
RPC = "https://api.mainnet-beta.solana.com"
GENESIS = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d"
MARKER = "pda:mainnet:v1"
FINAL = {"commitment": "finalized"}
ALPHABET = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
PRIME = 2**255 - 19
D = -121665 * pow(121666, -1, PRIME) % PRIME


class CheckoutError(Exception):
    pass


def require(ok, message):
    if not ok:
        raise CheckoutError(message)


def encode(raw):
    n = int.from_bytes(raw, "big")
    text = ""
    while n:
        n, i = divmod(n, 58)
        text = ALPHABET[i] + text
    return "1" * (len(raw) - len(raw.lstrip(b"\0"))) + text


def decode(text, n=32):
    require(isinstance(text, str) and n <= len(text) <= 2*n, "Invalid base58 length.")
    number = 0
    for ch in text:
        require(ch in ALPHABET, "Invalid base58 character.")
        number = number * 58 + ALPHABET.index(ch)
    require(number.bit_length() <= 8*n, "Invalid base58 encoding.")
    raw = number.to_bytes(n, "big")
    require(encode(raw) == text, "Noncanonical address.")
    return raw


def on_curve(raw):
    y = int.from_bytes(raw, "little") % 2**255
    yy = y*y % PRIME
    return pow((yy-1) * (D*yy+1) % PRIME, (PRIME-1)//2, PRIME) != PRIME-1


def derive(seeds, program):
    for bump in range(255, -1, -1):
        digest = hashlib.sha256(b"".join(seeds) + bytes([bump]) + decode(program) + b"ProgramDerivedAddress").digest()
        if not on_curve(digest):
            return encode(digest)
    raise CheckoutError("Cannot derive program address.")


def ata(wallet):
    return derive([decode(wallet), decode(TOKEN), decode(MINT)], ATA)


def terms(payer):
    require(on_curve(decode(payer)) and payer not in (MERCHANT, SYSTEM), "Use your own signing wallet.")
    require(ata(MERCHANT) == DEST, "Unexpected recipient.")
    return dict(payer=payer, program=PROGRAM, mint=MINT, amount=PRICE, merchant=MERCHANT,
                cluster=PROFILE["network"], source=ata(payer), destination=DEST,
                license=derive([b"rbe-license-v1", decode(payer)], PROGRAM))


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())


def rpc(name, params):
    require(name in {"getGenesisHash", "getEpochInfo", "getMultipleAccounts", "getLatestBlockhash",
                     "getMinimumBalanceForRentExemption", "getFeeForMessage", "simulateTransaction",
                     "sendTransaction"}, "Unsupported RPC method.")
    request = urllib.request.Request(RPC, data=json.dumps(dict(jsonrpc="2.0", id=1, method=name,
                                   params=params)).encode(), headers={"Content-Type": "application/json"})
    with HTTP.open(request, timeout=9) as response:
        payload = json.loads(response.read(256 * 1024))
    require(payload.get("id") == 1 and payload.get("jsonrpc") == "2.0" and "result" in payload
            and not payload.get("error"), "Mainnet request failed. Check the original order before trying again.")
    return payload["result"]


def profile():
    raw = json.loads((ROOT / "deployment/license-payment.json").read_text())
    require(raw == PROFILE and type(raw["amount_atomic"]) is int, "Payment profile differs from this build.")
    require(rpc("getGenesisHash", []) == GENESIS, "Wrong network. Do not pay.")


def data(row, owner):
    require(row and row["owner"] == owner and row["data"][1] == "base64" and
            row["executable"] is False, "Unexpected account owner or type.")
    return base64.b64decode(row["data"][0], validate=True)


def amount(row, wallet):
    raw = data(row, TOKEN)
    require(len(raw) == 165 and raw[:64] == decode(MINT)+decode(wallet) and raw[108] == 1,
            "The USDC account is not usable.")
    return int.from_bytes(raw[64:72], "little")


def grant(row, payer, slot, accepted_prices):
    raw = data(row, PROGRAM)
    require(len(raw) == 64 and raw[:40] == b"RBELIC01" + decode(payer) and
            int.from_bytes(raw[40:48], "little") in accepted_prices and raw[56:] == bytes(8)
            and 0 < int.from_bytes(raw[48:56], "little") <= slot and row["lamports"] > 0,
            "License record is invalid. No payment will be requested.")
    return int.from_bytes(raw[48:56], "little")


def decision(t, min_slot=0):
    programdata = derive([decode(PROGRAM)], LOADER)
    keys = [PROGRAM, programdata, t["license"], t["payer"], t["source"], DEST, MINT]
    result = rpc("getMultipleAccounts", [keys, dict(FINAL, encoding="base64", minContextSlot=min_slot)])
    slot = result["context"]["slot"]
    require(slot > 0 and slot >= min_slot, "Snapshot not finalized.")
    prog, elf, row, owner, source, dest, mint = result["value"]
    require(prog and prog["owner"] == LOADER and prog["executable"] is True
            and prog["data"][1] == "base64" and base64.b64decode(prog["data"][0], validate=True)
            == struct.pack("<I", 2) + decode(programdata), "License program unavailable.")
    binary = data(elf, LOADER)
    digest = hashlib.sha256(binary[45:]).hexdigest()
    require(binary[:4] == struct.pack("<I", 3) and digest in (PROFILE["program_sha256"], LEGACY_PROGRAM_SHA256),
            "Unexpected deployed code.")
    legacy_program = digest == LEGACY_PROGRAM_SHA256
    if row and row["owner"] == PROGRAM:
        accepted_prices = (LEGACY_PRICE,) if legacy_program else LICENSE_PRICES
        return dict(t, status="active", slot=slot, purchase_slot=grant(row, t["payer"], slot, accepted_prices))
    require(row is None or not data(row, SYSTEM), "Unexpected license address state.")
    if legacy_program:
        return dict(t, status="unavailable", slot=slot)
    require(owner is None or not data(owner, SYSTEM), "Expected a system wallet.")
    currency = data(mint, TOKEN)
    require(len(currency) == 82 and currency[44:46] == bytes([6,1]), "USDC mint not initialized.")
    amount(dest, MERCHANT)
    return dict(t, status="unpaid", slot=slot, sol=owner["lamports"] if owner else 0,
                usdc=amount(source, t["payer"]) if source else 0,
                existing=row["lamports"] if row else 0)


def message(t, blockhash):
    keys = [t["payer"], t["source"], DEST, t["license"], MINT, SYSTEM, TOKEN, PROGRAM]
    require(len(set(keys)) == 8 and t == terms(t["payer"]), "Wrong transaction accounts.")
    # One signer and one purchase. Opcode 2 commits the payer to this exact amount.
    return (bytes([1, 0, 4, 8]) + b"".join(map(decode, keys)) + decode(blockhash)
            + bytes([1, 7, 7, 0, 1, 4, 2, 3, 5, 6, 9, 2]) + struct.pack("<Q", t["amount"]))


def b64(b):
    return base64.b64encode(b).decode("ascii")


def quote(t, snapshot):
    block = rpc("getLatestBlockhash", [{"commitment": "confirmed"}])["value"]
    msg = message(t, block["blockhash"])
    fee = rpc("getFeeForMessage", [b64(msg), {"commitment": "confirmed"}])["value"]
    require(type(fee) is int and fee == 5000, "Unexpected base fee. Refresh before proceeding.")
    rent = rpc("getMinimumBalanceForRentExemption", [64, FINAL])
    reserve = rpc("getMinimumBalanceForRentExemption", [0, FINAL])
    require(type(rent) is int and type(reserve) is int and 0 < reserve < rent <= 2_000_000, "Unexpected rent.")
    deposit = max(0, rent - snapshot["existing"])
    ok = snapshot["sol"] >= deposit+fee+reserve and snapshot["usdc"] >= PRICE
    state = dict(snapshot, status="unpaid" if ok else "insufficient", fee=fee, deposit=deposit, reserve=reserve)
    return state, block, msg


def simulate(t, wire):
    resp = rpc("simulateTransaction", [b64(wire), {"encoding": "base64", "sigVerify": False,
                "commitment":"confirmed", "accounts":{"encoding":"base64","addresses":[t["license"]]}}])
    v = resp["value"]
    require(v["err"] is None and v.get("accounts") and len(v["accounts"]) == 1,
            "Simulation failed. No payment was submitted.")
    grant(v["accounts"][0], t["payer"], resp["context"]["slot"], (PRICE,))
