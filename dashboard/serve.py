#!/usr/bin/env python3
"""Loopback-only Rust observations. Python standard library, read-only journal."""
import argparse
from collections import Counter, OrderedDict, deque
from datetime import datetime
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import math
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time
from urllib.parse import urlsplit

ASSETS = {"/": ("index.html", "text/html; charset=utf-8"),
          "/i18n.js": ("i18n.js", "text/javascript; charset=utf-8"),
          "/energy.css": ("energy.css", "text/css; charset=utf-8"),
          "/energy-prism.svg": ("energy-prism.svg", "image/svg+xml"),
          "/rust-observations.js": ("rust-observations.js", "text/javascript; charset=utf-8"),
          "/rust-observations.css": ("rust-observations.css", "text/css; charset=utf-8")}
FIELDS = {"mode", "kind", "status", "slot", "route_kind", "amount_in", "amount_out",
          "net_lamports", "gross_lamports", "unix_ms", "latency_ms", "historical_net_lamports",
          "historical_outcome", "dexes", "exact_match", "sol_lamports", "wsol_lamports",
          "simulation_status", "latency_kind", "rpc_ms", "simulation_ms", "skip_reason"}
def is_number(value):
    return type(value) in (float, int) and math.isfinite(value)

class Window:
    def __init__(self, mode, session, name):
        self.mode, self.session, self.name = mode, session, name
        self.feed = deque(maxlen=150)
        self.latencies = deque(maxlen=2048)
        self.routes = {"two_pool": Counter(), "three_pool": Counter()}
        self.count = self.quoted = self.positive = self.unknown = 0
        self.sol = self.wsol = self.slot = self.updated = None
        self.latest_status = ""
        self.finished = False
        self.tracked = OrderedDict()
        self.simulations = {}

    def update(self, row):
        if type(row.get("unix_ms")) == int:
            self.updated = row["unix_ms"]
        for key, field in (("slot", "slot"), ("sol_lamports","sol"), ("wsol_lamports","wsol")):
            if type(row.get(key)) == int:
                setattr(self, field, row[key])
        self.latest_status = str(row.get("status", ""))
        scope=row.get("simulation_scope")
        if scope in {"recent_public_pool_message","own_exact_input_direct_swaps"}:
            fields=("status","slot","quote_slot","units_consumed","simulation_error","wire_bytes","candidate_simulation_attempted")
            self.simulations[scope]={k:row[k] for k in fields if k in row}
        signature = row.get("_signature")
        if row.get("_update") and isinstance(signature,str):
            decision = self.tracked.get(signature)
            if decision:
                # Finality dominates any late ACK. A receipt can contain a cost without PnL.
                if not decision.get("_final"):
                    decision["status"] = self.latest_status
                    decision["_final"] = bool(row.get("_final"))
                    if type(row.get("paid_fee_lamports")) == int: decision["paid_fee_lamports"] = row["paid_fee_lamports"]
            return
        if row["kind"] == "end":
            self.finished = True
        if row["kind"] != "decision":
            return
        public = {key:row[key] for key in FIELDS if key in row}
        if "dexes" not in public and isinstance(row.get("legs"),list):
            public["dexes"]=[leg["dex"] for leg in row["legs"] if isinstance(leg,dict) and isinstance(leg.get("dex"),str)]
        self.feed.append(public)
        if isinstance(signature,str):
            self.tracked[signature] = public
            if len(self.tracked)>150: self.tracked.popitem(last=False)
        self.count += 1
        kind = self.routes.get(row.get("route_kind"))
        net = row.get("net_lamports")
        known_net = type(net) == int
        is_quoted = known_net or type(row.get("amount_out")) == int
        if kind is not None:
            kind["observed"] += 1
            kind["quoted"] += int(is_quoted)
            kind["known_net"] += int(known_net)
            kind["positive"] += int(known_net and net > 0)
        self.quoted += is_quoted
        if known_net:
            self.positive += net > 0
        else:
            self.unknown += 1
        latency = row.get("latency_ms")
        if is_number(latency) and latency >= 0:
            self.latencies.append(latency)

    def render(self):
        ls = sorted(self.latencies)
        def percentile(p):
            return ls[math.ceil(len(ls)*p)-1] if ls else None
        return {"mode":self.mode, "window":self.name, "session":self.session,
                "finished":self.finished, "status":self.latest_status, "slot":self.slot,
                "updated":self.updated, "sol_lamports":self.sol, "wsol_lamports":self.wsol,
                "count":self.count, "quoted":self.quoted, "positive":self.positive,
                "unknown":self.unknown, "routes":self.routes,
                "p50_ms":percentile(.5), "p95_ms":percentile(.95),
                "latencies":list(self.latencies)[-80:],
                "simulations":self.simulations,"feed":list(reversed(self.feed))}

