#!/usr/bin/env python3
"""Open a local Mainnet checkout or restore an existing license. No secret keys."""
import argparse
import contextlib
import fcntl
import base64
import http.server
import threading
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

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))
import license_chain as chain
from license_chain import CheckoutError, require, ALPHABET, MARKER

ROOT = Path(__file__).resolve().parents[1]
VERIFIER = ROOT / "bin/musl/verify_license"
ENGINE = ROOT / "bin/musl/solana-arb-rust"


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
    if not isinstance(token, str) or (token != MARKER and not re.fullmatch(r"arb1\.[A-Za-z0-9_-]{140}", token)):
        raise CheckoutError("Invalid license format. The order is retained.")
    result = subprocess.run([VERIFIER, payer], input=token.encode(), stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL, timeout=29)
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
    if token == MARKER:
        if not active:
            updated = with_license(raw, payer, token)
            require(private_read(path, public_config=True) == raw, "Configuration changed. Resume activation.")
            write_private(path, updated)
        return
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


@contextlib.contextmanager
def locked_state(payer):
    root = Path(os.environ.get("XDG_STATE_HOME") or Path.home() / ".local/state")
    if not root.is_absolute():
        raise CheckoutError("XDG_STATE_HOME must be absolute.")
    root.mkdir(exist_ok=True, parents=True, mode=0o700)
    for name in ("rust-bot-energy", "mainnet-pda-v1", payer):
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


def core_check(payer):
    r = subprocess.run([ENGINE, "--check-onchain-license", payer], capture_output=True,
                       timeout=29, env={"PATH":"/usr/bin:/bin"})
    result = json.loads(r.stdout)
    require(result.get("network") == chain.PROFILE["network"], "Wrong network in the license checker.")
    if r.returncode == 3 and result.get("status") == "unpaid" and result.get("error") == "LicensePdaNotFound":
        return False
    require(r.returncode == 0 and result.get("status") == "activated" and result.get("payer") == payer
            and result.get("pda") == chain.terms(payer)["license"] and result.get("proof") == "finalized_pda"
            and result.get("program") == chain.PROGRAM and type(result.get("usdc_atomic")) is int
            and result["usdc_atomic"] in chain.LICENSE_PRICES
            and result.get("permits_live") is True,
            "The engine could not verify the Mainnet license. Do not send funds. Retry the same command.")
    return True


