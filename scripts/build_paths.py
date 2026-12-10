"""Normalize compiler source locations so prebuilt Rust metadata is relocatable."""
import os
from pathlib import Path

def remap_args(arguments, project):
    cargo = Path(os.environ.get("CARGO_HOME", Path.home()/".cargo")).resolve()
    target = Path(os.environ.get("CARGO_TARGET_DIR", project/"target")).resolve()
    # rustc applies the last matching prefix. More specific prefixes belong last.
    prefixes = [(Path.home(), "/build-home"), (project, "/arb-release"), (cargo, "/cargo"), (target, "/cargo-target")]
    if "--out-dir" in arguments:
        out = Path(arguments[arguments.index("--out-dir")+1]).resolve()
        if out.name in ("deps","examples","build") and out.parent.name in ("release","debug"):
            # A --target-dir supplied on the Cargo command line overrides CARGO_TARGET_DIR.
            profile_root=out.parent.parent
            base=profile_root.parent if profile_root.name in ("x86_64-unknown-linux-gnu","x86_64-unknown-linux-musl") else profile_root
            prefixes.append((base,"/cargo-target"))
    return ["--remap-path-prefix="+str(path.resolve())+"="+replacement for path,replacement in prefixes]
