"""Black-box checks for the packaged Linux CLI. All credentials here are dummy values."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ.get("ARB_TEST_BINARY", ROOT / "bin/solana-arb-rust")).resolve()
TEMPLATE = (ROOT / "config.example.toml").read_text(encoding="utf-8")
MARKER = "offline_dummy_value_never_echo"
RPC = "https://rpc.example.invalid/" + MARKER
STREAM = "https://stream.example.invalid"
JITO = "https://frankfurt.mainnet.block-engine.jito.wtf/api/v1/transactions"
HELIUS = "https://beta.helius-rpc.com/fast"


def edit(config, old, new):
    if config.count(old) != 1:
        raise ValueError(f"template setting changed: {old}")
    return config.replace(old, new)


def sender(provider, endpoint):
    config = edit(TEMPLATE, JITO, endpoint)
    return edit(config, 'provider = "jito_frankfurt"', f'provider = "{provider}"')


class ProviderProfile(unittest.TestCase):
    def check(self, config, *, env=None, expected=None, error=None, default_path=False):
        variables = {
            "PATH": os.defpath,
            "SOLANA_ARB_RPC_URL": RPC,
            "SOLANA_ARB_STREAM_ENDPOINT": STREAM,
            "SOLANA_ARB_STREAM_TOKEN": MARKER,
        }
        variables.update(env or {})
        with tempfile.TemporaryDirectory() as work:
            path = Path(work) / ("config.toml" if default_path else "candidate.toml")
            path.write_text(config, encoding="utf-8")
            command = [str(BINARY), "--check-config"]
            if not default_path:
                command.append(str(path))
            result = subprocess.run(command, cwd=work, env=variables, capture_output=True,
                                    text=True, timeout=10, stdin=subprocess.DEVNULL)
        self.assertNotIn(MARKER, result.stderr + result.stdout)
        if error is not None:
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(error, result.stderr)
            self.assertEqual(result.stdout.strip(), "")
            return
        self.assertEqual(result.returncode, 0, result.stderr)
        output = json.loads(result.stdout)
        self.assertEqual(output["scope"], "offline_provider_config")
        self.assertEqual(output["status"], "ok")
        self.assertEqual(output["network_requests"], 0)
        self.assertEqual(output["submitted"], 0)
        self.assertIn("wallet_and_license", output["not_checked"])
        self.assertIn("credentials_and_plan_entitlements", output["not_checked"])
        for key, value in (expected or {}).items():
            self.assertEqual(output[key], value, key)

    def test_default_template_and_default_path(self):
        self.check(TEMPLATE, default_path=True, expected={
            "stream_provider": "triton", "sender_provider": "jito_frankfurt",
            "provider_min_tip_lamports": 1000, "helius_sender_mode": None,
        })

    def test_helius_stream_with_jito(self):
        self.check(edit(TEMPLATE, 'stream_provider = "triton"', 'stream_provider = "helius"'),
                   expected={"stream_provider": "helius", "sender_provider": "jito_frankfurt"})

    def test_helius_swqos(self):
        config = edit(sender("helius", HELIUS), "swqos_only = false", "swqos_only = true")
        config = edit(config, "min_tip_lamports = 15000", "min_tip_lamports = 5000")
        self.check(config, env={"SOLANA_ARB_SENDER_KEY": MARKER},
                   expected={"helius_sender_mode": "swqos_only", "provider_min_tip_lamports": 5000})
        self.check(config, error="Sender project key is missing")
        self.check(edit(config, HELIUS, HELIUS + "?api-key=" + MARKER),
                   env={"SOLANA_ARB_SENDER_KEY": MARKER}, error="official HTTPS endpoint")
        self.check(edit(config, "min_tip_lamports = 5000", "min_tip_lamports = 4999"),
                   env={"SOLANA_ARB_SENDER_KEY": MARKER}, error="tip floor")

    def test_helius_max(self):
        config = sender("helius", HELIUS)
        credentials = {"SOLANA_ARB_SENDER_KEY": MARKER}
        self.check(config, env=credentials, error="tip floor")
        config = edit(config, "max_tip_lamports = 150000", "max_tip_lamports = 1000000")
        config = edit(config, "min_tip_lamports = 15000", "min_tip_lamports = 1000000")
        self.check(config, env=credentials,
                   expected={"helius_sender_mode": "max", "provider_min_tip_lamports": 1000000})

    def test_triton_jet(self):
        config = sender("triton_jet", "https://fra.rpcpool.com/")
        credentials = {"SOLANA_ARB_TRITON_GRPC_TOKEN": MARKER}
        self.check(config, env=credentials, expected={
            "effective_min_tip_lamports": 0, "effective_max_tip_lamports": 0,
            "provider_min_tip_lamports": 0, "sender_provider": "triton_jet",
        })
        self.check(config, error="Sender project key is missing")
        self.check(edit(config, "https://fra.rpcpool.com/", "https://fra.rpcpool.com/" + MARKER),
                   env=credentials, error="official HTTPS endpoint")

    def test_parallel_triton(self):
        config = edit(TEMPLATE, "parallel_triton_rpc = false", "parallel_triton_rpc = true")
        triton = {"SOLANA_ARB_RPC_URL": "https://demo.mainnet.rpcpool.com/" + MARKER}
        self.check(config, env=triton, expected={"parallel_triton_rpc": True})
        self.check(config, error="Triton Mainnet HTTPS RPC")
        self.check(edit(config, 'stream_provider = "triton"', 'stream_provider = "helius"'),
                   env=triton, error="parallel Triton RPC requires Jito Frankfurt and Triton")

    def test_urls_credentials_and_limits(self):
        self.check(TEMPLATE, env={"SOLANA_ARB_RPC_URL": "http://example.invalid/" + MARKER},
                   error="RPC must use HTTPS")
        self.check(TEMPLATE, env={"SOLANA_ARB_STREAM_ENDPOINT": STREAM + "?auth=" + MARKER},
                   error="gRPC endpoint must use HTTPS")
        self.check(TEMPLATE, env={"SOLANA_ARB_STREAM_TOKEN": " " + MARKER + " x"},
                   error="gRPC token must be nonempty visible ASCII")
        self.check(edit(TEMPLATE, JITO, HELIUS), error="official HTTPS endpoint")
        self.check(edit(TEMPLATE, "priority_micro_lamports = 20000", "priority_micro_lamports = 0"),
                   error="nonzero priority price")
        self.check(edit(TEMPLATE, 'stream_provider = "triton"', 'stream_provider = "unknown"'),
                   error="invalid config TOML")

    def test_explicit_jito_auth_cannot_silently_become_anonymous(self):
        config = edit(TEMPLATE, 'api_key_env = ""', 'api_key_env = "TEST_JITO_AUTH"')
        self.check(config, error="Sender project key is missing")
        self.check(config, env={"TEST_JITO_AUTH": "  "}, error="Sender project key is missing")
        self.check(config, env={"TEST_JITO_AUTH": MARKER}, expected={"sender_provider": "jito_frankfurt"})
        self.check(config, env={"TEST_JITO_AUTH": MARKER + "\nx"}, error="HTTP header")

    def test_typos_and_invalid_secrets_are_redacted(self):
        for field in ("stream_provider", "stream_endpoint_env", "parallel_triton_rpc", "api_key_env"):
            self.check(edit(TEMPLATE, field + " =", field + "_typo ="), error="invalid config TOML")
        self.check(edit(TEMPLATE, 'provider = "jito_frankfurt"', 'provider = "' + MARKER + '"'),
                   error="invalid config TOML")
        self.check(edit(TEMPLATE, 'stream_provider = "triton"', 'stream_provider = "' + MARKER + '"'),
                   error="invalid config TOML")
        self.check(edit(TEMPLATE, 'api_key_env = ""', 'api_key_env = "' + MARKER + '"'),
                   error="invalid environment variable name")
        self.check(TEMPLATE, env={"SOLANA_ARB_RPC_URL": "https://u:" + MARKER + "@example.invalid"},
                   error="RPC must use HTTPS")
        self.check(TEMPLATE, env={"SOLANA_ARB_RPC_URL": "http://[" + MARKER}, error="invalid RPC URL")
        self.check(TEMPLATE, env={"SOLANA_ARB_STREAM_ENDPOINT": "http://[" + MARKER},
                   error="invalid gRPC endpoint URL")
        self.check(edit(TEMPLATE, JITO, "https://u:" + MARKER + "@example.invalid/"),
                   error="official HTTPS endpoint")
        self.check(TEMPLATE + "\n[network." + MARKER, error="invalid config TOML")

    def test_shreds_require_compatible_provider_and_router(self):
        shreds = '\n[shreds]\nbind_addr = "127.0.0.1:8000"\nsource_ip = "192.0.2.1"\n'
        config = TEMPLATE + shreds
        self.check(config, error="live ShredStream needs Triton")
        config = edit(config, '# cpi_router_program = "YOUR_NEW_PROGRAM_PUBKEY"',
                      'cpi_router_program = "11111111111111111111111111111112"')
        config = edit(config, '# cpi_router_elf_sha256 = "YOUR_DEPLOYED_ELF_SHA256"',
                      'cpi_router_elf_sha256 = "' + "0a" * 32 + '"')
        self.check(config, expected={"shreds": True})
        self.check(edit(config, 'stream_provider = "triton"', 'stream_provider = "helius"'),
                   error="live ShredStream needs Triton")


if __name__ == "__main__":
    unittest.main(verbosity=2)
