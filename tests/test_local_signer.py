#!/usr/bin/env python3
"""Offline tests for checking an explicitly supplied signer before the first local run."""
import importlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
first_run = importlib.import_module("first-local-run")
PAYER = "So11111111111111111111111111111111111111112"
OTHER = "11111111111111111111111111111111"


class SignerTests(unittest.TestCase):
    def setUp(self):
        private_dir = tempfile.TemporaryDirectory()
        self.addCleanup(private_dir.cleanup)
        self.key = Path(private_dir.name) / "fixture.json"
        self.key.write_text("invalid disposable fixture")
        self.key.chmod(0o600)

    def test_explicit_private_file_and_public_result(self):
        def fake_keygen(command, **args):
            self.assertEqual(command[:2], ["/test/solana-keygen", "pubkey"])
            fd, = args["pass_fds"]
            self.assertEqual(command[2], f"/proc/self/fd/{fd}")
            self.assertEqual(os.fstat(fd).st_ino, self.key.stat().st_ino)
            self.assertIs(args["stderr"], subprocess.DEVNULL)
            self.assertIs(args["stdin"], subprocess.DEVNULL)
            return subprocess.CompletedProcess(command, 0, stdout=(PAYER+"\n").encode())
        with patch.object(first_run.subprocess, "run", side_effect=fake_keygen):
            self.assertEqual(first_run.local_signer(self.key, PAYER, None, "/test/solana-keygen"), "file_pubkey_matches")
            self.assertEqual(first_run.local_signer(self.key, OTHER, None, "/test/solana-keygen"), "payer_mismatch")

    def test_optional_signer_no_lookup_and_no_implicit_authority(self):
        with patch.object(first_run.subprocess, "run") as invoke:
            for path, licensed, expected, cli, status in (
                (None, PAYER, None, None, "not_checked"),
                (self.key, None, None, "unused", "license_unverified"),
                (self.key, PAYER, OTHER, "unused", "payer_mismatch"),
                (self.key, PAYER, None, None, "cli_unavailable"),
            ):
                self.assertEqual(first_run.local_signer(path, licensed, expected, cli), status)
            invoke.assert_not_called()

    def test_rejects_nonprivate_or_nonregular_files(self):
        link = self.key.with_suffix(".symlink")
        link.symlink_to(self.key)
        fifo = self.key.with_suffix(".fifo")
        os.mkfifo(fifo, 0o600)
        self.key.chmod(0o640)
        with patch.object(first_run.subprocess, "run") as invoke:
            for path in (self.key, link, fifo, self.key.parent, Path("-"), Path("prompt:"), Path("usb://ledger")):
                self.assertEqual(first_run.local_signer(path, PAYER, None, "unused"), "invalid_file")
            invoke.assert_not_called()

    def test_cli_failure_is_not_an_address_match(self):
        for result in (subprocess.CompletedProcess([], 1, stdout=b""),
                       subprocess.CompletedProcess([], 0, stdout=b"invalid")):
            with patch.object(first_run.subprocess, "run", return_value=result):
                self.assertEqual(first_run.local_signer(self.key, PAYER, None, "unused"), "unreadable_keypair")

    def test_trading_guidance_requires_activation_and_uses_the_first_missing_check(self):
        observed = {"status": "observed"}
        step = first_run.trading_next_step
        for activation in ("missing_license", "invalid_config_or_license", "verifier_unavailable"):
            self.assertIsNone(step(activation, "file_pubkey_matches", observed))
        for signer, wallet, expected in (
            ("not_checked", observed, "only for its path"),
            ("not_checked", {"activation": "payer_mismatch"}, "selected address"),
            ("payer_mismatch", observed, "selected address"),
            ("cli_unavailable", observed, "solana-keygen"),
            ("invalid_file", observed, "permissions"),
            ("file_pubkey_matches", {"status": "unavailable"}, "wallet-readiness.py"),
            ("file_pubkey_matches", observed, "estimate"),
        ):
            with self.subTest(signer=signer, wallet=wallet):
                self.assertIn(expected, step("verified", signer, wallet))


if __name__ == "__main__":
    unittest.main()
