#!/usr/bin/env python3
"""Fail when .rust-version and the flake's locked Rust release differ.

CI installs the release named in .rust-version. The dev shell uses fenix's stable
toolchain at the revision locked in flake.lock, and flake.nix refuses to evaluate
when the two differ. This check catches the same drift without Nix, for example
a flake.lock update committed without entering the dev shell: it reads the rustc
download URL in fenix's data/stable.json at the locked revision.

Usage: scripts/check_rust_version.py [--stable-json PATH]
PATH is a local copy of fenix's data/stable.json (default: fetch it from GitHub).
"""

import argparse
import json
from pathlib import Path
import re
import sys
import urllib.request

ROOT = Path(__file__).resolve().parent.parent
TARGET = "x86_64-unknown-linux-gnu"


def locked_fenix(lock):
    nodes = lock["nodes"]
    node = nodes[nodes[lock["root"]]["inputs"]["fenix"]]["locked"]
    if node.get("type") != "github":
        raise ValueError(f"expected a GitHub fenix input, got {node.get('type')}")
    return node["owner"], node["repo"], node["rev"]


def rustc_release(stable):
    url = stable["pkg"]["rustc"]["target"][TARGET]["url"]
    match = re.search(r"/rustc-([0-9]+\.[0-9]+\.[0-9]+)-", url)
    if not match:
        raise ValueError(f"cannot read the Rust release from {url}")
    return match.group(1)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--stable-json", type=Path)
    args = parser.parse_args()
    pinned = (ROOT / ".rust-version").read_text().strip()
    owner, repo, rev = locked_fenix(json.loads((ROOT / "flake.lock").read_text()))
    if args.stable_json:
        stable = json.loads(args.stable_json.read_text())
    else:
        url = f"https://raw.githubusercontent.com/{owner}/{repo}/{rev}/data/stable.json"
        with urllib.request.urlopen(url, timeout=60) as response:
            stable = json.load(response)
    locked = rustc_release(stable)
    if locked != pinned:
        print(
            f"flake.lock pins {owner}/{repo}@{rev[:12]} with stable Rust {locked}, "
            f"but .rust-version (CI's toolchain) says {pinned}. "
            "Change one so both name the same release.",
            file=sys.stderr,
        )
        return 1
    print(f"Rust {pinned}: .rust-version matches the flake's fenix pin ({rev[:12]})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
