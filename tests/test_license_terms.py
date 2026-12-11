import json
import re
import unittest
from decimal import Decimal
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]


class PublishedLicenseTerms(unittest.TestCase):
    def test_buyer_price_matches_checkout(self):
        profile = json.loads((ROOT / "deployment/license-payment.json").read_text())
        price = Decimal(profile["amount_atomic"]) / 1_000_000
        documents = ("LICENSE", "LICENSE-CORE.txt", "README.md", "SKILL.md",
                     "AGENTS.md", "BUYER-COSTS.md", "LOCAL-QUICKSTART.md", "ENGINE.md")
        for name in documents:
            with self.subTest(document=name):
                text = (ROOT / name).read_text(encoding="utf-8")
                prices = re.findall(r"(?<![\w.])(\d+(?:\.\d+)?)\s+USDC\b", text)
                self.assertEqual({Decimal(value) for value in prices}, {price})
