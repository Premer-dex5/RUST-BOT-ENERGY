#!/usr/bin/env python3
"""Supply the release interface crate with its pinned, verified Linux Rust implementation."""
import hashlib
import json
from pathlib import Path
import os
import subprocess
import sys
sys.dont_write_bytecode=True
from build_paths import remap_args

rustc, *args = sys.argv[1:]
args.extend(remap_args(args, Path(__file__).resolve().parents[1]))
def argument(name):
    return args[args.index(name) + 1] if name in args else None

if argument("--crate-name") == "arb_core":
    vendor_root = Path(__file__).resolve().parents[1] / "crates/arb-core/vendor"
    version = subprocess.check_output([rustc, "-vV"], text=True)
    host = next(line[6:] for line in version.splitlines() if line.startswith("host: "))
    target = argument("--target") or host
    folder = vendor_root / target
    manifest_file = folder / "manifest.json"
    if not manifest_file.is_file():
        sys.exit(f"arb-core has no packaged release for {target}")
    manifest = json.loads(manifest_file.read_text())
    if (manifest["rustc"] not in version or target != manifest["target"]
            or host not in ("x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl")):
        sys.exit("arb-core requires its pinned x86_64 Linux toolchain")
    binary = folder / "libarb_core_impl.rlib"
    if hashlib.sha256(binary.read_bytes()).hexdigest() != manifest["sha256"]:
        sys.exit("arb-core hash differs from the release manifest")
    args.extend(["--extern", "arb_core_impl=" + str(binary), "-L", "dependency=" + str(folder)])
if "--crate-name" in args:
    args.extend(["--diagnostic-width", "240"])
os.execvp(rustc, [rustc, *args])
