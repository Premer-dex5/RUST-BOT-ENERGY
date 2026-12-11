"""Offline buyer checks. RPC and wallet responses are synthetic. No network or keypair."""
import base64
import contextlib
import io
import json
import os
from pathlib import Path
import struct
import sys
import tempfile
import unittest
from unittest.mock import patch, Mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import pay_license as pay
from pay_license import chain as c

# Public test vector with ATA and PDA independently derived by the Solana SDK.
PAYER = "BBUu9sWGVrBKUn39WLKvGUUaZ3VAWt46AHHQr97gE5zF"
T = c.terms(PAYER)
BLOCK = dict(blockhash=c.encode(bytes(range(32))), lastValidBlockHeight=120)
SNAP = dict(T, status="unpaid", sol=829000, usdc=c.PRICE, existing=0, slot=100)


def account(raw, owner=c.PROGRAM):
    return dict(data=[c.b64(raw), "base64"], executable=False, owner=owner, lamports=494400)


def grant(payer=PAYER, price=c.PRICE, slot=98):
    return account(b"RBELIC01" + c.decode(payer) + struct.pack("<QQQ", price, slot, 0))


class Wire(unittest.TestCase):
    def test_profile_and_network(self):
        with patch.object(c, "rpc", return_value=c.GENESIS):
            c.profile()
        with patch.object(c, "rpc", return_value="another cluster"):
            self.assertRaises(c.CheckoutError, c.profile)

    def test_modified_profile_refused_before_rpc(self):
        with patch.object(Path, "read_text", return_value=json.dumps(dict(c.PROFILE, amount_atomic=1))), \
                patch.object(c, "rpc") as rpc:
            self.assertRaises(c.CheckoutError, c.profile)
            rpc.assert_not_called()

    def test_canonical_addresses(self):
        self.assertEqual(T["source"], "H3WSx4FaKvRoByNbXsGT4FVirrmEznrdMxMcQAsQD28j")
        self.assertEqual(T["license"], "4udFAQhZqarKfG6FWVaBip6C2VYQmgr3zmM4ZNhAiZhZ")
        self.assertEqual(c.ata(c.MERCHANT), c.DEST)
        for key in [c.SYSTEM, c.MERCHANT, T["license"], "1"+PAYER, "invalid", ""]:
            self.assertRaises(c.CheckoutError, c.terms, key)

    def test_one_signer_one_instruction(self):
        m = c.message(T, BLOCK["blockhash"])
        self.assertEqual(len(m)+65, 377)
        self.assertEqual(m[:4], bytes([1, 0, 4, 8]))
        keys = [c.encode(m[n:n+32]) for n in range(4,260,32)]
        self.assertEqual(keys, [PAYER, T["source"], c.DEST, T["license"], c.MINT, c.SYSTEM, c.TOKEN, c.PROGRAM])
        self.assertEqual(m[260:292], c.decode(BLOCK["blockhash"]))
        self.assertEqual(m[292:304], bytes([1, 7, 7, 0, 1, 4, 2, 3, 5, 6, 9, 2]))
        self.assertEqual(m[304:], struct.pack("<Q", 299_000_000))

    def test_mutated_terms(self):
        for key in T:
            self.assertRaises(c.CheckoutError, c.message, dict(T, **{key: c.SYSTEM}), BLOCK["blockhash"])

    def test_record_shape(self):
        for price in (299_000_000, 49_000_000):
            self.assertEqual(c.grant(grant(price=price), PAYER, 100, c.LICENSE_PRICES), 98)
        for bad in [grant(c.MERCHANT), grant(price=c.PRICE-1), grant(slot=101), grant(slot=0),
                    dict(grant(), owner=c.SYSTEM), dict(grant(), executable=True),
                    dict(grant(), lamports=0), account(bytes(64)), account(bytes(65))]:
            self.assertRaises(c.CheckoutError, c.grant, bad, PAYER, 100, c.LICENSE_PRICES)

    def test_wrong_recipient_mint_and_state(self):
        raw = c.decode(c.MINT)+c.decode(c.MERCHANT)+struct.pack("<Q", c.PRICE)+bytes(36)+b"\1"+bytes(56)
        self.assertEqual(c.amount(account(raw, c.TOKEN), c.MERCHANT), c.PRICE)
        self.assertRaises(c.CheckoutError, c.amount, account(raw, c.TOKEN), PAYER)
        for bad in [bytes(32)+raw[32:], raw[:108]+b"\2"+raw[109:], raw[:-1]]:
            self.assertRaises(c.CheckoutError, c.amount, account(bad, c.TOKEN), c.MERCHANT)

    def test_refuse_stale_context_and_unverified_program(self):
        for slot in (99, 100):
            with patch.object(c, "rpc", return_value=dict(context={"slot":slot}, value=[None]*7)) as rpc:
                self.assertRaises(c.CheckoutError, c.decision, T, 100)
                options = rpc.call_args.args[1][1]
                self.assertEqual((options["commitment"], options["minContextSlot"]), ("finalized",100))

    def test_program_version_and_historical_grants(self):
        programdata = c.derive([c.decode(c.PROGRAM)], c.LOADER)
        program = dict(account(struct.pack("<I", 2) + c.decode(programdata), c.LOADER), executable=True)
        old_image, new_image, unknown_image = b"old image", b"new image", b"unknown image"
        def decision(image, record):
            executable = account(struct.pack("<I", 3) + bytes(41) + image, c.LOADER)
            dest = account(c.decode(c.MINT) + c.decode(c.MERCHANT) + bytes(44) + b"\1" + bytes(56), c.TOKEN)
            mint = account(bytes(44) + bytes([6,1]) + bytes(36), c.TOKEN)
            snapshot = dict(context=dict(slot=100), value=[program, executable, record, None, None, dest, mint])
            with patch.object(c, "rpc", return_value=snapshot):
                return c.decision(T)["status"]
        with patch.object(c, "LEGACY_PROGRAM_SHA256", c.hashlib.sha256(old_image).hexdigest()), \
                patch.dict(c.PROFILE, program_sha256=c.hashlib.sha256(new_image).hexdigest()):
            self.assertEqual(decision(old_image, None), "unavailable")
            self.assertEqual(decision(new_image, None), "unpaid")
            for image in (old_image, new_image):
                self.assertEqual(decision(image, grant(price=49_000_000)), "active")
                self.assertRaises(c.CheckoutError, decision, image, grant(price=1))
            self.assertEqual(decision(new_image, grant(price=299_000_000)), "active")
            self.assertRaises(c.CheckoutError, decision, old_image, grant(price=299_000_000))
            self.assertRaises(c.CheckoutError, decision, unknown_image, grant(price=49_000_000))
            self.assertRaises(c.CheckoutError, decision, new_image + bytes(1), None)

    def test_simulation_must_return_matching_license(self):
        for err, row in [(1, grant()), (None, grant(c.MERCHANT)), (None, grant(price=1)),
                         (None, grant(price=49_000_000))]:
            result = dict(context=dict(slot=100), value=dict(err=err, accounts=[row]))
            with patch.object(c,"rpc",return_value=result):
                self.assertRaises(c.CheckoutError, c.simulate, T, b"example")
        result = dict(context=dict(slot=100), value=dict(err=None, accounts=[grant(price=299_000_000)]))
        with patch.object(c, "rpc", return_value=result):
            c.simulate(T, b"example")

    def test_affordability_includes_wallet_reserve(self):
        for sol, usdc, status in [(829000,c.PRICE,"unpaid"), (828999,c.PRICE,"insufficient"),
                                   (829000,c.PRICE-1,"insufficient"), (829000,c.LEGACY_PRICE,"insufficient")]:
            with patch.object(c,"rpc",side_effect=[{"value":BLOCK},{"value":5000},494400,329600]):
                row, _, _ = c.quote(T,dict(SNAP, sol=sol, usdc=usdc))
                self.assertEqual(row["status"], status)
                self.assertEqual(row["fee"]+row["deposit"]+row["reserve"],829000)

    def test_unknown_fee_blocks_approval(self):
        with patch.object(c,"rpc",side_effect=[{"value":BLOCK},{"value":None}]):
            self.assertRaises(c.CheckoutError, c.quote, T, SNAP)


