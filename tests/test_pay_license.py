#!/usr/bin/env python3
"""Offline client contract tests. Real transfers and hosted orders are outside this suite."""
import contextlib
from email.message import Message
from html import escape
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


FETCH_INVOICE = pay.fetch_invoice


def invoice_page(payer, merchant, amount="49", *, order_id=ORDER_ID, status="Awaiting finalized Mainnet payment",
                 button=True, reference=None):
    query = pay.urllib.parse.urlencode({"amount": amount, "spl-token": pay.USDC_MINT})
    if reference:
        query += "&reference=" + reference
    link = f'<a class="button" href="{escape(f"solana:{merchant}?{query}")}">Pay with Solana Pay</a>' if button else ""
    return (f'<div class="amount">{amount} <span>USDC</span></div><div class="status" role="status">{status}</div>'
            f'<dl><dt>Activation wallet</dt><dd><code>{payer}</code></dd>'
            f'<dt>Payment recipient</dt><dd><code>{merchant}</code></dd><dt>Order</dt><dd><code>{order_id}</code></dd></dl>'
            + link)


class CheckoutTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.config = self.root / "config.toml"
        self.profile = pay.checkout_profile()
        self.origin = self.profile["order_service"]
        self.page = self.origin + "/order/" + ORDER_ID
        self.mock_order = (201, {"order_id": ORDER_ID, "status": "open", "url": self.page,
                                 "payment_policy": "activation-wallet-v1", "network": "mainnet-beta",
                                 "currency": "USDC", "mint": pay.USDC_MINT})
        self.body = invoice_page(PAYER, self.profile["merchant"])
        fetch = mock.patch.object(pay, "fetch_invoice", return_value=self.body)
        self.fetch = fetch.start()
        self.addCleanup(fetch.stop)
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
            state["invoice"] = {"amount_atomic": 49_000_000, "merchant": self.profile["merchant"], "payment_mode": "v4"}
            state["order_id"] = ORDER_ID
            pay.write_private(receipt, json.dumps(state).encode())
            with mock.patch.object(pay, "post") as http:
                with mock.patch.object(pay, "write_private") as write, contextlib.redirect_stdout(io.StringIO()) as out:
                    pay.run(self.config, PAYER)
                self.assertEqual(out.getvalue().splitlines(), [self.page])
                write.assert_not_called()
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

    def test_public_order_uses_only_wallet_and_private_receipt(self):
        with mock.patch.object(pay, "post", side_effect=[self.mock_order, KeyboardInterrupt]) as http:
            with self.assertRaises(KeyboardInterrupt), contextlib.redirect_stdout(io.StringIO()) as out:
                pay.run(self.config, PAYER)
        self.assertEqual(out.getvalue().splitlines(), [self.page])
        self.assertEqual(http.call_count, 2)
        for call in http.call_args_list:
            self.assertEqual(set(call.args[2]), {"payer", "receipt"})
            self.assertFalse(call.kwargs)
        state = json.loads(next((self.root / "state").rglob("order.json")).read_bytes())
        self.assertEqual(state["invoice"]["amount_atomic"], 49_000_000)
        self.assertEqual(state["invoice"]["payment_mode"], "v4")
        self.fetch.assert_called_once_with(self.page)

    def test_rejects_explicit_incompatible_modes_and_mismatched_metadata(self):
        for change in (
            {"amount_atomic": 20_000}, {"amount_atomic": True}, {"amount_atomic": "49000000"},
            {"payer": self.profile["merchant"]}, {"merchant": PAYER}, {"checkout_kind": "public"}, {"checkout_kind": "other"},
        ):
            with self.subTest(change=change):
                order = (201, {**self.mock_order[1], **change})
                with mock.patch.object(pay, "post", return_value=order) as http, contextlib.redirect_stdout(io.StringIO()) as out:
                    with self.assertRaises(pay.CheckoutError):
                        pay.run(self.config, PAYER)
                self.assertEqual(out.getvalue(), "")
                self.assertEqual(http.call_count, 1)

    def test_fresh_invoice_checks_the_displayed_terms_and_payment_button(self):
        merchant = self.profile["merchant"]
        for page in (
            invoice_page(PAYER, merchant, "0.02"), invoice_page(PAYER, merchant, "49.0000001"),
            invoice_page(PAYER, merchant, "49e0"), invoice_page(merchant, merchant), invoice_page(PAYER, PAYER),
            invoice_page(PAYER, merchant, order_id="A" * 32),
            self.body.replace("<span>USDC</span>", "<span>SOL</span>"),
            self.body + '<div class="amount">500 <span>USDC</span></div>',
            self.body.replace("solana:" + merchant, "solana:" + PAYER),
            self.body.replace("amount=49", "amount=900"), self.body.replace(pay.USDC_MINT, PAYER),
            self.body.replace("amount=49", "amount=49&amp;amount=900"), "<h1>Checkout preview</h1>",
        ):
            with self.subTest(html=page[:32]):
                self.fetch.return_value = page
                with mock.patch.object(pay, "post", return_value=self.mock_order) as http, contextlib.redirect_stdout(io.StringIO()) as out:
                    with self.assertRaises(pay.CheckoutError):
                        pay.run(self.config, PAYER)
                self.assertEqual(out.getvalue(), "")
                self.assertEqual(http.call_count, 1)

    def test_standard_transfer_does_not_depend_on_reference_or_payment_button(self):
        for button, reference in [(False, None), (True, None), (True, "SysvarC1ock11111111111111111111111111111111")]:
            with self.subTest(button=button, reference=reference):
                self.fetch.return_value = invoice_page(PAYER, self.profile["merchant"], button=button, reference=reference)
                with mock.patch.object(pay, "post", side_effect=[self.mock_order, KeyboardInterrupt]):
                    with self.assertRaises(KeyboardInterrupt), contextlib.redirect_stdout(io.StringIO()) as out:
                        pay.run(self.config, PAYER)
                self.assertEqual(out.getvalue().splitlines(), [self.page])

    def test_saved_v4_receipt_resumes_its_saved_price_and_pins_terms(self):
        with pay.locked_state(PAYER) as (path, _):
            record = pay.order_state(path, PAYER, self.origin)
            del record["public_checkout"]  # receipt written by the previous checkout
            record["order_id"] = ORDER_ID
            pay.write_private(path, json.dumps(record).encode())
        self.fetch.return_value = invoice_page(PAYER, self.profile["merchant"], "0.02")
        with mock.patch.object(pay, "post", side_effect=[self.mock_order, KeyboardInterrupt]):
            with self.assertRaises(KeyboardInterrupt), contextlib.redirect_stdout(io.StringIO()) as out:
                pay.run(self.config, PAYER)
        self.assertEqual(out.getvalue().splitlines(), [self.page])
        self.assertEqual(json.loads(path.read_bytes())["invoice"]["amount_atomic"], 20_000)
        self.fetch.return_value = self.body
        with mock.patch.object(pay, "post", return_value=self.mock_order):
            with self.assertRaisesRegex(pay.CheckoutError, "saved invoice terms changed"), contextlib.redirect_stdout(io.StringIO()) as out:
                pay.run(self.config, PAYER)
        self.assertEqual(out.getvalue(), "")

    def test_hosted_page_url_content_and_size(self):
        for url, content_type, status, body, valid in (
            (self.page, "text/html", 200, self.body.encode(), True),
            ("https://other.invalid/order/" + ORDER_ID, "text/html", 200, self.body.encode(), False),
            (self.page, "text/html", 302, self.body.encode(), False),
            (self.page, "application/json", 200, self.body.encode(), False),
            (self.page, "text/html", 200, b"." * (256 * 1024 + 1), False),
        ):
            response = io.BytesIO(body)
            response.geturl = lambda: url
            response.headers = Message()
            response.headers["Content-Type"] = content_type
            response.status = status
            with mock.patch.object(pay.HTTP, "open", return_value=response) as http:
                if valid:
                    self.assertEqual(FETCH_INVOICE(self.page), self.body)
                else:
                    with self.assertRaises(pay.CheckoutError):
                        FETCH_INVOICE(self.page)
                request = http.call_args.args[0]
                self.assertEqual(request.get_method(), "GET")
                self.assertEqual(request.full_url, self.page)
                self.assertFalse(request.has_header("Authorization"))
                self.assertIsNone(request.data)

    def test_rotated_catalog_price_does_not_change_an_already_checked_public_invoice(self):
        with mock.patch.object(pay, "post", side_effect=[self.mock_order, KeyboardInterrupt]):
            with self.assertRaises(KeyboardInterrupt), contextlib.redirect_stdout(io.StringIO()):
                pay.run(self.config, PAYER)
        later = {**self.profile, "amount_atomic": self.profile["amount_atomic"] + 1}
        with mock.patch.object(pay, "checkout_profile", return_value=later):
            with mock.patch.object(pay, "post", side_effect=[self.mock_order, KeyboardInterrupt]):
                with self.assertRaises(KeyboardInterrupt), contextlib.redirect_stdout(io.StringIO()) as out:
                    pay.run(self.config, PAYER)
        self.assertEqual(out.getvalue().splitlines(), [self.page])

    def test_paid_order_goes_directly_to_claim_without_another_payment_prompt(self):
        order = (200, {**self.mock_order[1], "status": "issued"})
        claim = (200, {"order_id": ORDER_ID, "payer": PAYER, "status": "issued", "token": "test-issued"})
        with mock.patch.object(pay, "post", side_effect=[order, claim]), mock.patch.object(pay, "activate") as activate:
            with contextlib.redirect_stdout(io.StringIO()) as out:
                pay.run(self.config, PAYER)
        self.assertEqual(out.getvalue(), "")
        activate.assert_called_once_with(self.config, PAYER, "test-issued")
        self.fetch.assert_not_called()

    def test_payment_finalizing_between_api_and_page_skips_the_payment_prompt(self):
        self.fetch.return_value = invoice_page(PAYER, self.profile["merchant"], "0.02",
                                               status="Payment confirmed. Your license is ready.", button=False)
        claim = (200, {"order_id": ORDER_ID, "payer": PAYER, "status": "issued", "token": "test-issued"})
        with mock.patch.object(pay, "post", side_effect=[self.mock_order, claim]), mock.patch.object(pay, "activate") as activate:
            with contextlib.redirect_stdout(io.StringIO()) as out:
                pay.run(self.config, PAYER)
        self.assertEqual(out.getvalue(), "")
        activate.assert_called_once_with(self.config, PAYER, "test-issued")

    def test_activated_installation_verifies_locally_without_checkout(self):
        pay.init_config(self.config, PAYER)
        self.config.write_bytes(pay.with_license(self.config.read_bytes(), PAYER, "test-existing"))
        with mock.patch.object(pay, "verify") as verify, mock.patch.object(pay, "post") as http:
            with contextlib.redirect_stdout(io.StringIO()) as out, contextlib.redirect_stderr(io.StringIO()):
                pay.run(self.config, PAYER)
        verify.assert_called_once_with("test-existing", PAYER)
        http.assert_not_called()
        self.assertIn("already has a verified license", out.getvalue())

    def test_public_checkout_denials_do_not_expose_a_payable_link(self):
        for code in (401, 403, 409, 410):
            exc = pay.urllib.error.HTTPError(self.origin, code, "denied", {}, io.BytesIO(b"{}"))
            with mock.patch.object(pay.HTTP, "open", side_effect=exc) as http:
                with self.assertRaisesRegex(pay.CheckoutError, "Do not pay again"), contextlib.redirect_stdout(io.StringIO()) as out:
                    pay.run(self.config, PAYER)
            self.assertEqual(http.call_count, 1)
            self.assertEqual(out.getvalue(), "")

    def test_paid_on_another_installation_has_no_new_order_or_claim(self):
        body = io.BytesIO(json.dumps({"error": "This wallet already has a paid license. Restore the original receipt."}).encode())
        error = pay.urllib.error.HTTPError(self.origin, 409, "conflict", {}, body)
        with mock.patch.object(pay.HTTP, "open", side_effect=error) as http, contextlib.redirect_stdout(io.StringIO()) as out:
            with self.assertRaisesRegex(pay.CheckoutError, r"already has a paid license\. Do not pay again"):
                pay.run(self.config, PAYER)
        self.assertEqual(http.call_count, 1)
        self.assertEqual(out.getvalue(), "")
        self.assertFalse((self.root / "license.token").exists())

    def test_wrong_cluster_or_asset_fails_before_printing_invoice(self):
        for field in ("network", "currency", "mint"):
            with self.subTest(field=field):
                order = (201, {**self.mock_order[1], field: "invalid"})
                with mock.patch.object(pay, "post", return_value=order), contextlib.redirect_stdout(io.StringIO()) as out:
                    with self.assertRaisesRegex(pay.CheckoutError, "Mainnet USDC"):
                        pay.run(self.config, PAYER)
                self.assertEqual(out.getvalue(), "")

    def test_closed_order_is_not_recreated(self):
        with mock.patch.object(pay, "post", side_effect=[self.mock_order, KeyboardInterrupt]):
            with self.assertRaises(KeyboardInterrupt), contextlib.redirect_stdout(io.StringIO()):
                pay.run(self.config, PAYER)
        with mock.patch.object(pay, "post", return_value=(401, {})) as http, contextlib.redirect_stdout(io.StringIO()) as out:
            with self.assertRaisesRegex(pay.CheckoutError, "Do not pay again"):
                pay.run(self.config, PAYER)
        self.assertEqual(http.call_count, 1)
        self.assertEqual(out.getvalue(), "")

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
