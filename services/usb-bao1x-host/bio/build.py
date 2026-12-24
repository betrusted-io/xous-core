#!/usr/bin/env python3
"""Build the BIO USB firmware C sources into Rust bio_code! macros and .bin images.

Sources live in the module directories next to this script; the conversion
scripts are the canonical copies in ../../libs/bio-lib/src/c.  Can be run from
any directory.

    python3 build.py                # build usb_host, usb_edge, usb_rx
    python3 build.py usb_host       # one module
    python3 build.py --listing      # also emit .dis listings
"""
from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
C_SCRIPTS = HERE.parents[2] / "libs" / "bio-lib" / "src" / "c"
INCLUDE = C_SCRIPTS / "include"
MODULES = ("usb_host", "usb_edge", "usb_rx")

# Stack reservation in bytes per module (the 4 KiB core RAM is shared between
# code/data and the downward-growing stack).  Core 0 is deliberately below
# the historical 256 B default so that this knob stays visible to maintainers
# and we do not discover it only when hunting for a free byte.
STACK_BYTES = {
    "usb_host": 250,
    "usb_edge": 256,
    "usb_rx": 256,
}

C_FLAGS = [
    "-std=c11", "-Wall", "-Wextra", "-ffreestanding", "-fno-common",
    "-ffunction-sections", "-fdata-sections", "-Os", "-fno-jump-tables",
    "-fverbose-asm",
    "-target", "riscv32-freestanding",
    "-mcpu=generic_rv32+zmmul+c"
    "+reserve_x16+reserve_x17+reserve_x18+reserve_x19"
    "+reserve_x20+reserve_x21+reserve_x22+reserve_x23"
    "+reserve_x24+reserve_x25+reserve_x26+reserve_x27"
    "+reserve_x28+reserve_x29+reserve_x30+reserve_x31",
    "-ffixed-x16", "-ffixed-x17", "-ffixed-x18", "-ffixed-x19",
    "-ffixed-x20", "-ffixed-x21", "-ffixed-x22", "-ffixed-x23",
    "-ffixed-x24", "-ffixed-x25", "-ffixed-x26", "-ffixed-x27",
    "-ffixed-x28", "-ffixed-x29", "-ffixed-x30", "-ffixed-x31",
]


def find_zig() -> str:
    env = os.environ.get("ZIG")
    if env:
        return env
    found = shutil.which("zig")
    if found:
        return found
    code = (
        "import pathlib, ziglang; "
        "p = pathlib.Path(ziglang.__file__).resolve().parent / 'zig'; "
        "print(p if p.exists() else '')"
    )
    out = subprocess.check_output([sys.executable, "-c", code], text=True).strip()
    if out:
        return out
    raise SystemExit("error: zig not found (set ZIG or `pip install ziglang`)")


def build_module(module: str, zig: str, listing: bool) -> None:
    src_dir = HERE / module
    src = src_dir / "main.c"
    if not src.exists():
        raise SystemExit(f"error: missing {src}")
    with tempfile.TemporaryDirectory(prefix=f"bio-{module}-") as tmp:
        zig_out = Path(tmp)
        asm = zig_out / f"{module}.s"
        cmd = [zig, "cc", "-S", "-o", str(asm), str(src),
               f"-I{src_dir}", f"-I{INCLUDE}", *C_FLAGS]
        subprocess.run(cmd, check=True)
        stack_bytes = STACK_BYTES.get(module, 256)
        print(f"   stack: {stack_bytes} B", file=sys.stderr)
        conv = [
            sys.executable, str(C_SCRIPTS / "clang2rustasm.py"), module,
            "--zig-out", str(zig_out),
            "-o", str(src_dir / f"{module}.rs"),
            "--emit-binary", "--zig-exe", zig,
            "--stack-size", str(stack_bytes),
        ]
        if listing:
            conv.append("--emit-listing")
        subprocess.run(conv, check=True)
        if listing:
            dis = src_dir / f"{module}.dis"
            if dis.exists():
                subprocess.run([sys.executable, str(C_SCRIPTS / "map_regs.py"),
                                str(dis), str(dis)], check=True)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("modules", nargs="*", choices=MODULES)
    ap.add_argument("--listing", action="store_true")
    args = ap.parse_args()
    modules = args.modules or list(MODULES)
    zig = find_zig()
    for m in modules:
        print(f"== {m}", file=sys.stderr)
        build_module(m, zig, args.listing)
    return 0


if __name__ == "__main__":
    sys.exit(main())