class Order(unittest.TestCase):
    def setUp(self):
        stack = contextlib.ExitStack()
        self.addCleanup(stack.close)
        root = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        stack.enter_context(patch.dict(os.environ, XDG_STATE_HOME=str(root)))
        self.path, self.journal = root/"config.toml", root/"order.json"
        pay.init_config(self.path, PAYER)
        self.co = self.reopen()
        self.state = stack.enter_context(patch.object(c, "decision", return_value=SNAP))
        self.sim = stack.enter_context(patch.object(c, "simulate"))
        self.verify = stack.enter_context(patch.object(pay, "verify"))
        self.height, self.sent = 120, []
        stack.enter_context(patch.object(c, "rpc", side_effect=self.rpc))

    def rpc(self, method, params):
        if method == "getEpochInfo":
            self.assertEqual(params, [c.FINAL])
            return dict(absoluteSlot=151, blockHeight=self.height)
        if method == "getLatestBlockhash":
            return dict(value=BLOCK)
        if method == "getFeeForMessage":
            return dict(value=5000)
        if method == "getMinimumBalanceForRentExemption":
            return {64:494400,0:329600}[params[0]]
        if method == "sendTransaction":
            self.assertFalse(params[1]["skipPreflight"])
            self.sent.append(params[0])
            return c.encode(base64.b64decode(params[0])[1:65])
        self.fail(method)

    def reopen(self):
        return pay.Checkout(self.path,PAYER,self.journal)

    def ready(self):
        self.assertEqual(self.co.refresh()["status"],"unpaid")
        row = self.co.refresh(prepare=True)
        self.assertEqual(row["status"], "ready")
        self.assertEqual(json.loads(self.journal.read_bytes())["phase"], "pending")
        return base64.b64decode(row["transaction"])

    def test_invoice_never_submits(self):
        self.assertEqual(self.co.refresh()["amount"],299_000_000)
        self.sim.assert_not_called()
        self.assertFalse(self.journal.exists())
        self.assertEqual(self.sent, [])

    def test_insufficient_balance_no_request(self):
        self.state.return_value = dict(SNAP,sol=0)
        self.assertEqual(self.co.refresh(prepare=True)["status"],"insufficient")
        self.sim.assert_not_called()
        self.assertFalse(self.journal.exists())

    def test_simulation_failure(self):
        self.sim.side_effect = c.CheckoutError("simulation refused")
        self.assertRaises(c.CheckoutError, self.co.refresh, prepare=True)
        self.assertFalse(self.journal.exists())

    def test_old_program_blocks_new_request_before_quote(self):
        self.state.return_value = dict(T, status="unavailable")
        with patch.object(c, "quote") as quote:
            self.assertEqual(self.co.refresh(prepare=True)["status"], "unavailable")
            quote.assert_not_called()
        self.sim.assert_not_called()
        self.assertFalse(self.journal.exists())

    def test_pending_survives_restart(self):
        self.ready()
        self.assertEqual(self.reopen().refresh(prepare=True)["status"],"pending")
        self.sim.assert_called_once()
        self.assertEqual(self.journal.stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.sent, [])

    def test_pending_outage_never_reissues(self):
        self.ready()
        self.state.side_effect = OSError("offline")
        self.assertRaises(OSError, self.co.refresh, prepare=True)
        self.assertEqual(self.reopen().pending["last"],120)
        self.sim.assert_called_once()

    def test_old_pending_order_keeps_price_and_never_resubmits(self):
        row = dict(payer=PAYER, program=c.PROGRAM, genesis=c.GENESIS, phase="pending",
                   blockhash=BLOCK["blockhash"], last=120, fee=5000, deposit=494400)
        pay.write_private(self.journal, json.dumps(row).encode())
        checkout = self.reopen()
        newer = c.message(T, BLOCK["blockhash"])
        original = newer[:-10] + bytes([1, 1])
        for message in (original, newer):
            wire = c.b64(bytes([1])*65 + message)
            state = checkout.submit(dict(payer=PAYER, signed=wire))
            self.assertEqual((state["status"], state["amount"]), ("pending", 49_000_000))
        self.assertEqual(checkout.refresh(prepare=True)["status"], "pending")
        self.assertEqual(json.loads(self.journal.read_bytes()), row)
        self.sim.assert_not_called()
        self.assertEqual(self.sent, [])
        self.height += 1
        expired = checkout.refresh(force=True)
        self.assertEqual((expired["status"], expired["amount"]), ("expired", 49_000_000))
        self.assertEqual(checkout.refresh(force=True)["amount"], 299_000_000)

    def test_expiry_requires_later_finalized_height_and_account_check(self):
        self.ready()
        self.assertEqual(self.co.refresh(force=True)["status"],"pending")
        self.height += 1
        self.assertEqual(self.co.refresh(force=True)["status"],"expired")
        self.state.assert_called_with(T,151)
        self.assertEqual(self.co.refresh()["status"],"expired")
        self.assertEqual(self.reopen().refresh()["status"],"unpaid")
        self.assertEqual(self.sent, [])

    def test_active_beats_expiry(self):
        self.ready()
        self.height += 1
        self.state.return_value = dict(T,status="active")
        self.assertEqual(self.co.refresh(prepare=True)["status"],"active")
        self.assertEqual(self.co.refresh()["status"],"active")
        self.assertEqual(pay.config_values(self.path.read_bytes()), (PAYER, c.MARKER))
        self.verify.assert_called_once_with(c.MARKER,PAYER)
        self.assertFalse((self.path.parent/"license.token").exists())
        self.assertEqual(self.sent, [])

    def test_expiry_proof_survives_restart_but_never_supersedes_a_new_pending_request(self):
        wait = BLOCK["blockhash"] + ":120"
        def proof(checkout, request=wait):
            return checkout.refresh(waiting=request).get("cleared_request")

        self.assertIsNone(proof(self.co))
        self.ready()
        self.assertIsNone(proof(self.co))
        self.height += 1
        self.state.side_effect = OSError("offline")
        self.assertRaises(OSError, proof, self.co)
        self.assertEqual(self.reopen().pending["last"], 120)
        self.state.side_effect = None
        self.assertEqual(self.co.refresh(force=True)["status"], "expired")
        other = self.reopen()
        self.assertEqual(proof(other), wait)
        self.state.assert_called_with(T, 151)
        self.assertNotIn("cleared_request", other.refresh())
        self.assertIsNone(proof(other, BLOCK["blockhash"] + ":119"))
        with patch.dict(BLOCK, blockhash=c.encode(bytes([8])*32), lastValidBlockHeight=150):
            ready = other.refresh(prepare=True)
            self.assertEqual((ready["status"], ready["last_valid_height"]), ("ready", 150))
            self.assertIsNone(proof(other))
            self.assertIsNone(proof(self.reopen(), "waiting"))
            self.assertEqual(other.refresh(prepare=True)["status"], "pending")
            hint = dict(payer=PAYER, signature=c.encode(bytes([3])*64))
            other.submit(hint)
            other.submit(dict(hint, blockhash=wait.split(":")[0]))
            self.assertNotIn("signature", other.pending)
            other.submit(dict(hint, blockhash=BLOCK["blockhash"]))
            self.assertEqual(other.pending["signature"], hint["signature"])
            self.height = 151
            self.assertIsNone(proof(other))
            self.assertEqual(proof(other), wait)
        self.assertEqual(self.sent, [])

    def test_legacy_expired_journal_requires_a_fresh_finalized_observation(self):
        self.co.record("expired", amount=c.LEGACY_PRICE)
        other = self.reopen()
        self.assertNotIn("cleared_request", other.refresh())
        self.state.return_value = dict(T, status="unavailable")
        self.assertNotIn("cleared_request", other.refresh(waiting="waiting"))
        self.state.return_value = SNAP
        self.assertEqual(other.refresh(waiting="waiting")["cleared_request"], "waiting")
        self.state.assert_called_with(T, 151)
        self.assertNotIn("cleared_request", other.refresh(waiting=BLOCK["blockhash"] + ":120"))
        self.assertEqual(self.sent, [])

    def test_signed_wire_must_match(self):
        raw = self.ready()
        signed = bytes([1])*65 + raw[65:]
        for bad in (raw, signed[:-1]+b"\1", signed+b"\1", signed[:-10]+bytes([1, 1]),
                    signed[:-8]+struct.pack("<Q", 49_000_000)):
            self.assertRaises(c.CheckoutError,self.co.submit,dict(payer=PAYER,signed=c.b64(bad)))
        self.assertRaises(c.CheckoutError,self.co.submit,dict(payer=c.MERCHANT,signed=c.b64(raw)))
        self.assertEqual(self.sent, [])

    def test_no_resend_on_double_click_or_restart(self):
        raw = self.ready()
        body = dict(payer=PAYER,signed=c.b64(bytes([1])*65 + raw[65:]))
        self.assertEqual(self.co.submit(body)["status"],"pending")
        self.co.submit(body)
        self.reopen().submit(body)
        self.assertEqual(self.sent, [body["signed"]])
        self.assertFalse(self.co.done.is_set())

    def test_wallet_broadcast_hint_cannot_activate(self):
        self.ready()
        row = self.co.submit(dict(payer=PAYER,signature=c.encode(bytes([3])*64)))
        self.assertEqual(row["status"],"pending")
        self.assertEqual(self.sent, [])
        self.verify.assert_not_called()
        self.assertEqual(pay.config_values(self.path.read_bytes()), (PAYER,""))

    def test_core_rejection_keeps_configuration(self):
        before = self.path.read_bytes()
        self.state.return_value = dict(T,status="active")
        self.verify.side_effect = c.CheckoutError("unverified")
        self.assertRaises(c.CheckoutError,self.co.refresh)
        self.assertFalse(self.co.done.is_set())
        self.assertEqual(self.path.read_bytes(),before)

    def test_wrong_local_wallet(self):
        self.assertRaises(c.CheckoutError, pay.init_config, self.path,c.MERCHANT)

    def test_session_lock(self):
        with pay.locked_state(PAYER) as (first, locked):
            self.assertTrue(locked)
            with pay.locked_state(PAYER) as (second, other):
                self.assertEqual(first, second)
                self.assertFalse(other)

    def test_preserve_other_settings(self):
        raw = self.path.read_bytes()
        updated = pay.with_license(raw,PAYER,c.MARKER)
        self.assertEqual(updated.replace(c.MARKER.encode(),b""), raw)
        self.assertRaises(c.CheckoutError,pay.with_license,updated,PAYER,c.MARKER)

    def test_legacy_license_precedes_new_invoice(self):
        prior = "arb1." + "a"*140
        pay.write_private(self.path.parent/"license.token", (prior+"\n").encode())
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            pay.run(self.path, PAYER)
        self.verify.assert_called_once_with(prior,PAYER)
        self.state.assert_not_called()
        self.assertEqual(pay.config_values(self.path.read_bytes()), (PAYER,prior))

    def test_restore_without_new_wallet_request(self):
        with patch.object(c,"profile"), patch.object(pay,"core_check",return_value=True), \
             patch.object(pay, "serve") as serve, contextlib.redirect_stdout(io.StringIO()), \
             contextlib.redirect_stderr(io.StringIO()):
            pay.run(self.path,PAYER)
            pay.run(self.path,PAYER)
            serve.assert_not_called()
        self.assertEqual(pay.config_values(self.path.read_bytes()),(PAYER,c.MARKER))
        self.state.assert_not_called()
        self.assertEqual(self.sent, [])

    def test_checker_errors_are_not_unpaid(self):
        result = Mock(returncode=4,stdout=b'{"network":"mainnet-beta","status":"unavailable"}')
        with patch.object(pay.subprocess, "run", return_value=result):
            self.assertRaises(c.CheckoutError,pay.core_check,PAYER)
            result.stdout = b'{"network":"mainnet-beta","status":"unpaid","error":"LicensePdaNotFound"}'
            self.assertRaises(c.CheckoutError,pay.core_check,PAYER)
            result.returncode = 3
            self.assertFalse(pay.core_check(PAYER))

    def test_core_check_restores_only_known_purchase_prices(self):
        result = dict(network="mainnet-beta", status="activated", payer=PAYER, pda=T["license"],
                      proof="finalized_pda", program=c.PROGRAM, permits_live=True)
        for price in (49_000_000, 299_000_000, 1, 298_999_999):
            reply = Mock(returncode=0, stdout=json.dumps(dict(result, usdc_atomic=price)).encode())
            with patch.object(pay.subprocess, "run", return_value=reply):
                if price in (49_000_000, 299_000_000):
                    self.assertTrue(pay.core_check(PAYER))
                else:
                    self.assertRaises(c.CheckoutError, pay.core_check, PAYER)

    def test_mismatching_journal_rejected(self):
        self.ready()
        row = json.loads(self.journal.read_bytes())
        pay.write_private(self.journal,json.dumps(dict(row,program=c.SYSTEM)).encode())
        self.assertRaises(c.CheckoutError,self.reopen)

    def test_private_permissions(self):
        self.assertEqual(self.path.stat().st_mode & 0o777, 0o600)
        self.path.chmod(0o666)
        self.assertRaises(c.CheckoutError,pay.private_read,self.path,public_config=True)


if __name__ == "__main__":
    unittest.main()
