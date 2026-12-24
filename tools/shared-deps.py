#!/usr/bin/env python3
"""Writes crates/fireside-deps/Cargo.toml, which has every way of building Fireside share its dependencies.

    python tools/shared-deps.py            # after changing dependencies or their features
    python tools/shared-deps.py --check    # only says whether it's up to date

Cargo builds a dependency with the features the crates being built ask for. Those differ between
`-p fireside`, `-p fireside-server` and so on, so going from one to the other would build tokio, serde and
hundreds that use them again. fireside-deps asks for all the features any of them needs, on Windows (where
Fireside is developed), so there's one build of each.

Out of date, it only costs build time. Run it on Windows. It reads Cargo's build plan, which stable Cargo only
prints with RUSTC_BOOTSTRAP set; nothing is built with that.
"""

import json
import os
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
CRATE = ROOT / "crates" / "fireside-deps"
SELECTIONS = (["fireside"], ["fireside-server"], ["fireside-core"], ["fireside", "fireside-server"])
# For tests only. It makes tokio's clock slower, so programs shouldn't have it.
LEAVE_OUT = {("tokio", "test-util")}
HEAD = """\
# Written by tools/shared-deps.py, which says what it's for. Don't edit it by hand.
[package]
name = "fireside-deps"
description = "Has every way of building Fireside share its dependencies. No code."
version.workspace = true
edition.workspace = true
license.workspace = true
repository.workspace = true
publish.workspace = true

[lints.cargo]
# It only has them for their features.
unused_dependencies = "allow"

[target.'cfg(windows)'.dependencies]
"""


def features(selection: list[str]) -> dict[str, set[str]]:
    """The features of each dependency that ends up in the programs, by package id."""
    command = ["cargo", "build", "-Zunstable-options", "--unit-graph"]
    for package in selection:
        command += ["-p", package]
    env = dict(os.environ, RUSTC_BOOTSTRAP="1")
    units = json.loads(subprocess.run(command, cwd=ROOT, env=env, check=True, stdout=subprocess.PIPE).stdout)["units"]
    kind = lambda i: units[i]["target"]["kind"][0]
    ours = lambda i: units[i]["pkg_id"].startswith("path+")
    found, seen = {}, set()
    todo = [i for i in range(len(units)) if ours(i) and kind(i) != "custom-build"]
    while todo:
        i = todo.pop()
        if i in seen:
            continue
        seen.add(i)
        if not ours(i):
            found.setdefault(units[i]["pkg_id"], set()).update(units[i]["features"])
        # What only runs while compiling is built apart anyway.
        todo += [d["index"] for d in units[i]["dependencies"] if kind(d["index"]) not in ("proc-macro", "custom-build")]
    return found


def asked_for(plans: list[dict[str, set[str]]]) -> dict[str, set[str]]:
    """The features to ask for: all of a dependency's, if the plans differ on them."""
    wanted = {}
    for package in set().union(*plans):
        sets = [plan[package] for plan in plans if package in plan]
        if package.startswith("registry+") and any(s != sets[0] for s in sets):
            wanted[package] = set().union(*sets)
    return wanted


def write(wanted: dict[str, set[str]]) -> str:
    lines = []
    for package, features in wanted.items():
        name, version = re.fullmatch(r".*#(.+)@([^+]+).*", package).groups()
        major, minor, _ = version.split(".", 2)
        short = major if major != "0" else f"0.{minor}"
        chosen = sorted(f for f in features if (name, f) not in LEAVE_OUT)
        lines.append(
            f'{name}-{short.replace(".", "_")} = {{ package = "{name}", version = "{short}", '
            f"default-features = false, features = {json.dumps(chosen)} }}\n"
        )
    return HEAD + "".join(sorted(lines))


def manifest() -> str:
    path = CRATE / "Cargo.toml"
    before = path.read_text(encoding="utf-8") if path.exists() else None
    lock = (ROOT / "Cargo.lock").read_bytes()
    try:
        # From nothing, or it would keep what's no longer needed. What it asks for makes dependencies ask for
        # more themselves, so again until nothing's added.
        wanted: dict[str, set[str]] = {}
        while True:
            path.write_text(write(wanted), encoding="utf-8", newline="\n")
            more = asked_for([features(s) for s in SELECTIONS])
            merged = {p: wanted.get(p, set()) | more.get(p, set()) for p in wanted.keys() | more.keys()}
            if write(merged) == write(wanted):
                return write(wanted)
            wanted = merged
    finally:
        if before is not None:
            path.write_text(before, encoding="utf-8", newline="\n")
        (ROOT / "Cargo.lock").write_bytes(lock)


def main() -> int:
    text = manifest()
    path = CRATE / "Cargo.toml"
    if path.read_text(encoding="utf-8") == text:
        print("crates/fireside-deps is up to date")
        return 0
    if "--check" in sys.argv[1:]:
        print("crates/fireside-deps is out of date: run python tools/shared-deps.py")
        return 1
    path.write_text(text, encoding="utf-8", newline="\n")
    print("wrote crates/fireside-deps/Cargo.toml")
    return 0


if __name__ == "__main__":
    sys.exit(main())
