#!/usr/bin/env python3
"""Public, deterministic wallet snapshots. No RPC connections or keypairs."""
import base64
import importlib
from pathlib import Path
import sys
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
wallet = importlib.import_module("wallet-readiness")
PAYER = "7d3y2WdzxE7CfsWjkGy3WndkvZcj1EHMkzKJiFPiDecH"
CONFIG = f"""license_key = "test-fixture"
[wallet]
payer = "{PAYER}"
native_reserve_lamports = 50000000
[routing]
min_amount_in_lamports = 10000000
max_trade_input_lamports = 50000000
""".encode()


def account(owner, lamports, data=b""):
    return {"owner": owner, "lamports": lamports, "executable": False,
            "data": [base64.b64encode(data).decode(), "base64"]}


def wrapped(amount, backing, owner=PAYER):
    rent = 2040000
    data = bytearray(165)
    data[:32] = wallet.key_bytes(wallet.WSOL)
    data[32:64] = wallet.key_bytes(owner)
    data[64:72] = amount.to_bytes(8, "little")
    data[108:113] = b"\1\1\0\0\0"
    data[113:121] = rent.to_bytes(8, "little")
    return account(wallet.CLASSIC, rent + backing, data)


class WalletTests(unittest.TestCase):
    def test_derivation_matches_solana_pubkey_with_multiple_bumps(self):
        # solana-pubkey 4.4.0, Pubkey::find_program_address, bumps 253, 251 and 255.
        for owner, address in [(PAYER, "9GvWBhKAvYWVQmSVURixEsZ5cLSVz21DmVbFSGQP9jnx"),
                               (wallet.WSOL, "5o9nTwSiofKC5DnLiv2gsjPYmGNgh2hAjieyAzyUuwi2"),
                               (wallet.CLASSIC, "5a7YdcqrFf8iT3QEuoH5uaKq9CUhyRAqNdagi1DiurEs")]:
            self.assertEqual(wallet.wsol_ata(owner), address)

    def assess(self, native, token, *, target=None, rent=2039280):
        rpc = Mock()
        rpc.read.side_effect = [wallet.market.MAINNET_GENESIS, {"context": {"slot": 100}, "value": [native, token]}, rent]
        result = {}
        with patch.object(wallet.pay, "verify") as verify:
            wallet.assess(result, CONFIG, PAYER, target, rpc)
        verify.assert_called_once_with("test-fixture", PAYER)
        self.assertEqual(rpc.read.call_args_list[1].args,
                         ("getMultipleAccounts", [[PAYER, wallet.wsol_ata(PAYER)],
                                                   {"commitment": "finalized", "encoding": "base64"}]))
        if token is not None:
            self.assertEqual(rpc.read.call_count, 2)
        return result

    def test_new_wallet_adds_rent_once_and_counts_wrap_once(self):
        result = self.assess(None, None)
        self.assertEqual(result["native_topup_lower_bound_lamports"], 62039280)
        self.assertEqual(result["wsol_lamports"], 0)
        self.assertFalse(result["wsol_ata_exists"])
        self.assertEqual(result["wsol_ata_rent_lamports"], 2039280)

    def test_existing_wallet_counts_unsynced_backing_without_crediting_it_as_spendable(self):
        result = self.assess(account(wallet.SYSTEM, 48_000_000), wrapped(4_000_000, 6_000_000))
        self.assertEqual(result["wsol_lamports"], 4_000_000)
        self.assertEqual(result["wsol_unsynced_lamports"], 2_000_000)
        self.assertEqual(result["wrap_lamports"], 4_000_000)
        self.assertEqual(result["native_topup_lower_bound_lamports"], 6_000_000)

    def test_selected_target_and_surplus(self):
        result = self.assess(account(wallet.SYSTEM, 25_000_000), wrapped(60_000_000, 60_000_000), target=50_000_000)
        self.assertEqual(result["wrap_lamports"], 0)
        self.assertEqual(result["native_topup_lower_bound_lamports"], 25_000_000)
        self.assertEqual(self.assess(account(wallet.SYSTEM, 60_000_000), wrapped(0, 0))["native_topup_lower_bound_lamports"], 0)

    def test_invalid_funding_sources_are_unknown(self):
        for native, token in [(account(wallet.CLASSIC, 999), None), (None, wrapped(150, 100)),
                              (None, wrapped(15, 15, owner=wallet.WSOL))]:
            with self.assertRaises(ValueError):
                self.assess(native, token)
        with self.assertRaises(ValueError):
            self.assess(None, None, rent=0)

    def test_config_licensing_and_cluster_gates(self):
        rpc = Mock()
        result = {}
        with self.assertRaises(ValueError):
            wallet.assess(result, CONFIG, wallet.WSOL, None, rpc)
        self.assertEqual(result["activation"], "payer_mismatch")
        rpc.read.assert_not_called()
        with patch.object(wallet.pay, "verify", side_effect=wallet.pay.CheckoutError("invalid")):
            with self.assertRaises(wallet.pay.CheckoutError):
                wallet.assess({}, CONFIG, PAYER, None, rpc)
        rpc.read.assert_not_called()
        with patch.object(wallet.pay, "verify"):
            for target in [0, 9_999_999, 50_000_001]:
                with self.assertRaises(ValueError):
                    wallet.assess({}, CONFIG, PAYER, target, rpc)
            rpc.read.assert_not_called()
            rpc.read.return_value = "devnet"
            with self.assertRaises(wallet.market.CheckError):
                wallet.assess({}, CONFIG, PAYER, None, rpc)
            rpc.read.assert_called_once_with("getGenesisHash", [])


if __name__ == "__main__":
    unittest.main()