class Checkout:
    """One local order per wallet. Save the pending blockhash before returning a request."""
    def __init__(self, path, payer, journal):
        self.path, self.payer, self.journal = path, payer, journal
        self.t = chain.terms(payer)
        self.lock = threading.RLock()
        self.done = threading.Event()
        self.cache, self.cached_at = None, 0
        self.pending = None
        self.expired = None
        try:
            row = json.loads(private_read(journal))
        except FileNotFoundError:
            return
        require(row.get("payer") == payer and row.get("program") == chain.PROGRAM and
                row.get("genesis") == chain.GENESIS and row.get("phase") in ("pending", "expired", "active"),
                "Local order state is inconsistent. Please check the license directly.")
        if row["phase"] == "pending":
            # Journals from the original opcode-1 client did not store their fixed amount.
            row.setdefault("amount", chain.LEGACY_PRICE)
            require(type(row.get("last")) is int and row["last"] > 0 and chain.decode(row["blockhash"])
                    and type(row.get("fee")) is int and type(row.get("deposit")) is int
                    and type(row["amount"]) is int and row["amount"] in chain.LICENSE_PRICES,
                    "Cannot determine the last request lifetime.")
            self.pending = row
        elif row["phase"] == "expired":
            # Older clients saved only the terminal phase, sometimes with the price.
            if any(k in row for k in ("blockhash", "last", "slot")):
                require(chain.decode(row["blockhash"]) and type(row["last"]) is int and row["last"] > 0
                        and type(row["slot"]) is int and row["slot"] > 0, "Invalid expiry record.")
            self.expired = row

    def record(self, phase, **fields):
        row = dict(payer=self.payer, program=chain.PROGRAM, genesis=chain.GENESIS, phase=phase, **fields)
        write_private(self.journal, json.dumps(row, separators=(",",":")).encode())
        self.pending = row if phase == "pending" else None
        self.expired = row if phase == "expired" else None
        self.cache = None

    def finish(self):
        # The Rust verifier independently re-reads the finalized PDA before configuration changes.
        activate(self.path, self.payer, MARKER)
        self.record("active")
        self.done.set()
        return dict(self.t, status="active")

    def refresh(self, force=False, prepare=False, waiting=None):
        if self.done.is_set():
            return dict(self.t, status="active")
        age = time.monotonic() - self.cached_at
        if not force and not prepare and not waiting and self.cache and age < (2 if self.pending else 10):
            return self.cache
        epoch = chain.rpc("getEpochInfo", [chain.FINAL]) if self.pending or (waiting and self.expired) else None
        min_slot = (self.expired or {}).get("slot", 0)
        state = chain.decision(self.t, max(min_slot, epoch["absoluteSlot"] if epoch else 0))
        if state["status"] == "active":
            return self.finish()
        if state["status"] == "unavailable":
            return self.remember(state)
        if self.pending:
            if epoch["blockHeight"] <= self.pending["last"]:
                return self.remember(dict(state, status="pending", amount=self.pending["amount"],
                                          signature=self.pending.get("signature"),
                                          fee=self.pending["fee"], deposit=self.pending["deposit"]))
            previous_amount = self.pending["amount"]
            self.record("expired", amount=previous_amount, blockhash=self.pending["blockhash"],
                        last=self.pending["last"], slot=epoch["absoluteSlot"])
            return self.remember(dict(state, status="expired", amount=previous_amount))
        invoice, block, message = chain.quote(self.t, state)
        invoice["required_sol"] = invoice["fee"] + invoice["deposit"] + invoice["reserve"]
        if not prepare or invoice["status"] != "unpaid":
            self.remember(invoice)
            if waiting and self.expired and self.covers_expired_request(waiting, epoch["blockHeight"]):
                # This answer belongs only to a fresh reconciliation. Never cache the proof.
                return dict(invoice, cleared_request=waiting)
            return invoice
        require(config_values(private_read(self.path, public_config=True)) == (self.payer, ""),
                "The local configuration changed. Restart the checkout.")
        if self.cache and self.cache.get("status") == "unpaid":
            require((invoice["fee"],invoice["deposit"]) == (self.cache.get("fee"),self.cache.get("deposit")),
                    "Refresh the displayed fee and deposit before continuing.")
        raw = bytes([1]) + bytes(64) + message
        last = block["lastValidBlockHeight"]
        require(type(last) is int and last > (self.expired or {}).get("last", 0)
                and block["blockhash"] != (self.expired or {}).get("blockhash"), "Refresh the request lifetime.")
        chain.simulate(self.t, raw)
        self.record("pending", blockhash=block["blockhash"], last=last,
                    fee=invoice["fee"], deposit=invoice["deposit"], amount=invoice["amount"])
        return dict(invoice, status="ready", last_valid_height=last, transaction=chain.b64(raw))

    def covers_expired_request(self, waiting, height):
        # A legacy tab had no request ID. The current journal must still be terminal.
        if waiting == "waiting":
            return height > self.expired.get("last", 0)
        blockhash, _, last = waiting.partition(":")
        require(chain.decode(blockhash) and re.fullmatch(r"[1-9][0-9]{0,15}", last), "Invalid request lifetime.")
        last = int(last)
        saved = self.expired
        if "blockhash" not in saved or height <= max(last, saved["last"]):
            return False
        # A later terminal request also covers an earlier blockhash whose lifetime has elapsed.
        return last == saved["last"] if blockhash == saved["blockhash"] else last < saved["last"]

    def remember(self, state):
        self.cached_at = time.monotonic()
        self.cache = state
        return state

    def submit(self, body):
        require(body.get("payer") == self.payer, "Wrong payer.")
        state = self.refresh(force=True)
        if state["status"] != "pending" or self.pending.get("signature") or self.pending["amount"] != chain.PRICE:
            return state
        wire = None
        if set(body) == {"payer","signed"}:
            wire = base64.b64decode(body["signed"], validate=True)
            expected = chain.message(self.t, self.pending["blockhash"])
            require(len(wire) == 65 + len(expected) and wire[0] == 1 and any(wire[1:65])
                    and wire[65:] == expected, "Wallet changed the licensed transaction.")
            signature = chain.encode(wire[1:65])
        else:
            require(set(body) in ({"payer","signature"}, {"payer","signature","blockhash"})
                    and any(chain.decode(body["signature"],64)),
                    "Expected the wallet transaction signature.")
            # An old wallet callback can arrive after a later attempt has opened. Unbound hints
            # need no delivery: signAndSend already submitted, and the finalized PDA decides.
            if body.get("blockhash") != self.pending["blockhash"]:
                return state
            signature = body["signature"]
        pending = self.pending
        self.record("pending", blockhash=pending["blockhash"], last=pending["last"],
                    fee=pending["fee"], deposit=pending["deposit"], amount=pending["amount"], signature=signature)
        # signAndSend wallets already published. A signature is only a hint, never a grant.
        if wire is not None:
            result = chain.rpc("sendTransaction", [chain.b64(wire),
                               {"encoding":"base64","preflightCommitment":"confirmed",
                                "skipPreflight":False,"maxRetries":4}])
            require(result == signature, "Delivery uncertain. Wait for finalized state.")
        return dict(state, signature=signature)


