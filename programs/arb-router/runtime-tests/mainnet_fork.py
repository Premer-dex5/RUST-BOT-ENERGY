"""Capture public deployed ELF files, then simulate the unsigned fixtures offline.

Run with `uv run --with solders==0.28.0 python mainnet_fork.py ...`.
Only `capture-programs` uses RPC and only `getMultipleAccounts` is allowed.
"""

import argparse
import base64
import hashlib
import json
import struct
import urllib.request
from pathlib import Path

from solders.account import Account
from solders.clock import Clock
from solders.instruction import CompiledInstruction
from solders.litesvm import LiteSVM
from solders.message import MessageV0
from solders.pubkey import Pubkey
from solders.rent import Rent
from solders.transaction import VersionedTransaction
from solders.transaction_metadata import FailedTransactionMetadata


RPC = "https://api.mainnet-beta.solana.com"
UPGRADEABLE = "BPFLoaderUpgradeab1e11111111111111111111111"
LEGACY = {"BPFLoader2111111111111111111111111111111111", "BPFLoader1111111111111111111111111111111111"}
NATIVE = "NativeLoader1111111111111111111111111111111"
CLOCK = "SysvarC1ock11111111111111111111111111111111"
RENT = "SysvarRent111111111111111111111111111111111"
TOKEN_PROGRAMS = {"TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA", "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb"}


