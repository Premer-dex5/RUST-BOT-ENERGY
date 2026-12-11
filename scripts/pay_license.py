#!/usr/bin/env python3
"""Open or resume a Solana Mainnet USDC order and install its wallet-bound license (Linux)."""
import argparse
import contextlib
import fcntl
from html.parser import HTMLParser
import json
import os
from pathlib import Path
import re
import secrets
import shlex
import stat
import subprocess
import sys
import tempfile
import time
import tomllib
import urllib.error
import urllib.parse
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
VERIFIER = ROOT / "bin/musl/verify_license"
USDC_MINT = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"
ALPHABET = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
TRANSIENT_CONNECTION_ERRORS = (TimeoutError, ConnectionRefusedError, ConnectionResetError)


class CheckoutError(Exception):
    pass


class TemporaryServiceError(CheckoutError):
    pass


def check_payer(value):
    if not isinstance(value, str) or not 32 <= len(value) <= 44:
        raise CheckoutError("Use the public Solana address for license activation.")
    n = 0
    for char in value:
        if char not in ALPHABET:
            raise CheckoutError("Invalid public Solana address.")
        n = n * 58 + ALPHABET.index(char)
    zeros = len(value) - len(value.lstrip("1"))
    if n == 0 or zeros + (n.bit_length() + 7) // 8 != 32:
        raise CheckoutError("Invalid public Solana address.")
    return value


def private_read(path, *, public_config=False):
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as stream:
        info = os.fstat(stream.fileno())
        forbidden = 0o022 if public_config else 0o077
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & forbidden:
            raise CheckoutError(f"Check file ownership and permissions: {path.name}")
        raw = stream.read(1024 * 1024 + 1)
        if len(raw) > 1024 * 1024:
            raise CheckoutError(f"File too large: {path.name}")
        return raw