class EngineStages:
    """Translate the existing Rust stdout off the trading process; both transports may contain the same signature."""
    def __init__(self):
        self.generation = 0
        self.latest_started = 0

    def convert(self,e,stamp):
        stage=e.get("stage")
        if stage == "LIVE_STREAM_STARTED":
            self.generation+=1
            self.latest_started=e.get("slot",0)
        if not self.generation: return None
        row={"session":f"engine-{self.generation}-{self.latest_started}","window":f"Live · {self.latest_started}",
             "mode":"live","kind":"status","unix_ms":stamp,"slot":e.get("slot")}
        if stage=="LIVE_STREAM_STARTED":
            row.update(kind="start",status="Stream connected")
        elif stage=="ENGINE_STOPPED":
            row.update(kind="end",status="Window finished · "+str(e.get("reason","")))
        elif stage=="ENGINE_TELEMETRY":
            wallet=e.get("wallet") or {}
            row.update(slot=e.get("latest_account_slot"),sol_lamports=wallet.get("sol_lamports"),
                       wsol_lamports=wallet.get("wsol_lamports"),status="Receiving telemetry")
        elif stage=="POST":
            row.update(kind="decision",_signature=e.get("signature"),amount_in=e.get("amount_in"),route_kind=e.get("route_kind"),
                       latency_ms=e.get("frame_to_post_ms"),status="POST started")
            gross,fee,tip=(e.get(k) for k in ("gross_profit","network_fee_lamports","tip_lamports"))
            if all(type(x)==int for x in (gross,fee,tip)): row["net_lamports"]=gross-fee-tip
        elif stage=="ACK":
            row.update(_update=True,_signature=e.get("signature"),status="Delivery acknowledged")
        elif stage=="trade_status":
            obs=e.get("observation") or {}
            labels={"finalized_revert":"Reverted in block","finalized_success":"Executed in block",
                    "finalized_ok":"Executed in block","verified_expired":"Expired"}
            outcome=obs.get("outcome")
            row.update(_update=True,_signature=e.get("signature"),_final=outcome in labels,
                       status=labels.get(outcome,"Checking signature"),paid_fee_lamports=obs.get("fee_lamports"))
        elif stage in {"STALE_HOT_PATH_REJECTED","PACKET_BLOCKED"}:
            row.update(kind="decision",route_kind=e.get("route_kind"),status="Latency exceeded limit" if stage=="STALE_HOT_PATH_REJECTED" else "Packet rejected")
        else:
            return None
        return row