def get_accounts(addresses):
    body = json.dumps({
        "jsonrpc": "2.0", "id": 1, "method": "getMultipleAccounts",
        "params": [addresses, {"encoding": "base64", "commitment": "finalized"}],
    }).encode()
    request = urllib.request.Request(RPC, data=body, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(request, timeout=30) as response:
        reply = json.load(response)
    if "error" in reply:
        raise ValueError(f"mainnet account read failed: {reply['error']['code']}")
    result = reply["result"]
    return result["context"]["slot"], result["value"]


def deployed_elf(program, row, slot):
    data = base64.b64decode(row["data"])
    owner = row["owner"]
    updated = None
    if owner == UPGRADEABLE:
        if len(data) != 36 or struct.unpack_from("<I", data)[0] != 2:
            raise ValueError(f"invalid Program account for {program}")
        program_data = str(Pubkey.from_bytes(data[4:]))
        if program_data != str(Pubkey.find_program_address([bytes(Pubkey.from_string(program))],
                                                           Pubkey.from_string(UPGRADEABLE))[0]):
            raise ValueError(f"incorrect ProgramData address for {program}")
        slot, (row,) = get_accounts([program_data])
        if row is None or row["owner"] != owner or row["executable"]:
            raise ValueError(f"invalid ProgramData owner for {program}")
        data = base64.b64decode(row["data"][0])
        tag, updated = struct.unpack_from("<IQ", data)
        if tag != 3:
            raise ValueError(f"invalid ProgramData discriminator for {program}")
        data = data[45:]
    elif owner not in LEGACY:
        raise ValueError(f"unsupported executable owner {owner} for {program}")
    if not data.startswith(b"\x7fELF"):
        raise ValueError(f"mainnet program {program} has no ELF prefix")
    return data, slot, updated


def read_fixtures(directory):
    fixtures = [json.loads(path.read_bytes()) for path in sorted(directory.glob("[0-9][0-9].json"))]
    if not fixtures:
        raise ValueError("no exported fixtures found")
    return fixtures


def capture_programs(fixtures, directory):
    program_accounts = {}
    for fixture in fixtures:
        for row in fixture["accounts"]:
            if not row["executable"] or row["owner"] == NATIVE:
                continue
            previous = program_accounts.get(row["address"])
            if previous is not None and previous[0] != row:
                raise ValueError(f"executable header changed between snapshots: {row['address']}")
            program_accounts[row["address"]] = (row, fixture["slot"])
    directory.mkdir(parents=True, exist_ok=True)
    artifacts = {}
    for program, (row, quote_slot) in sorted(program_accounts.items()):
        data, read_slot, updated = deployed_elf(program, row, quote_slot)
        (directory / f"{program}.so").write_bytes(data)
        artifacts[program] = {"loader": row["owner"], "observation_slot": read_slot,
                              "deployment_slot": updated, "sha256": hashlib.sha256(data).hexdigest(),
                              "bytes": len(data)}
    (directory / "manifest.json").write_text(json.dumps(artifacts, indent=2), encoding="utf-8")


def make_vm(fixture, program_dir, programs, router_bytes):
    vm = LiteSVM().with_sigverify(False).with_blockhash_check(False).with_log_bytes_limit(100_000)
    vm.warp_to_slot(fixture["slot"])
    for row in fixture["accounts"]:
        key = Pubkey.from_string(row["address"])
        owner = Pubkey.from_string(row["owner"])
        if row["executable"]:
            if row["owner"] == NATIVE:
                continue
            program = programs[row["address"]]
            data = (program_dir / f"{row['address']}.so").read_bytes()
            if program["deployment_slot"] is not None and program["deployment_slot"] > fixture["slot"]:
                raise ValueError(f"program upgraded after the fixture slot: {key}")
            if hashlib.sha256(data).hexdigest() != program["sha256"]:
                raise ValueError(f"ELF checksum mismatch for {key}")
            vm.add_program_with_loader(key, data, owner)
        else:
            data = base64.b64decode(row["data"])
            if row["address"] == CLOCK:
                clock = Clock.from_bytes(data)
                if clock.slot != fixture["slot"]:
                    raise ValueError("snapshot Clock differs from RPC slot")
                vm.set_clock(clock)
            elif row["address"] == RENT:
                vm.set_rent(Rent.from_bytes(data))
            else:
                vm.set_account(key, Account(row["lamports"], data, owner, False, 0))
    if router_bytes is not None:
        vm.add_program(Pubkey.from_string(fixture["router_program"]), router_bytes)
    return vm


def cpi_amount_trace(fixture, transaction, meta):
    accounts = {row["address"]: row for row in fixture["accounts"]}
    message = transaction.message
    keys = [str(key) for key in message.account_keys]
    writable, readonly = [], []
    for lookup in message.address_table_lookups:
        table = base64.b64decode(accounts[str(lookup.account_key)]["data"])[56:]
        for indices, target in ((lookup.writable_indexes, writable), (lookup.readonly_indexes, readonly)):
            target.extend(str(Pubkey.from_bytes(table[index * 32:(index + 1) * 32])) for index in indices)
    keys.extend(writable)
    keys.extend(readonly)
    payer = bytes(Pubkey.from_string(fixture["payer"]))
    payer_tokens = {key for key, row in accounts.items() if row["owner"] in TOKEN_PROGRAMS
                    and base64.b64decode(row["data"])[32:64] == payer}
    router_id = fixture["router_program"]
    trace = []
    for outer, children in zip(message.instructions, meta.inner_instructions()):
        if keys[outer.program_id_index] != router_id:
            continue
        for child in children:
            ix = child.instruction()
            invoked = keys[ix.program_id_index]
            depth = child.stack_height()
            if depth == 2:
                offset = outer.data[10 + len(trace) * 8 + 1]
                trace.append({"program": invoked, "patched_input": struct.unpack_from("<Q", ix.data, offset)[0],
                              "wallet_token_transfers": []})
            if depth <= 2 or not trace or invoked not in TOKEN_PROGRAMS:
                continue
            match ix.data[0], len(ix.data):
                case 3, 9:
                    destination_index = 1
                case 12, 10:
                    destination_index = 2
                case _:
                    continue
            source = keys[ix.accounts[0]]
            destination = keys[ix.accounts[destination_index]]
            if source not in payer_tokens and destination not in payer_tokens:
                continue
            trace[-1]["wallet_token_transfers"].append({
                "source": source, "destination": destination, "token_program": invoked,
                "instruction_amount": struct.unpack_from("<Q", ix.data, 1)[0],
            })
    return trace


def insert_stale_transit_inputs(fixture, transaction):
    message = transaction.message
    instructions = list(message.instructions)
    router_id = Pubkey.from_string(fixture["router_program"])
    for index, ix in enumerate(instructions):
        if message.account_keys[ix.program_id_index] != router_id:
            continue
        data = bytearray(ix.data)
        count = data[1]
        start = 10 + count * 8
        stale = []
        for leg in range(count):
            layout = 10 + leg * 8
            offset = start + data[layout + 1]
            if leg:
                encoded = struct.unpack_from("<Q", data, offset)[0]
                estimate = encoded + max(encoded // 100, 1)
                struct.pack_into("<Q", data, offset, estimate)
                stale.append(estimate)
            start += data[layout + 3]
        instructions[index] = CompiledInstruction(ix.program_id_index, bytes(data), ix.accounts)
        variant = MessageV0(message.header, message.account_keys, message.recent_blockhash,
                            instructions, message.address_table_lookups)
        return VersionedTransaction.populate(variant, transaction.signatures), stale
    raise ValueError("CPI fixture message does not invoke its router")


def simulate_case(fixture, program_dir, programs, router_bytes):
    vm = make_vm(fixture, program_dir, programs, router_bytes)
    results = {}
    for path in ("direct", "cpi"):
        tx = VersionedTransaction.from_bytes(base64.b64decode(fixture[f"{path}_v0"]))
        if len(tx.signatures) != 1 or bytes(tx.signatures[0]) != bytes(64):
            raise ValueError("fork simulation requires a zero placeholder signature")
        outcome = vm.simulate_transaction(tx)
        meta = outcome.meta()
        failure = str(outcome.err()) if isinstance(outcome, FailedTransactionMetadata) else None
        logs = meta.logs()
        out = {"failure": failure, "cu": meta.compute_units_consumed(), "logs": logs,
               "wire_bytes": len(bytes(tx))}
        if path == "cpi":
            out["amount_trace"] = cpi_amount_trace(fixture, tx, meta)
            wsol = fixture["wsol_ata"]
            transfers = [item for leg in out["amount_trace"] for item in leg["wallet_token_transfers"]]
            if any(row["source"] == wsol for row in transfers) and any(row["destination"] == wsol for row in transfers):
                out["wsol_gain_before_any_rollback_lamports"] = sum(
                    row["instruction_amount"] * ((row["destination"] == wsol) - (row["source"] == wsol))
                    for row in transfers
                )
        if failure is None:
            wsol = Pubkey.from_string(fixture["wsol_ata"])
            before = struct.unpack_from("<Q", vm.get_account(wsol).data, 64)[0]
            after = next((struct.unpack_from("<Q", acc.data, 64)[0]
                          for address, acc in outcome.post_accounts() if address == wsol), before)
            out["wsol_gain_lamports"] = after - before
        results[path] = out
    logs = results["cpi"]["logs"]
    cpi_dex = [line.split()[1] for line in logs if line.startswith("Program ") and line.endswith(" invoke [2]")]
    expected = [leg["program"] for leg in fixture["cpi_legs"]]
    router = fixture["router_program"]
    final_guard = f"Program {router} failed: custom program error: 0x1" in logs
    route_succeeded = results["cpi"]["failure"] is None
    cpi_tx = VersionedTransaction.from_bytes(base64.b64decode(fixture["cpi_v0"]))
    stale_tx, stale_inputs = insert_stale_transit_inputs(fixture, cpi_tx)
    stale_outcome = vm.simulate_transaction(stale_tx)
    stale_failure = str(stale_outcome.err()) if isinstance(stale_outcome, FailedTransactionMetadata) else None
    stale_trace = cpi_amount_trace(fixture, stale_tx, stale_outcome.meta())
    patched = [leg["patched_input"] for leg in stale_trace[1:]]
    stale_replaced = (len(stale_inputs) == len(patched)
                      and all(encoded != observed for encoded, observed in zip(stale_inputs, patched))
                      and stale_trace == results["cpi"]["amount_trace"] and stale_failure == results["cpi"]["failure"])
    results.update({"case": fixture["case"], "slot": fixture["slot"], "minimum_wsol_gain": fixture["minimum_wsol_gain"],
                    "offchain_leg_quotes": fixture["cpi_legs"], "expected_cpi": expected,
                    "observed_cpi": cpi_dex, "all_dex_cpis_completed": cpi_dex == expected and all(
                        logs.count(f"Program {program} success") >= expected.count(program) for program in expected
                    ), "final_gain_guard": final_guard, "route_succeeded": route_succeeded,
                    "stale_estimate_control": {"encoded_transit_inputs": stale_inputs, "actual_transit_inputs": patched,
                                               "all_replaced_by_actual_balances": stale_replaced}})
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["capture-programs", "simulate"])
    parser.add_argument("fixtures", type=Path)
    parser.add_argument("programs", type=Path)
    parser.add_argument("--router-elf", type=Path)
    args = parser.parse_args()
    fixtures = read_fixtures(args.fixtures)
    if args.action == "capture-programs":
        capture_programs(fixtures, args.programs)
        return
    if args.router_elf is None:
        parser.error("--router-elf is required for offline simulation")
    router = args.router_elf.read_bytes()
    programs = json.loads((args.programs / "manifest.json").read_bytes())
    results = [simulate_case(fixture, args.programs, programs, router) for fixture in fixtures]
    print(json.dumps({"router_sha256": hashlib.sha256(router).hexdigest(), "cases": results}, indent=2))
    if not all(row["all_dex_cpis_completed"] and row["stale_estimate_control"]["all_replaced_by_actual_balances"]
               and row["direct"]["failure"] is None and (row["route_succeeded"] or row["final_gain_guard"])
               for row in results):
        raise SystemExit(2)


if __name__ == "__main__":
    main()