def handler_for(checkout, prefix):
    assets = {"":("order.html","text/html"), "checkout.css":("checkout.css","text/css"),
              "checkout.js":("checkout.js","application/javascript")}

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def setup(self):
            super().setup()
            self.connection.settimeout(8)

        def reply(self, code, body, mime="application/json"):
            if not isinstance(body, bytes):
                body = json.dumps(body).encode()
            self.send_response(code)
            self.send_header("Content-Type", mime+"; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Content-Security-Policy", "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'")
            self.send_header("Referrer-Policy","no-referrer")
            self.send_header("X-Content-Type-Options","nosniff")
            self.send_header("Cache-Control","no-store")
            self.end_headers()
            self.wfile.write(body)

        def handle_request(self, post):
            host = "127.0.0.1:" + str(self.server.server_port)
            if (self.headers.get("Host") != host or not self.path.startswith(prefix)
                    or self.headers.get("Origin", "http://"+host) != "http://"+host):
                return self.reply(403, {})
            op = self.path[len(prefix):]
            if not post and op in assets:
                file, mime = assets[op]
                return self.reply(200, (ROOT / "checkout" / file).read_bytes(), mime)
            if (post and op not in ("prepare","submit","reconcile")) or (not post and op != "status"):
                return self.reply(404, {})
            try:
                if post:
                    require(self.headers.get("Origin") == "http://"+host and
                            self.headers.get_content_type() == "application/json" and
                            not self.headers.get("Transfer-Encoding"), "Invalid origin or content type.")
                    length = int(self.headers.get("Content-Length", 0))
                    require(1 <= length <= 2048,"Invalid body size.")
                    body = json.loads(self.rfile.read(length))
                    require(isinstance(body, dict) and body.get("payer") == checkout.payer, "Payer mismatch.")
                with checkout.lock:
                    if op == "reconcile":
                        require(isinstance(body.get("waiting"), str) and 1 <= len(body["waiting"]) <= 64,
                                "Invalid request to reconcile.")
                        answer = checkout.refresh(waiting=body["waiting"])
                    else:
                        answer = checkout.submit(body) if op == "submit" else checkout.refresh(prepare=op=="prepare")
            except (OSError, ValueError, KeyError, TypeError, IndexError, CheckoutError, subprocess.SubprocessError):
                return self.reply(503, {"status":"unavailable","error":"Check the existing license and retry. Do not transfer manually."})
            return self.reply(200, answer)

        def do_GET(self):
            self.handle_request(False)

        def do_POST(self):
            self.handle_request(True)

    return Handler