class Journal:
    def __init__(self, path):
        self.path = path
        self.identity = None
        self.offset = 0
        self.windows = OrderedDict()
        self.engine = EngineStages()
    def poll(self):
        try:
            f = self.path.open("rb")
        except FileNotFoundError:
            return
        with f:
            stat = os.fstat(f.fileno())
            identity = (stat.st_dev, stat.st_ino)
            if identity != self.identity or stat.st_size < self.offset:
                self.windows.clear()
                self.engine = EngineStages()
                self.offset = 0
                self.identity = identity
            f.seek(self.offset)
            for line in f:
                # The writer might still be producing the last record.
                if not line.endswith(b"\n"): break
                self.offset += len(line)
                try:
                    row = json.loads(line)
                except (ValueError, UnicodeError): continue
                if not isinstance(row, dict): continue
                stamp=None
                if isinstance(row.get("MESSAGE"),str):
                    try:
                        stamp=int(row.get("__REALTIME_TIMESTAMP",""))//1000
                    except (TypeError,ValueError): pass
                    try: row=json.loads(row["MESSAGE"])
                    except (ValueError,TypeError): continue
                if not isinstance(row,dict): continue
                if isinstance(row.get("stage"),str):
                    if isinstance(row.get("msk"),str):
                        try:
                            event_time=datetime.fromisoformat(row["msk"])
                            if event_time.utcoffset() is not None:
                                stamp=int(event_time.timestamp()*1000)
                        except (ValueError, OverflowError, OSError): pass
                    if stamp is None and type(row.get("unix_ms")) is int:
                        stamp=row["unix_ms"]
                    row=self.engine.convert(row,stamp)
                    if row is None: continue
                if row.get("mode") not in {"probe","live","replay"} or row.get("kind") not in {"start","end","decision","status"}: continue
                if not all(isinstance(row.get(k),str) and len(row[k]) <= 128 for k in ("window","session")): continue
                key = (row["session"],row["window"])
                if key not in self.windows:
                    if len(self.windows)>=12: self.windows.popitem(last=False)
                    self.windows[key]=Window(row["mode"],*key)
                self.windows[key].update(row)

def identity(path, *, follow=True):
    p = path.resolve() if follow else path.absolute()
    return hashlib.sha256((str(Path(__file__).resolve())+'\0'+str(p)).encode()).hexdigest()

class HostMetrics:
    """Local VPS measurements from procfs and the journal filesystem. No network access."""
    def __init__(self, path):
        self.path = path
        self.last = None
        self.previous_cpu = None
        self.sample = {}

    def get(self):
        now = time.monotonic()
        if self.last is not None and now - self.last < 3:
            return self.sample
        sample = {"profile": "vps"}
        try:
            cpu = Path("/proc/stat").read_text().splitlines()[0].split()
            ticks = [int(x) for x in cpu[1:9]]  # Exclude guest ticks already counted in user/nice.
            if cpu[0] == "cpu" and len(ticks) >= 5:
                total, idle = sum(ticks), sum(ticks[3:5])
                if self.previous_cpu:
                    old_total, old_idle = self.previous_cpu
                    if total > old_total and 0 <= idle-old_idle <= total-old_total:
                        sample["cpu"] = round(100 * (1-(idle-old_idle)/(total-old_total)), 1)
                self.previous_cpu = (total, idle)
        except (OSError, ValueError, IndexError):
            pass
        try:
            mem = {parts[0]: int(parts[1]) for line in Path("/proc/meminfo").read_text().splitlines()
                   if (parts := line.split()) and parts[0] in {"MemTotal:", "MemAvailable:"}}
            total, available = mem["MemTotal:"], mem["MemAvailable:"]
            if 0 <= available <= total and total > 0:
                sample["ram"] = round(100 * (1-available/total), 1)
        except (OSError, ValueError, KeyError, IndexError):
            pass
        try:
            fs_path = next(p for p in self.path.parents if p.is_dir())
            total, used, free = shutil.disk_usage(fs_path)
            sample["free_bytes"] = free
            if total:
                sample["disk"] = round(100 * used/total, 1)
        except (OSError, StopIteration):
            pass
        self.last, self.sample = now, sample
        return sample

