"""Transport and finalized-bank boundaries of the buyer's read-only market check."""
import base64
import contextlib
from importlib.util import module_from_spec, spec_from_file_location
import io
import json
from pathlib import Path
import struct
import unittest
from unittest.mock import patch
from urllib.error import HTTPError, URLError


spec = spec_from_file_location("check_market", Path(__file__).resolve().parents[1] / "scripts/check-market.py")
market = module_from_spec(spec)
spec.loader.exec_module(market)


def snapshot(keys, slot, timestamp):
    clock = struct.pack("<QqQQq", slot, 0, 0, 0, timestamp)
    record = {
        "owner": "Sysvar1111111111111111111111111111111111111",
        "executable": False, "data": [base64.b64encode(clock).decode(), "base64"],
    }
    return {"context": {"slot": slot}, "value": [record if key == market.CLOCK else None for key in keys]}


class MarketCheckTests(unittest.TestCase):
    def test_only_the_last_bank_reaches_quote_with_a_monotone_floor(self):
        requests, core_banks = [], []
        added = "11111111111111111111111111111111"

        class FakeRpc:
            requests = 3

            def read(self, method, params):
                requests.append((method, params))
                if method == "getGenesisHash":
                    return market.MAINNET_GENESIS
                return snapshot(params[0], 101 + len(requests), 2_000)

        def core(payload):
            core_banks.append(payload)
            if len(core_banks) == 1:
                return {"status": "need_accounts", "keys": [*payload["keys"], added]}
            return {
                "status": "complete", "slot": 104, "clock_unix_timestamp": 2_000,
                "routes": [], "quotes_calculated": 0, "candidates_passing": 0, "reasons": {},
            }

        with patch.object(market.time, "time", return_value=2_001), patch.object(market, "core_quote", core):
            result = market.check(FakeRpc(), {"amount_in_lamports": 10_000_000})
        self.assertEqual(["getGenesisHash", "getMultipleAccounts", "getMultipleAccounts"], [r[0] for r in requests])
        self.assertNotIn("minContextSlot", requests[1][1][1])
        self.assertEqual(103, requests[2][1][1]["minContextSlot"])
        self.assertEqual(104, core_banks[1]["bank"]["context"]["slot"])
        self.assertEqual(len(core_banks[1]["keys"]), len(core_banks[1]["bank"]["value"]))
        self.assertEqual((104, 0), (result["slot"], result["submitted"]))

    def test_invalid_url_does_not_echo_private_path_or_query(self):
        private_url = "https://[secret-for-test]/private-token"
        with self.assertRaisesRegex(market.CheckError, "valid HTTPS") as caught:
            market.PublicRpc(private_url)
        self.assertNotIn("secret-for-test", str(caught.exception))

    def test_stale_clock_and_incoherent_bank_are_rejected(self):
        keys = [market.CLOCK]
        bank = snapshot(keys, 123, 2_000)
        with patch.object(market.time, "time", return_value=2_500), self.assertRaisesRegex(market.CheckError, "freshness"):
            market.clock_sample(bank, keys, 123)
        bank["context"]["slot"] += 1
        with self.assertRaisesRegex(market.CheckError, "mismatch"):
            market.clock_sample(bank, keys, 123)

    def test_zero_quotes_is_a_failed_check_and_zero_candidates_can_succeed(self):
        for count, exit_code, status in ((0, 2, "no_complete_quotes"), (2, 0, "complete")):
            with self.subTest(count=count):
                output = io.StringIO()
                with patch.object(market.sys, "argv", ["check-market.py"]), patch.object(
                    market, "check", return_value={"status": "complete", "quotes_calculated": count, "candidates_passing": 0}
                ), contextlib.redirect_stdout(output):
                    self.assertEqual(market.main(), exit_code)
                self.assertEqual(json.loads(output.getvalue())["status"], status)

    def test_transport_failure_has_stage_and_never_echoes_a_private_url(self):
        private_url = "https://example.invalid/?access=secret-for-test"
        rpc = market.PublicRpc(private_url)
        with patch.object(rpc.opener, "open", side_effect=URLError(ConnectionRefusedError(private_url))), patch.object(market.time, "sleep"):
            with self.assertRaisesRegex(market.CheckError, "getGenesisHash: connection refused") as caught:
                rpc.read("getGenesisHash", [])
        self.assertNotIn("secret-for-test", str(caught.exception))
        self.assertEqual(rpc.requests, 3)

    def test_long_provider_retry_after_does_not_trigger_a_rapid_retry(self):
        rpc = market.PublicRpc(market.PUBLIC_RPC)
        rate_limit = HTTPError(market.PUBLIC_RPC, 429, "busy", {"Retry-After": "30"}, None)
        with patch.object(rpc.opener, "open", side_effect=rate_limit), self.assertRaisesRegex(market.CheckError, "HTTP 429"):
            rpc.read("getGenesisHash", [])
        self.assertEqual(rpc.requests, 1)


if __name__ == "__main__":
    unittest.main()
