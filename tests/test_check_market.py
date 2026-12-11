"""Transport and finalized-bank boundaries of the buyer's read-only market check."""
import base64
import contextlib
from copy import deepcopy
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


def quote_result(outcomes):
    routes = []
    calculated = {"2": 0, "3": 0}
    reasons = {}
    for legs, decision, reason in outcomes:
        routes.append({"legs": [{} for _ in range(legs)], "decision": decision, "reason": reason})
        if decision != "unavailable":
            calculated[str(legs)] += 1
        reasons[reason] = reasons.get(reason, 0) + 1
    return {
        "status": "complete", "slot": 123, "cluster": "mainnet-beta", "commitment": "finalized",
        "pools_requested": 4, "pools_available": 3,
        "pools_unavailable": [{"pool": "example", "reason": "missing account"}],
        "quoted_by_legs": calculated, "quotes_calculated": sum(calculated.values()),
        "quotes_unavailable": len(routes) - sum(calculated.values()), "routes_considered": len(routes),
        "candidates_passing": sum(row["decision"] == "passes_model" for row in routes),
        "reasons": reasons, "routes": routes, "cost_model": {"min_net_lamports": 42}, "submitted": 0,
    }


class MarketOutputTests(unittest.TestCase):
    def run_cli(self, result, *args, tty=False):
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.ExitStack() as stack:
            stack.enter_context(patch.object(market.sys, "argv", ["check-market.py", *args]))
            stack.enter_context(patch.object(market, "PublicRpc"))
            check = stack.enter_context(patch.object(market, "check"))
            stack.enter_context(patch.object(stdout, "isatty", return_value=tty))
            stack.enter_context(contextlib.redirect_stdout(stdout))
            stack.enter_context(contextlib.redirect_stderr(stderr))
            if isinstance(result, market.CheckError):
                check.side_effect = result
            else:
                check.return_value = deepcopy(result)
            code = market.main()
        return code, stdout.getvalue(), stderr.getvalue(), check.call_args.args[1]

    def test_summary_groups_outcomes_by_swap_count_and_preserves_quote_options(self):
        result = quote_result([
            (2, "passes_model", "NET_MEETS_MINIMUM"), (2, "rejected", "COSTS_CONSUME_GROSS"),
            (3, "rejected", "NET_BELOW_MINIMUM"), (3, "rejected", "NET_BELOW_MINIMUM"),
            (3, "rejected", "GROSS_NONPOSITIVE"), (3, "unavailable", "QUOTE_UNAVAILABLE"),
        ])
        code, stdout, stderr, options = self.run_cli(
            result, "--format", "summary", "--input-lamports", "99", "--base-fee-lamports", "4",
            "--priority-fee-lamports", "3", "--tip-lamports", "2", "--min-net-lamports", "42",
        )
        self.assertEqual(options, {"amount_in_lamports": 99, "base_fee_lamports": 4,
                                   "priority_fee_lamports": 3, "tip_lamports": 2, "min_net_lamports": 42})
        self.assertEqual((code, stderr), (0, ""))
        self.assertEqual(stdout.splitlines()[0], "Finalized Solana Mainnet slot 123 | Pools available: 3/4")
        _, rest = stdout.split("2-swap routes: 2 calculated")
        two, three = rest.split("3-swap routes: 3 calculated")
        self.assertRegex(two, r"(?im)^  1 passed[^\n]*\b42\b")
        self.assertRegex(two, r"(?im)^  1 rejected[^\n]*cost")
        self.assertRegex(three, r"(?im)^  2 rejected[^\n]*\b42\b")
        self.assertIn("  1 rejected: output was at or below input before network fees and tips.", three.splitlines())
        self.assertRegex(three, r"(?im)^  1 unavailable")
        self.assertIn("Transactions submitted: 0", stdout)

    def test_json_is_preserved_in_pipes_and_when_requested_in_a_terminal(self):
        result = quote_result([(2, "rejected", "GROSS_NONPOSITIVE")])
        for args, tty in (((), False), (("--format", "auto"), False), (("--format", "json"), True)):
            with self.subTest(args=args, tty=tty):
                code, stdout, stderr, _ = self.run_cli(result, *args, tty=tty)
                self.assertEqual((code, stderr), (0, ""))
                self.assertEqual(json.loads(stdout), result)
        code, stdout, stderr, _ = self.run_cli(result, tty=True)
        self.assertEqual((code, stderr), (0, ""))
        self.assertIn("2-swap routes: 1 calculated", stdout)
        self.assertIn("rejected", stdout.lower())

    def test_no_complete_quotes_preserves_observed_slot_and_missing_routes(self):
        result = quote_result([(3, "unavailable", "QUOTE_UNAVAILABLE")])
        code, stdout, stderr, _ = self.run_cli(result, "--format", "summary")
        self.assertEqual((code, stderr), (2, ""))
        self.assertIn("No complete quotes", stdout)
        self.assertIn("slot 123", stdout)
        self.assertIn("3-swap routes: 0 calculated", stdout)
        self.assertIn("unavailable", stdout.lower())

    def test_unavailable_stays_on_stderr_and_does_not_invent_a_snapshot(self):
        message = "getGenesisHash: HTTP 429"
        for tty, args, is_json in ((True, (), False), (False, (), True), (True, ("--format", "json"), True),
                                   (False, ("--format", "summary"), False)):
            with self.subTest(tty=tty, args=args):
                code, stdout, stderr, _ = self.run_cli(market.CheckError(message), *args, tty=tty)
                self.assertEqual((code, stdout), (2, ""))
                if is_json:
                    self.assertEqual(json.loads(stderr), {"status": "unavailable", "error": message, "submitted": 0})
                else:
                    self.assertIn(message, stderr)
                    self.assertNotRegex(stderr, r"(?i)slot\s+\d|\d+\s+calculated|pools available:\s*\d")


if __name__ == "__main__":
    unittest.main()