def running(port, fingerprint, *, vps=False, live=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
    try:
        conn.request("GET", "/health")
        r = conn.getresponse()
        if r.status != 200: return False
        info=json.loads(r.read(1024))
        return (info.get("app") == "solana-arb-pro-dashboard" and info.get("journal") == fingerprint
                and (not vps or info.get("profile") == "vps")
                and (not live or info.get("live_journal") == identity(live, follow=False)))
    except (OSError,ValueError,http.client.HTTPException):
        return False
    finally: conn.close()

def serve(args, path):
    journal = Journal(path)
    live = Journal(args.live_journal) if args.live_journal else None
    host = HostMetrics(path) if args.vps else None
    fingerprint = identity(path)
    health = {"app": "solana-arb-pro-dashboard", "journal": fingerprint,
              "profile": "vps" if args.vps else "local", "instance": os.urandom(16).hex(),
              "live_journal": identity(args.live_journal, follow=False) if live else None}
    last_request = time.monotonic()
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            nonlocal last_request
            if self.headers.get("Host", "").split(":")[0] not in {"127.0.0.1","localhost"}:
                self.send_error(403)
                return
            resource = urlsplit(self.path).path
            if resource in ASSETS:
                name, mime = ASSETS[resource]
                data = (Path(__file__).parent/name).read_bytes()
            elif resource in {"/health","/api/events"}:
                mime = "application/json"
                if resource == "/health": result = health
                else:
                    journal.poll()
                    windows = dict(journal.windows)
                    if live:
                        live.poll()
                        for k, w in live.windows.items():
                            windows.pop(k, None)
                            windows[k] = w  # The current live journal takes precedence.
                    result = {"windows":[w.render() for w in windows.values()],
                              "host": host.get() if host else {"profile":"local"}}
                data = json.dumps(result,ensure_ascii=False,allow_nan=False).encode()
            else:
                self.send_error(404)
                return
            last_request = time.monotonic()
            self.send_response(200)
            self.send_header("Content-Type",mime)
            self.send_header("Content-Length",str(len(data)))
            self.send_header("Cache-Control","no-store")
            self.send_header("X-Content-Type-Options","nosniff")
            self.send_header("Content-Security-Policy","default-src 'self'; object-src 'none'; frame-ancestors 'none'; base-uri 'none'")
            self.end_headers()
            try: self.wfile.write(data)
            except (BrokenPipeError,ConnectionResetError): pass
        def log_message(self, fmt, *a): pass
    with HTTPServer(("127.0.0.1",args.port),Handler) as server:
        server.timeout = 1
        while args.idle_timeout == 0 or time.monotonic()-last_request < args.idle_timeout:
            server.handle_request()

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--journal",type=Path,default=Path(os.environ.get("ARB_EVENT_LOG","var/events.jsonl")))
    parser.add_argument("--live-journal",type=Path,help="Also follow this optional rotating live journal.")
    parser.add_argument("--vps",action="store_true",default=os.environ.get("ARB_DASHBOARD_VPS")=="1",
                        help="Show measurements for this VPS, read locally by the dashboard.")
    parser.add_argument("--port",type=int,default=int(os.environ.get("ARB_DASHBOARD_PORT",8785)))
    parser.add_argument("--idle-timeout",type=int,default=int(os.environ.get("ARB_DASHBOARD_IDLE_SECONDS",600)),help="Seconds without requests before exit, or 0 to keep open.")
    parser.add_argument("--ensure",action="store_true",help="Start in background unless this journal is already served.")
    args = parser.parse_args()
    if not 1<=args.port<=65535 or args.idle_timeout<0: parser.error("invalid port or timeout")
    # Keep a lexical path for polling so switching a 'current' symlink changes the input.
    path = args.journal.absolute()
    if args.live_journal:
        args.live_journal = args.live_journal.absolute()
        if args.live_journal == path:
            parser.error("use distinct primary and live journal paths")
    if args.ensure:
        if not running(args.port, identity(path), vps=args.vps, live=args.live_journal):
            cmd=[sys.executable,"-I","-B",str(Path(__file__).resolve()),"--port",str(args.port),
                 "--journal",str(path),"--idle-timeout",str(args.idle_timeout)]
            if args.vps: cmd.append("--vps")
            if args.live_journal: cmd.extend(["--live-journal",str(args.live_journal)])
            p=subprocess.Popen(cmd,stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,
                               start_new_session=(os.name!="nt"),close_fds=True)
            for _ in range(40):
                if running(args.port,identity(path), vps=args.vps, live=args.live_journal): break
                if p.poll() is not None: break
                time.sleep(.05)
            if not running(args.port,identity(path), vps=args.vps, live=args.live_journal):
                parser.exit(1,"Could not serve this journal. Choose a free ARB_DASHBOARD_PORT.\n")
        print(f"Dashboard: http://127.0.0.1:{args.port}/",flush=True)
    else:
        serve(args,path)

if __name__=="__main__":
    main()