def sync_directory(path):
    fd = os.open(path, os.O_DIRECTORY | os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def write_private(path, data, *, create=False):
    fd, temp = tempfile.mkstemp(prefix=".rbe-", dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        if create:
            os.link(temp, path)
        else:
            os.replace(temp, path)
        sync_directory(path.parent)
    finally:
        Path(temp).unlink(missing_ok=True)


def config_values(raw):
    config = tomllib.loads(raw.decode("utf-8"))
    return config["wallet"]["payer"], config.get("license_key", "")


def init_config(path, payer):
    try:
        raw = private_read(path, public_config=True)
    except FileNotFoundError:
        check_payer(payer)
        raw = (ROOT / "config.example.toml").read_bytes()
        raw, count = re.subn(rb'(?m)^payer = ""(?=\r?$)', f'payer = "{payer}"'.encode(), raw)
        if count != 1 or config_values(raw) != (payer, ""):
            raise CheckoutError("Cannot initialize this configuration template.")
        write_private(path, raw, create=True)
    configured, token = config_values(raw)
    if payer and not configured and not token:
        check_payer(payer)
        rows = list(re.finditer(rb'(?m)^[ \t]*payer[ \t]*=[ \t]*(?:""|\'\')(?=[ \t]*(?:#.*)?\r?$)', raw))
        if len(rows) == 1:
            match = rows[0]
            updated = raw[:match.start()] + f'payer = "{payer}"'.encode() + raw[match.end():]
            if config_values(updated) == (payer, "") and private_read(path, public_config=True) == raw:
                write_private(path, updated)
                configured = payer
    check_payer(configured)
    if payer and configured != payer:
        raise CheckoutError("The activation address differs from wallet.payer.")
    return configured


def with_license(raw, payer, token):
    # Replace the template's root scalar only. Reparse and compare the entire TOML document.
    old = tomllib.loads(raw.decode())
    text = raw.decode()
    if old["wallet"]["payer"] != payer or old.get("license_key", "") != "":
        raise CheckoutError("The local configuration changed. Your existing license is preserved.")
    if "license_key" in old:
        match = re.search(r'(?m)^([ \t]*license_key[ \t]*=[ \t]*)(?:""|\'\')(?=[ \t]*(?:#.*)?\r?$)', text)
        if not match:
            raise CheckoutError("Use a plain empty root license_key in your configuration.")
        text = text[:match.start()] + match.group(1) + json.dumps(token) + text[match.end():]
    else:
        text = 'license_key = ' + json.dumps(token) + '\n' + text
    if tomllib.loads(text) != {**old, "license_key": token}:
        raise CheckoutError("Cannot update the root license_key while preserving other settings.")
    return text.encode()


def verify(token, payer):
    if not isinstance(token, str) or not re.fullmatch(r"arb1\.[A-Za-z0-9_-]{140}", token):
        raise CheckoutError("Invalid license format. The order is retained.")
    result = subprocess.run([VERIFIER, payer], input=token.encode(), stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL, timeout=10)
    if result.returncode:
        raise CheckoutError("The packaged core rejected the license for this payer. The order is retained.")


def show_local_start(path):
    command = shlex.join(["python3", "-B", "scripts/first-local-run.py", "--config", str(path.resolve())])
    print("From the release directory, continue with LOCAL-QUICKSTART.md:\n" + command, file=sys.stderr, flush=True)


def activate(path, payer, token):
    verify(token, payer)
    raw = private_read(path, public_config=True)
    configured, active = config_values(raw)
    if configured != payer or active not in ("", token):
        raise CheckoutError("The local configuration changed. Your existing license is preserved.")
    destination = path.parent / "license.token"
    try:
        write_private(destination, (token + "\n").encode(), create=True)
    except FileExistsError:
        if private_read(destination).decode().rstrip("\r\n") != token:
            raise CheckoutError("An existing license.token is preserved; check its wallet before continuing.")
    if not active:
        updated = with_license(raw, payer, token)
        if private_read(path, public_config=True) != raw:
            raise CheckoutError("The configuration changed during activation. Resume this order.")
        write_private(path, updated)
    print("License verified by the packaged core and saved in " + path.name + ".", flush=True)
    show_local_start(path)


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


HTTP = urllib.request.build_opener(NoRedirect())


def post(origin, endpoint, data):
    if endpoint not in ("/api/order", "/api/claim"):
        raise CheckoutError("Invalid checkout endpoint.")
    request = urllib.request.Request(origin + endpoint, data=json.dumps(data).encode(), method="POST",
                                     headers={"Content-Type": "application/json", "Accept": "application/json"})
    try:
        with HTTP.open(request, timeout=15) as result:
            status = result.status
            body = result.read(8193)
    except urllib.error.HTTPError as error:
        if error.code in (429, 500, 502, 503, 504):
            error.close()
            raise TemporaryServiceError(f"Order service returned HTTP {error.code}. Resume the same order.") from None
        if error.code in (401, 403) and endpoint == "/api/order":
            error.close()
            raise CheckoutError("Invoice not opened. Do not pay again. Keep the receipt and retry the same command later.") from None
        if error.code == 410:
            error.close()
            raise CheckoutError("This license has been revoked. Do not pay again. Keep the receipt.") from None
        if error.code == 409 and endpoint == "/api/order":
            with error:
                try:
                    conflict = json.loads(error.read(8193))
                except (UnicodeError, ValueError):
                    conflict = {}
            if isinstance(conflict, dict) and str(conflict.get("error", "")).startswith("This wallet already has a paid license."):
                raise CheckoutError("This wallet already has a paid license. Do not pay again. "
                                    "Restore the original receipt or activated configuration.") from None
            raise CheckoutError("An existing checkout conflicts with this request. Do not pay again. "
                                "Restore the original receipt.") from None
        if error.code == 409 and endpoint == "/api/claim":
            with error:
                status, body = error.code, error.read(8193)
        else:
            error.close()
            raise CheckoutError(f"Order service returned HTTP {error.code}. Resume the same order.") from None
    except TRANSIENT_CONNECTION_ERRORS:
        raise TemporaryServiceError("The order service connection failed. Resume with the same receipt.") from None
    except urllib.error.URLError as error:
        if isinstance(error.reason, TRANSIENT_CONNECTION_ERRORS):
            raise TemporaryServiceError("The order service connection failed. Resume with the same receipt.") from None
        raise CheckoutError("The order service is unreachable. Resume this order using the same local receipt.") from None
    if len(body) > 8192:
        raise CheckoutError("Oversized order response.")
    payload = json.loads(body)
    if not isinstance(payload, dict):
        raise CheckoutError("Invalid order response.")
    return status, payload


def checkout_profile():
    profile = json.loads((ROOT / "deployment/license-payment.json").read_text())
    origin = profile["order_service"]
    u = urllib.parse.urlsplit(origin)
    if (profile.get("provider"), profile.get("network"), profile.get("currency"), profile.get("mint")) != (
            "solana-pay", "mainnet-beta", "USDC", USDC_MINT):
        raise CheckoutError("This package requires the Solana Mainnet USDC checkout profile.")
    if (u.scheme != "https" or not u.hostname or not origin.isascii() or
            u.username is not None or u.password is not None or u.query or u.fragment or
            re.fullmatch(r"https://[A-Za-z0-9.-]+(?::[0-9]+)?(?:/[A-Za-z0-9_-]+)*", origin) is None):
        raise CheckoutError("The package does not specify a valid HTTPS checkout address.")
    if type(profile.get("amount_atomic")) is not int or not 0 < profile["amount_atomic"] < 2**63:
        raise CheckoutError("Invalid USDC price in the release profile.")
    check_payer(profile.get("merchant"))
    return profile


@contextlib.contextmanager
def locked_state(payer):
    root = Path(os.environ.get("XDG_STATE_HOME") or Path.home() / ".local/state")
    if not root.is_absolute():
        raise CheckoutError("XDG_STATE_HOME must be absolute.")
    root.mkdir(exist_ok=True, parents=True, mode=0o700)
    for name in ("rust-bot-energy", "solana-pay-mainnet-orders", payer):
        root /= name
        root.mkdir(exist_ok=True, mode=0o700)
        info = root.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) != 0o700:
            raise CheckoutError("The order state must be in an owner-private Linux directory (0700).")
    fd = os.open(root / "lock", os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            owns_lock = False
        else:
            owns_lock = True
        yield root / "order.json", owns_lock
    finally:
        os.close(fd)


def valid_order_id(value):
    return isinstance(value, str) and re.fullmatch(r"[A-Za-z0-9_-]{32}", value) is not None


def order_state(path, payer, origin, *, create=True):
    try:
        state = json.loads(private_read(path))
    except FileNotFoundError:
        if not create:
            return None
        state = {"payer": payer, "origin": origin, "receipt": secrets.token_urlsafe(32), "public_checkout": True}
        write_private(path, json.dumps(state).encode(), create=True)
    if (not isinstance(state, dict) or state.get("payer") != payer or state.get("origin") != origin or
            not isinstance(state.get("receipt"), str) or not re.fullmatch(r"[A-Za-z0-9_-]{43}", state["receipt"]) or
            ("public_checkout" in state and state["public_checkout"] is not True) or
            ("invoice" in state and (not isinstance(state["invoice"], dict) or not state.get("order_id"))) or
            ("order_id" in state and not valid_order_id(state["order_id"]))):
        raise CheckoutError("Order state does not match this wallet and seller.")
    return state


def check_terminal(status):
    if status == "revoked":
        raise CheckoutError("This license has been revoked. Do not pay again. Keep the receipt.")
    if status == "superseded":
        raise CheckoutError("Another order for this wallet has already been confirmed. "
                            "Do not pay again. This receipt is retained. Resume the confirmed order.")
    if status == "duplicate_payment":
        raise CheckoutError("The seller detected another payment and must reconcile it. "
                            "Do not pay again. Keep this receipt until the payments have been reconciled.")


class InvoicePage(HTMLParser):
    """Read the fields displayed by the hosted v4 invoice."""
    def __init__(self):
        super().__init__()
        self.fields = {}
        self.links = []
        self.end_tag = self.field = self.label = None
        self.text = []

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        classes = attrs.get("class", "").split()
        if tag == "a" and "button" in classes:
            self.links.append(attrs.get("href", ""))
        if tag == "dt":
            field = "label"
        elif tag == "dd" and self.label:
            field = self.label
        elif tag == "div" and "amount" in classes:
            field = "amount"
        elif tag == "div" and "status" in classes:
            field = "status"
        else:
            return
        if self.end_tag:
            raise CheckoutError("Ambiguous invoice page.")
        self.end_tag, self.field, self.text = tag, field, []

    def handle_data(self, data):
        if self.end_tag:
            self.text.append(data)

    def handle_endtag(self, tag):
        if tag != self.end_tag:
            return
        value = " ".join("".join(self.text).split())
        if self.field == "label":
            self.label = value
        else:
            if self.field in self.fields:
                raise CheckoutError("Duplicate invoice field.")
            self.fields[self.field] = value
            if tag == "dd":
                self.label = None
        self.end_tag = self.field = None


def fetch_invoice(url):
    request = urllib.request.Request(url, headers={"Accept": "text/html"})
    with HTTP.open(request, timeout=15) as result:
        if result.status != 200 or result.geturl() != url or result.headers.get_content_type() != "text/html":
            raise CheckoutError("Could not verify the order page. Do not pay.")
        data = result.read(256 * 1024 + 1)
    if len(data) > 256 * 1024:
        raise CheckoutError("Oversized invoice page.")
    return data.decode("utf-8")


def usdc_units(value):
    match = re.fullmatch(r"(0|[1-9][0-9]{0,12})(?:\.([0-9]{1,6}))?", value)
    if not match:
        raise CheckoutError("Invalid invoice amount.")
    units = int(match[1]) * 1_000_000 + int((match[2] or "").ljust(6, "0"))
    if not 0 < units < 2**63:
        raise CheckoutError("Invalid invoice amount.")
    return units


def verify_order(order, profile, state, payer):
    if order.get("payment_policy") != "activation-wallet-v1":
        raise CheckoutError("The service did not confirm the activation-wallet payment rule. Do not pay.")
    if any(order.get(field) != profile[field] for field in ("network", "currency", "mint")):
        raise CheckoutError("The invoice does not match the Solana Mainnet USDC profile. Do not pay.")
    if ("payer" in order and order["payer"] != payer) or ("merchant" in order and order["merchant"] != profile["merchant"]):
        raise CheckoutError("The invoice belongs to another wallet or recipient.")
    if not valid_order_id(order.get("order_id")) or order.get("url") != f"{profile['order_service']}/order/{order['order_id']}":
        raise CheckoutError("Invalid order page.")
    if "order_id" in state and state["order_id"] != order["order_id"]:
        raise CheckoutError("The order number changed. No second checkout will be opened.")


def open_invoice_terms(url, profile, state, payer, order_id):
    page = InvoicePage()
    page.feed(fetch_invoice(url))
    page.close()
    fields = page.fields
    if fields.get("Activation wallet") != payer or fields.get("Payment recipient") != profile["merchant"] or fields.get("Order") != order_id:
        raise CheckoutError("The displayed wallet, recipient or invoice number does not match. Do not pay.")
    if fields.get("status") == "Payment confirmed. Your license is ready." and not page.links:
        return None  # The transfer finalized between the two reads. Go straight to claim.
    if fields.get("status") != "Awaiting finalized Mainnet payment":
        raise CheckoutError("The invoice is not open. Do not pay again.")
    displayed, _, asset = fields.get("amount", "").rpartition(" ")
    if asset != "USDC":
        raise CheckoutError("The invoice does not show USDC. Do not pay.")
    amount = usdc_units(displayed)
    saved = state.get("invoice", {})
    if saved and (saved.get("amount_atomic"), saved.get("merchant")) != (amount, profile["merchant"]):
        raise CheckoutError("The saved invoice terms changed. Do not pay again.")
    historical = state.get("order_id") == order_id and not state.get("public_checkout")
    if not saved and not historical and amount != profile["amount_atomic"]:
        raise CheckoutError("The invoice does not match the product price. Do not pay.")
    # v4 also renders a Solana Pay button. Ordinary SPL payments do not need its reference.
    if len(page.links) > 1:
        raise CheckoutError("Ambiguous invoice payment links.")
    if page.links:
        link = urllib.parse.urlsplit(page.links[0])
        params = urllib.parse.parse_qs(link.query, keep_blank_values=True, max_num_fields=16)
        amounts = params.get("amount", [])
        if (link.scheme != "solana" or link.netloc or link.fragment or link.path != profile["merchant"]
                or params.get("spl-token") != [profile["mint"]] or len(amounts) != 1 or usdc_units(amounts[0]) != amount):
            raise CheckoutError("The payment button differs from the displayed invoice. Do not pay.")
    return {"amount_atomic": amount, "merchant": profile["merchant"], "payment_mode": "v4"}


def run(path, requested_payer):
    try:
        configured, _ = config_values(private_read(path, public_config=True))
    except FileNotFoundError:
        configured = ""
    if requested_payer and configured and configured != requested_payer:
        raise CheckoutError("The activation address differs from wallet.payer.")
    payer = check_payer(configured or requested_payer)
    with locked_state(payer) as (state_path, owns_lock):
        if not owns_lock:
            profile = checkout_profile()
            origin = profile["order_service"]
            state = order_state(state_path, payer, origin, create=False)
            if state is not None and state.get("invoice", {}).get("payment_mode") == "v4":
                url = f"{origin}/order/{state['order_id']}"
                if open_invoice_terms(url, profile, state, payer, state["order_id"]):
                    print(url, flush=True)
                else:
                    print("Payment confirmed. The first client is retrieving the license. Do not pay again.", flush=True)
            else:
                print("Another local client is opening this invoice. Run the same command shortly to get its link.", flush=True)
            return
        init_config(path, payer)
        raw = private_read(path, public_config=True)
        configured, active = config_values(raw)
        if configured != payer:
            raise CheckoutError("The activation wallet changed.")
        if active:
            verify(active, payer)
            print("This wallet already has a verified license in " + path.name + ".", flush=True)
            show_local_start(path)
            return
        try:
            prior_token = private_read(path.parent / "license.token").decode().rstrip("\r\n")
        except FileNotFoundError:
            prior_token = None
        if prior_token is not None:
            activate(path, payer, prior_token)
            return
        with_license(raw, payer, "placeholder")
        if not os.access(VERIFIER, os.X_OK):
            raise CheckoutError("Packaged Linux license verifier is unavailable.")
        profile = checkout_profile()
        origin = profile["order_service"]
        state = order_state(state_path, payer, origin)
        credentials = {"payer": payer, "receipt": state["receipt"]}
        status, order = post(origin, "/api/order", credentials)
        if status not in (200, 201):
            raise CheckoutError("Invoice not opened. Do not pay again. Keep the receipt and retry the same command later.")
        check_terminal(order.get("status"))
        if order.get("status") not in ("open", "issued"):
            raise CheckoutError("Unknown order status. Resume the same order.")
        verify_order(order, profile, state, payer)
        order_id = order["order_id"]
        terms = None
        if order["status"] == "open":
            if order.get("checkout_kind", "legacy") != "legacy":
                raise CheckoutError("This checkout does not support the ordinary SPL transfer. Do not pay.")
            terms = open_invoice_terms(order["url"], profile, state, payer, order_id)
        if terms:
            if "amount_atomic" in order and (type(order["amount_atomic"]) is not int or order["amount_atomic"] != terms["amount_atomic"]):
                raise CheckoutError("The service price differs from the displayed invoice. Do not pay.")
            state["invoice"] = terms
        state["order_id"] = order_id
        write_private(state_path, json.dumps(state).encode())
        if terms:
            print(order["url"], flush=True)
        retry_delay = 2
        while True:
            try:
                status, claim = post(origin, "/api/claim", credentials)
            except TemporaryServiceError:
                time.sleep(retry_delay)
                retry_delay = min(30, retry_delay * 2)
                continue
            retry_delay = 2
            if claim.get("order_id") != order_id or claim.get("payer") != payer:
                raise CheckoutError("The claim does not match this order and wallet. The receipt is retained.")
            check_terminal(claim.get("status"))
            if status == 200 and claim.get("status") == "issued":
                activate(path, payer, claim["token"])
                return
            if status != 202 or claim.get("status") != "open" or "token" in claim:
                raise CheckoutError("Could not verify this order. Resume the same order.")
            time.sleep(2)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, default=Path("config.toml"))
    parser.add_argument("--payer", help="public Solana activation wallet (required for a new configuration)")
    args = parser.parse_args()
    try:
        run(args.config.absolute(), args.payer)
    except KeyboardInterrupt:
        parser.exit(130, "\nResume this order with the same command on this Linux account.\n")
    except (CheckoutError, OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as e:
        msg = str(e) if isinstance(e, CheckoutError) else "Cannot complete checkout. Check connectivity, local files and settings, then resume the same order."
        parser.exit(2, msg + "\n")