def serve(checkout):
    prefix = "/" + secrets.token_urlsafe(24) + "/"
    with http.server.ThreadingHTTPServer(("127.0.0.1",0), handler_for(checkout,prefix)) as server:
        server.timeout = 1
        print(f"http://127.0.0.1:{server.server_port}{prefix}", flush=True)
        poll_at = time.monotonic()
        stop_at = time.monotonic() + 1800
        while not checkout.done.is_set() and time.monotonic() < stop_at:
            server.handle_request()
            if checkout.pending and time.monotonic() >= poll_at:
                try:
                    with checkout.lock:
                        checkout.refresh()
                except (OSError, ValueError, KeyError, TypeError, IndexError, CheckoutError, subprocess.SubprocessError):
                    pass  # Stay pending on outages. Only a verified record may activate the buyer.
                poll_at = time.monotonic()+3
        if not checkout.done.is_set():
            raise CheckoutError("Local session ended. Run the same command to recover the original purchase.")
        print("Verified the finalized Mainnet license and saved the configuration.", flush=True)
        show_local_start(checkout.path)
        # Keep the confirmation page available briefly after CLI activation.
        until = time.monotonic()+19
        while time.monotonic() < until:
            server.handle_request()


def run(path, requested_payer):
    try:
        configured, _ = config_values(private_read(path, public_config=True))
    except FileNotFoundError:
        configured = ""
    if requested_payer and configured and configured != requested_payer:
        raise CheckoutError("The activation address differs from wallet.payer.")
    payer = check_payer(configured or requested_payer)
    with locked_state(payer) as (journal, locked):
        require(locked, "This wallet already has a local checkout. Use the existing page.")
        init_config(path, payer)
        raw = private_read(path, public_config=True)
        configured, active = config_values(raw)
        require(configured == payer, "The activation wallet changed.")
        if active:
            verify(active, payer)
            if path.stat().st_mode & 0o077:
                require(private_read(path, public_config=True) == raw, "The configuration changed.")
                write_private(path, raw)
            print("License verified by the engine. No payment required.", flush=True)
            show_local_start(path)
            return
        try:
            prior = private_read(path.parent / "license.token").decode().rstrip("\r\n")
        except FileNotFoundError:
            prior = None
        if prior is not None:
            activate(path, payer, prior)
            return
        with_license(raw, payer, MARKER)
        require(os.access(VERIFIER, os.X_OK), "The Linux verifier must be executable.")
        chain.profile()
        if core_check(payer):
            activate(path, payer, MARKER)
            print("Existing Mainnet license restored. No payment required.", flush=True)
            show_local_start(path)
            return
        checkout = Checkout(path, payer, journal)
        if checkout.refresh()["status"] == "active":
            show_local_start(path)
            return
        serve(checkout)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, default=Path("config.toml"))
    parser.add_argument("--payer", help="public Solana activation wallet (required for a new configuration)")
    args = parser.parse_args()
    try:
        run(args.config.absolute(), args.payer)
    except KeyboardInterrupt:
        parser.exit(130, "\nResume with the same command and wallet.\n")
    except (CheckoutError, OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as e:
        msg = str(e) if isinstance(e, CheckoutError) else "Cannot complete checkout. Check connectivity, local files and settings, then resume with the same wallet."
        parser.exit(2, msg + "\n")
