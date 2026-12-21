#!/usr/bin/env python3
"""Writes the acknowledgments.txt that the release archives hold.

    acknowledgments.py TARGET... > acknowledgments.txt

It is the repository's acknowledgments.txt (the licenses of the code
super's Go implementation took from elsewhere, which the port carries
over) followed by the license files of every crate built into the super
binary for any of the Rust TARGETs (its normal dependencies, transitively,
from `cargo metadata`; build and dev dependencies aren't in the binary).
The crates' sources must be downloaded (`cargo fetch`).  A crate whose
package has no license file is listed with its license expression, and a
license text shared by several crates (e.g., the Apache License) is
written once, after the first of them, and the rest refer to it.
"""

import json
import os
import re
import subprocess
import sys

LICENSE_FILE = re.compile(r"^(LICEN[CS]E|COPYING|COPYRIGHT|NOTICE|UNLICENSE)([-._].*)?$", re.I)


def metadata(target):
    out = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", target],
        check=True,
        stdout=subprocess.PIPE,
    ).stdout
    return json.loads(out)


def binary_crates(meta):
    """The ids of the packages built into the super binary."""
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    root = next(p["id"] for p in meta["packages"] if p["name"] == "super" and p["source"] is None)
    seen, todo = set(), [root]
    while todo:
        id = todo.pop()
        if id in seen:
            continue
        seen.add(id)
        for dep in nodes[id]["deps"]:
            if any(k["kind"] is None for k in dep["dep_kinds"]):
                todo.append(dep["pkg"])
    return seen


def license_files(pkg):
    root = os.path.dirname(pkg["manifest_path"])
    names = sorted(n for n in os.listdir(root) if LICENSE_FILE.match(n))
    if pkg.get("license_file"):
        lf = os.path.normpath(os.path.join(root, pkg["license_file"]))
        rel = os.path.relpath(lf, root)
        if rel not in names and os.path.isfile(lf):
            names.append(rel)
    out = []
    for n in names:
        path = os.path.join(root, n)
        if os.path.isfile(path):
            with open(path, encoding="utf-8", errors="replace") as f:
                out.append((n, f.read().strip() + "\n"))
    return out


def main():
    targets = sys.argv[1:]
    if not targets:
        sys.exit(__doc__)
    pkgs = {}
    for t in targets:
        meta = metadata(t)
        byid = {p["id"]: p for p in meta["packages"]}
        for id in binary_crates(meta):
            p = byid[id]
            if p["source"] is not None:
                pkgs[(p["name"], p["version"])] = p
    with open("acknowledgments.txt", encoding="utf-8") as f:
        out = [f.read().rstrip("\n") + "\n"]
    out.append(
        "\n# Rust crates\n\n"
        "The super binary is built with these Rust crates, under these licenses.\n"
    )
    first = {}  # license text -> the crate that first showed it
    for key in sorted(pkgs):
        p = pkgs[key]
        name = f"{p['name']} {p['version']}"
        where = p.get("repository") or p.get("homepage") or f"https://crates.io/crates/{p['name']}"
        out.append(f"\n# Begin {name} ({p.get('license') or 'see below'}) {where}\n")
        files = license_files(p)
        if not files:
            out.append(f"Licensed under {p.get('license')}; the package has no license file.\n")
        for fname, text in files:
            norm = " ".join(text.split())
            if norm in first:
                out.append(f"{fname}: the same as {first[norm]}'s.\n")
            else:
                first[norm] = f"{name} {fname}"
                out.append(f"## {fname}\n{text}")
        out.append(f"# End {name}\n")
    sys.stdout.write("".join(out))


if __name__ == "__main__":
    main()
