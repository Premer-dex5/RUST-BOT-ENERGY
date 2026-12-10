#!/usr/bin/env python3
"""Open the buyer's read-only dashboard in a browser on this computer."""
import argparse
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import shlex
import socket
import subprocess
import sys
import time
import webbrowser


ROOT = Path(__file__).resolve().parents[1]
SERVER = ROOT / "dashboard" / "serve.py"
APP = "solana-arb-pro-dashboard"
LOOPBACK = "127.0.0.1"


def valid_health(value):
    return (isinstance(value, dict) and value.get("app") == APP
            and value.get("profile") in ("vps", "local")
            and isinstance(value.get("journal"), str) and bool(re.fullmatch(r"[a-f0-9]{64}", value["journal"]))
            and isinstance(value.get("instance"), str) and bool(re.fullmatch(r"[a-f0-9]{32}", value["instance"])))


def health(port):
    conn = http.client.HTTPConnection(LOOPBACK, port, timeout=1)
    try:
        conn.request("GET", "/health")
        res = conn.getresponse()
        if res.status == 200:
            data = json.loads(res.read(4097))
            if valid_health(data):
                return data
    except (OSError, ValueError, UnicodeError, http.client.HTTPException):
        pass
    finally:
        conn.close()
    return {}


def can_bind(port):
    with socket.socket() as test:
        if os.name == "nt":
            test.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
        try:
            test.bind((LOOPBACK, port))
        except OSError:
            return False
        return True


def ports(preferred, matches):
    """Prefer a verified existing instance, even if an earlier port became free."""
    free = []
    for port in range(preferred, min(preferred + 16, 65536)):
        if can_bind(port):
            free.append(port)
        elif matches(health(port)):
            return port, []
    return None, free


def show(port, no_browser):
    url = f"http://{LOOPBACK}:{port}/"
    print(url, flush=True)
    gui = os.name == "nt" or sys.platform == "darwin" or os.getenv("DISPLAY") or os.getenv("WAYLAND_DISPLAY")
    if not no_browser and gui:
        try:
            webbrowser.open(url, new=2)
        except (OSError, webbrowser.Error):
            pass  # The printed URL remains usable when no browser is registered.


def local(args):
    journal = (args.journal or ROOT / "var" / "events.jsonl").resolve()
    fingerprint = hashlib.sha256((str(SERVER.resolve()) + "\0" + str(journal)).encode()).hexdigest()

    def matches(data):
        return data.get("profile") == "local" and data.get("journal") == fingerprint

    existing, free = ports(args.port, matches)
    if existing is not None:
        show(existing, args.no_browser)
        return
    for port in free:
        ensure = subprocess.run([sys.executable, "-I", "-B", str(SERVER), "--ensure", "--port", str(port),
                                 "--journal", str(journal)], cwd=ROOT, stdout=subprocess.DEVNULL,
                                stderr=subprocess.PIPE, text=True)
        if matches(health(port)):
            show(port, args.no_browser)
            return
        if ensure.returncode and can_bind(port):
            raise RuntimeError(ensure.stderr.strip() or "dashboard startup failed")
    raise RuntimeError("no available local dashboard port; choose --port")


def remote(args):
    # Read the expected instance over the authenticated SSH host. Customers often
    # have identical journal paths on different VPSs, so a path hash alone is insufficient.
    code = (f"import http.client,sys; c=http.client.HTTPConnection('127.0.0.1',{args.remote_port},timeout=4);"
            "c.request('GET','/health');r=c.getresponse();sys.exit(1) if r.status!=200 else None;"
            "sys.stdout.buffer.write(r.read(4097))")
    query = subprocess.run(["ssh", "-T", "-o", "ConnectTimeout=10", "--", args.ssh,
                            "python3 -c " + shlex.quote(code)], stdout=subprocess.PIPE)
    try:
        expected = json.loads(query.stdout) if query.returncode == 0 else None
    except (ValueError, UnicodeError):
        expected = None
    if not valid_health(expected) or expected["profile"] != "vps":
        raise RuntimeError("VPS dashboard did not pass /health; check SSH and solana-arb-pro-dashboard.service")

    def matches(data):
        return (data.get("profile"), data.get("journal"), data.get("instance")) == (
            "vps", expected["journal"], expected["instance"])

    existing, free = ports(args.port, matches)
    if existing is not None:
        show(existing, args.no_browser)
        return
    for port in free:
        forward = f"{LOOPBACK}:{port}:{LOOPBACK}:{args.remote_port}"
        proc = subprocess.Popen(["ssh", "-N", "-T", "-o", "ExitOnForwardFailure=yes",
                                 "-o", "ServerAliveInterval=30", "-o", "ServerAliveCountMax=3",
                                 "-o", "ConnectTimeout=10", "-L", forward, "--", args.ssh])
        try:
            deadline = time.monotonic() + 40
            while time.monotonic() < deadline and proc.poll() is None:
                if matches(health(port)):
                    print("SSH tunnel active. Keep this terminal open; Ctrl+C closes the tunnel.", flush=True)
                    show(port, args.no_browser)
                    if proc.wait():
                        raise RuntimeError("SSH tunnel disconnected")
                    return
                time.sleep(.15)
            if proc.poll() is not None:
                # Another launcher may have claimed this port after the scan.
                if matches(health(port)):
                    show(port, args.no_browser)
                    return
                if not can_bind(port):
                    continue
                raise RuntimeError("SSH port forwarding failed; check the SSH output")
            raise RuntimeError("forwarded endpoint does not match the VPS dashboard")
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
    raise RuntimeError("no available local port for SSH; choose --port")


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--ssh", metavar="USER@HOST", help="SSH host or alias for your configured VPS dashboard")
    p.add_argument("--port", type=int, default=8785, help="first local port to try (default: 8785)")
    p.add_argument("--remote-port", type=int, default=8785, help="VPS dashboard loopback port")
    p.add_argument("--journal", type=Path, help="local mode only; default is var/events.jsonl in this release")
    p.add_argument("--no-browser", action="store_true", help="print the verified URL without opening a browser")
    args = p.parse_args()
    if not all(1 <= n <= 65535 for n in (args.port, args.remote_port)):
        p.error("port must be 1..65535")
    if args.ssh is not None and (args.journal or not re.fullmatch(r"[a-zA-Z0-9_][a-zA-Z0-9_@.:%+\[\]-]*", args.ssh)):
        p.error("supply an SSH host or configured alias; --journal is local-only")
    try:
        (remote if args.ssh else local)(args)
    except (OSError, RuntimeError) as error:
        p.exit(1, f"{error}\n")
    except KeyboardInterrupt:
        p.exit(0, "Closed.\n")


if __name__ == "__main__":
    main()
