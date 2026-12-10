#!/usr/bin/env python3
"""Offline client contract tests. Real transfers and hosted orders are outside this suite."""
import contextlib
from http.client import RemoteDisconnected
import io
import json
import os
from pathlib import Path
import socket
import ssl
import tempfile
import unittest
from unittest import mock
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import pay_license as pay

PAYER = "So11111111111111111111111111111111111111112"
ORDER_ID = "test0000000000000000000000000000"


class CheckoutTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.config = self.root / "config.toml"
        self.origin = pay.service_origin()
        self.page = self.origin + "/order/" + ORDER_ID
        self.mock_order = (201, {"order_id": ORDER_ID, "status": "open", "url": self.page,
                                 "payment_policy": "activation-wallet-v1", "network": "mainnet-beta",
                                 "currency": "USDC", "mint": pay.USDC_MINT})
        env = mock.patch.dict(os.environ, {"HOME": str(self.root / "home"), "XDG_DATA_HOME": "",
                                          "XDG_STATE_HOME": str(self.root / "state")})
        env.start()
        self.addCleanup(env.stop)

    def test_interrupted_order_reuses_same_private_receipt(self):
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            with mock.patch.object(pay, "post", side_effect=[self.mock_order, KeyboardInterrupt]) as first:
                with self.assertRaises(KeyboardInterrupt):
                    pay.run(self.config, PAYER)
            pending = (202, {"order_id": ORDER_ID, "payer": PAYER, "status": "open"})
            with mock.patch.object(pay, "post", side_effect=[self.mock_order, pending, KeyboardInterrupt]) as second:
                with mock.patch.object(pay.time, "sleep"):
                    with self.assertRaises(KeyboardInterrupt):
                        pay.run(self.config, PAYER)
        state_path = next((self.root / "state").rglob("order.json"))
        state = json.loads(state_path.read_bytes())
        self.assertEqual(state_path.stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.config.stat().st_mode & 0o777, 0o600)
        self.assertEqual(first.call_args_list[0].args, second.call_args_list[0].args)
        self.assertEqual(state["receipt"], first.call_args_list[0].args[2]["receipt"])
        self.assertEqual([self.page, self.page], output.getvalue().splitlines())
        self.assertFalse((self.root / "license.token").exists())
        self.assertEqual(pay.config_values(self.config.read_bytes()), (PAYER, ""))

    def test_claim_recovers_from_service_outage_with_same_saved_receipt(self):
        def response(status, data):
            body = io.BytesIO(json.dumps(data).encode())
            body.status = status
            return body

        errors = [pay.urllib.error.HTTPError(self.origin, code, "temporary", {}, None)
                  for code in (502, 429, 503, 504, 500)]
        claim = {"order_id": ORDER_ID, "payer": PAYER}
        replies = [response(*self.mock_order), *errors, TimeoutError(),
                   pay.urllib.error.URLError(TimeoutError()), response(202, {**claim, "status": "open"}),
                   TimeoutError(), response(200, {**claim, "status": "issued", "token": "test-issued"})]
        with mock.patch.object(pay.HTTP, "open", side_effect=replies) as http, mock.patch.object(pay, "activate") as activate:
            with mock.patch.object(pay.time, "sleep") as sleep, contextlib.redirect_stdout(io.StringIO()) as out:
                pay.run(self.config, PAYER)
        requests = [call.args[0] for call in http.call_args_list]
        self.assertEqual([r.selector for r in requests], ["/api/order"] + ["/api/claim"] * (len(replies) - 1))
        record = json.loads(next((self.root / "state").rglob("order.json")).read_bytes())
        self.assertEqual(record["order_id"], ORDER_ID)
        for request in requests:
            self.assertEqual(json.loads(request.data), {"payer": PAYER, "receipt": record["receipt"]})
            self.assertFalse(request.has_header("Authorization"))
        self.assertEqual([call.args[0] for call in sleep.call_args_list], [2, 4, 8, 16, 30, 30, 30, 2, 2])
        self.assertEqual(out.getvalue().splitlines(), [self.page])
        activate.assert_called_once_with(self.config, PAYER, "test-issued")

    def test_order_outage_and_permanent_claim_errors_are_visible(self):
        for endpoint, codes in [("order", (429, 503)), ("claim", (401, 403, 409, 501))]:
            for code in codes:
                with self.subTest(endpoint=endpoint, code=code):
                    error = pay.urllib.error.HTTPError(self.origin, code, "error", {}, io.BytesIO(b"{}"))
                    replies = [error]
                    if endpoint == "claim":
                        order = io.BytesIO(json.dumps(self.mock_order[1]).encode())
                        order.status = 201
                        replies.insert(0, order)
                    with mock.patch.object(pay.HTTP, "open", side_effect=replies) as http:
                        with mock.patch.object(pay.time, "sleep") as sleep, contextlib.redirect_stdout(io.StringIO()):
                            with self.assertRaises(pay.CheckoutError):
                                pay.run(self.config, PAYER)
                    self.assertEqual(http.call_count, len(replies))
                    sleep.assert_not_called()
                    self.assertFalse((self.root / "license.token").exists())

    def test_claim_classifies_tcp_disconnects_and_keeps_certificate_and_dns_failures_visible(self):
        for error in (ConnectionRefusedError(), ConnectionResetError(), RemoteDisconnected(),
                      ssl.SSLCertVerificationError(), socket.gaierror(socket.EAI_NONAME, "unknown host")):
            transient = isinstance(error, (ConnectionRefusedError, ConnectionResetError))
            for failure in (error, pay.urllib.error.URLError(error)):
                with self.subTest(error=type(error), wrapped=failure is not error):
                    with mock.patch.object(pay.HTTP, "open", side_effect=failure):
                        with self.assertRaises((pay.CheckoutError, OSError)) as caught:
                            pay.post(self.origin, "/api/claim", {})
                    self.assertEqual(isinstance(caught.exception, pay.TemporaryServiceError), transient)

    def test_second_client_returns_only_the_saved_link_while_first_is_waiting(self):
        with pay.locked_state(PAYER) as (receipt, owns_lock):
            self.assertTrue(owns_lock)
            state = pay.order_state(receipt, PAYER, self.origin)
            state["order_id"] = ORDER_ID
            pay.write_private(receipt, json.dumps(state).encode())
            with mock.patch.object(pay, "post") as http, mock.patch.object(pay, "read_invitation") as secret:
                with mock.patch.object(pay, "write_private") as write, contextlib.redirect_stdout(io.StringIO()) as out:
                    pay.run(self.config, PAYER)
                self.assertEqual(out.getvalue().splitlines(), [self.page])
                write.assert_not_called()
                secret.assert_not_called()
                http.assert_not_called()
            self.assertFalse(self.config.exists())

    def test_second_client_can_wait_for_first_invoice_number(self):
        with pay.locked_state(PAYER) as (receipt, _):
            for initialized in (False, True):
                with self.subTest(initialized=initialized):
                    if initialized:
                        pay.order_state(receipt, PAYER, self.origin)
                    with mock.patch.object(pay, "post") as http, contextlib.redirect_stdout(io.StringIO()) as out:
                        pay.run(self.config, PAYER)
                    self.assertIn("opening this invoice", out.getvalue())
                    self.assertNotIn("https://", out.getvalue())
                    self.assertEqual(receipt.exists(), initialized)
                    self.assertFalse(self.config.exists())
                    http.assert_not_called()

    def test_second_client_rejects_unsafe_receipt_without_opening_a_page(self):
        with pay.locked_state(PAYER) as (receipt, _):
            state = {**pay.order_state(receipt, PAYER, self.origin), "order_id": ORDER_ID}
            for changed, mode in [({"origin": "https://example.invalid"}, 0o600), ({"payer": "other"}, 0o600),
                                  ({"order_id": "../another-page"}, 0o600), ({}, 0o644)]:
                with self.subTest(changed=changed, mode=mode):
                    pay.write_private(receipt, json.dumps({**state, **changed}).encode())
                    receipt.chmod(mode)
                    with mock.patch.object(pay, "post") as http, contextlib.redirect_stdout(io.StringIO()) as out:
                        with self.assertRaises(pay.CheckoutError):
                            pay.run(self.config, PAYER)
                    self.assertEqual(out.getvalue(), "")
                    self.assertFalse(self.config.exists())
                    http.assert_not_called()

    def test_old_seller_does_not_expose_a_payable_link(self):
        response = dict(self.mock_order[1])
        del response["payment_policy"]
        with mock.patch.object(pay, "post", return_value=(200, response)), contextlib.redirect_stdout(io.StringIO()) as out:
            with self.assertRaisesRegex(pay.CheckoutError, "activation-wallet payment rule"):
                pay.run(self.config, PAYER)
        self.assertEqual(out.getvalue(), "")

    def test_invitation_used_once_for_new_order_then_only_the_local_receipt_is_needed(self):
        invitation = "a" * 43
        invite_file = self.root / "invitation"
        invite_file.write_text(self.origin + "/invite#" + invitation + "\n")
        invite_file.chmod(0o600)
        with contextlib.redirect_stdout(io.StringIO()) as out:
            with mock.patch.object(pay, "post", side_effect=[(401, {}), self.mock_order, KeyboardInterrupt]) as http:
                with self.assertRaises(KeyboardInterrupt):
                    pay.run(self.config, PAYER, invite_file)
        self.assertEqual(http.call_args_list[1].kwargs, {"invitation": invitation})
        self.assertFalse(http.call_args_list[0].kwargs)
        self.assertFalse(http.call_args_list[2].kwargs)
        self.assertEqual(out.getvalue().splitlines(), [self.page])
        receipt = next((self.root / "state").rglob("order.json"))
        self.assertNotIn(invitation, receipt.read_text())
        invite_file.unlink()
        with mock.patch.object(pay, "read_invitation") as secret, contextlib.redirect_stdout(io.StringIO()):
            with mock.patch.object(pay, "post", side_effect=[self.mock_order, KeyboardInterrupt]):
                with self.assertRaises(KeyboardInterrupt):
                    pay.run(self.config, PAYER, invite_file)
            secret.assert_not_called()

    def test_provisioned_invitation_opens_new_order_without_a_prompt(self):
        default = Path.home() / ".local/share/rust-bot-energy/invitations/buyer-mainnet.txt"
        default.parent.mkdir(parents=True)
        default.write_text(self.origin + "/invite#" + "d" * 43)
        default.chmod(0o600)
        with mock.patch.object(pay, "post", side_effect=[(401, {}), self.mock_order, KeyboardInterrupt]) as http:
            with mock.patch.object(pay.getpass, "getpass") as prompt, contextlib.redirect_stdout(io.StringIO()) as out:
                with self.assertRaises(KeyboardInterrupt):
                    pay.run(self.config, PAYER)
                prompt.assert_not_called()
        self.assertEqual(http.call_args_list[1].kwargs, {"invitation": "d" * 43})
        self.assertEqual(out.getvalue().splitlines(), [self.page])

    def test_only_absolute_xdg_data_home_overrides_home(self):
        relative = Path("rust-bot-energy/invitations/buyer-mainnet.txt")
        xdg = self.root / "custom-data"
        for base, token in [(Path.home() / ".local/share", "h" * 43), (xdg, "x" * 43)]:
            path = base / relative
            path.parent.mkdir(parents=True)
            path.write_text(self.origin + "/invite#" + token)
            path.chmod(0o600)
        for data_home, token in [("relative/path", "h" * 43), (str(xdg), "x" * 43)]:
            with self.subTest(data_home=data_home), mock.patch.dict(os.environ, {"XDG_DATA_HOME": data_home}):
                with mock.patch.object(pay.getpass, "getpass", side_effect=AssertionError("unexpected prompt")):
                    self.assertEqual(pay.read_invitation(self.origin, None), token)

    def test_explicit_invitation_takes_precedence_even_if_missing(self):
        default = Path.home() / ".local/share/rust-bot-energy/invitations/buyer-mainnet.txt"
        default.parent.mkdir(parents=True)
        default.write_text(self.origin + "/invite#" + "a" * 43)
        default.chmod(0o600)
        explicit = self.root / "override"
        with mock.patch.object(pay.getpass, "getpass") as prompt:
            with self.assertRaisesRegex(pay.CheckoutError, "--invite-file"):
                pay.read_invitation(self.origin, explicit)
            explicit.write_text(self.origin + "/invite#" + "e" * 43)
            explicit.chmod(0o600)
            self.assertEqual(pay.read_invitation(self.origin, explicit), "e" * 43)
            prompt.assert_not_called()

    def test_only_absent_default_invitation_prompts(self):
        default = Path.home() / ".local/share/rust-bot-energy/invitations/buyer-mainnet.txt"
        value = self.origin + "/invite#" + "c" * 43
        with mock.patch.object(pay.getpass, "getpass", return_value=value) as prompt:
            self.assertEqual(pay.read_invitation(self.origin, None), "c" * 43)
            prompt.assert_called_once()
            prompt.reset_mock()
            default.parent.mkdir(parents=True)
            default.write_text(value)
            default.chmod(0o644)
            with self.assertRaises(pay.CheckoutError):
                pay.read_invitation(self.origin, None)
            default.chmod(0o600)
            default.write_text("invalid")
            with self.assertRaises(pay.CheckoutError):
                pay.read_invitation(self.origin, None)
            target = default.rename(self.root / "other-invitation")
            target.write_text(value)
            default.symlink_to(target)
            with self.assertRaises(OSError):
                pay.read_invitation(self.origin, None)
            prompt.assert_not_called()

    def test_public_or_foreign_invitation_fails_without_exposing_a_link_or_credential(self):
        invite_file = self.root / "invitation"
        for mode, origin in [(0o644, self.origin), (0o600, "https://example.invalid")]:
            with self.subTest(mode=mode, origin=origin):
                invite_file.write_text(origin + "/invite#" + "b" * 43)
                invite_file.chmod(mode)
                with mock.patch.object(pay, "post", return_value=(401, {})) as http, contextlib.redirect_stdout(io.StringIO()) as out:
                    with self.assertRaises(pay.CheckoutError):
                        pay.run(self.config, PAYER, invite_file)
                self.assertEqual(http.call_count, 1)
                self.assertFalse(http.call_args.kwargs)
                self.assertEqual(out.getvalue(), "")

    def test_wrong_cluster_or_asset_fails_before_printing_invoice(self):
        for field in ("network", "currency", "mint"):
            with self.subTest(field=field):
                order = (201, {**self.mock_order[1], field: "invalid"})
                with mock.patch.object(pay, "post", return_value=order), contextlib.redirect_stdout(io.StringIO()) as out:
                    with self.assertRaisesRegex(pay.CheckoutError, "Mainnet USDC"):
                        pay.run(self.config, PAYER)
                self.assertEqual(out.getvalue(), "")

    def test_lost_order_is_not_recreated_with_another_invitation(self):
        with mock.patch.object(pay, "post", side_effect=[self.mock_order, KeyboardInterrupt]):
            with self.assertRaises(KeyboardInterrupt), contextlib.redirect_stdout(io.StringIO()):
                pay.run(self.config, PAYER)
        with mock.patch.object(pay, "post", return_value=(401, {})), mock.patch.object(pay, "read_invitation") as secret:
            with self.assertRaisesRegex(pay.CheckoutError, "Do not pay again"):
                pay.run(self.config, PAYER)
            secret.assert_not_called()

    def test_wrong_address_returned_by_service_leaves_invoice_inactive(self):
        claim = (200, {"order_id": ORDER_ID, "payer": "another", "token": "invalid"})
        with mock.patch.object(pay, "post", side_effect=[self.mock_order, claim]):
            with contextlib.redirect_stdout(io.StringIO()), self.assertRaises(pay.CheckoutError):
                pay.run(self.config, PAYER)
        self.assertFalse((self.root / "license.token").exists())

    def test_verifier_rejects_unsigned_fixture(self):
        unsigned = "arb1." + "A" * 140
        with self.assertRaisesRegex(pay.CheckoutError, "packaged core rejected"):
            pay.verify(unsigned, PAYER)

    def test_terminal_status_stops_without_another_payment_and_keeps_receipt(self):
        for terminal in ("superseded", "duplicate_payment", "revoked"):
            for stage in ("order", "claim"):
                with self.subTest(terminal=terminal, stage=stage):
                    if stage == "order":
                        replies = [(200, {**self.mock_order[1], "status": terminal})]
                    else:
                        replies = [self.mock_order, (202, {"order_id": ORDER_ID, "payer": PAYER,
                                                          "status": terminal})]
                    with mock.patch.object(pay, "post", side_effect=replies) as http:
                        with mock.patch.object(pay.time, "sleep") as sleep, contextlib.redirect_stdout(io.StringIO()) as out:
                            with self.assertRaisesRegex(pay.CheckoutError, "Do not pay again"):
                                pay.run(self.config, PAYER)
                    self.assertEqual(http.call_count, len(replies))
                    sleep.assert_not_called()
                    self.assertEqual(out.getvalue().splitlines(), [] if stage == "order" else [self.page])
                    record = next((self.root / "state").rglob("order.json"))
                    self.assertEqual(json.loads(record.read_bytes())["receipt"], http.call_args.args[2]["receipt"])
                    self.assertEqual(pay.config_values(self.config.read_bytes()), (PAYER, ""))
                    self.assertFalse((self.root / "license.token").exists())

    def test_different_config_wallet_stops_before_order(self):
        pay.init_config(self.config, PAYER)
        with mock.patch.object(pay, "post") as http, self.assertRaises(pay.CheckoutError):
            pay.run(self.config, "11111111111111111111111111111111")
        http.assert_not_called()

    def test_existing_license_kept_if_rejected(self):
        pay.init_config(self.config, PAYER)
        original = pay.with_license(self.config.read_bytes(), PAYER, "legacy-data")
        self.config.write_bytes(original)
        with mock.patch.object(pay, "post") as http, self.assertRaises(pay.CheckoutError):
            pay.run(self.config, PAYER)
        http.assert_not_called()
        self.assertEqual(self.config.read_bytes(), original)

    def test_new_config_values_preserve_strategy_and_comments(self):
        pay.init_config(self.config, PAYER)
        raw = self.config.read_bytes().replace(b'license_key = ""', b'license_key = "" # preserve this line')
        patched = pay.with_license(raw, PAYER, "test-configuration-edit")
        self.assertEqual(patched, raw.replace(b'license_key = ""', b'license_key = "test-configuration-edit"'))

    def test_foreign_page_never_printed(self):
        order = (201, {**self.mock_order[1], "url": "https://example.invalid/pay"})
        with mock.patch.object(pay, "post", return_value=order), contextlib.redirect_stdout(io.StringIO()) as out:
            with self.assertRaises(pay.CheckoutError):
                pay.run(self.config, PAYER)
        self.assertEqual(out.getvalue(), "")

    def test_pending_order_number_cannot_be_replaced(self):
        with mock.patch.object(pay, "post", side_effect=[self.mock_order, KeyboardInterrupt]):
            with contextlib.redirect_stdout(io.StringIO()), self.assertRaises(KeyboardInterrupt):
                pay.run(self.config, PAYER)
        replacement = (200, {**self.mock_order[1], "order_id": "A" * 32})
        with mock.patch.object(pay, "post", return_value=replacement), contextlib.redirect_stdout(io.StringIO()) as out:
            with self.assertRaises(pay.CheckoutError):
                pay.run(self.config, PAYER)
        self.assertEqual(out.getvalue(), "")

    def test_same_origin_other_invoice_path_cannot_be_printed(self):
        order = (201, {**self.mock_order[1], "url": self.origin + "/order/" + "B" * 32})
        with mock.patch.object(pay, "post", return_value=order), contextlib.redirect_stdout(io.StringIO()) as out:
            with self.assertRaises(pay.CheckoutError):
                pay.run(self.config, PAYER)
        self.assertEqual(out.getvalue(), "")

    def test_pending_token_or_unissued_200_cannot_activate(self):
        for code in (200, 202):
            claim = (code, {"order_id": ORDER_ID, "payer": PAYER, "status": "open", "token": "unissued"})
            with mock.patch.object(pay, "post", side_effect=[self.mock_order, claim]):
                with mock.patch.object(pay, "activate") as activate, contextlib.redirect_stdout(io.StringIO()):
                    with self.assertRaises(pay.CheckoutError):
                        pay.run(self.config, PAYER)
                activate.assert_not_called()
        self.assertEqual(pay.config_values(self.config.read_bytes()), (PAYER, ""))


if __name__ == "__main__":
    unittest.main()
