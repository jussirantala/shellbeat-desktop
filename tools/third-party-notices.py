#!/usr/bin/env python3
"""Writes THIRD-PARTY-NOTICES.md: the licences of the Rust crates in the program and of the bundled font.

Run it after a dependency changes: python3 tools/third-party-notices.py
"""
import json
import os
import re
import subprocess

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TARGETS = ["aarch64-apple-darwin", "x86_64-apple-darwin", "x86_64-pc-windows-msvc"]
LICENCE_FILE = re.compile(r"(licen[cs]e|copying|notice|copyright|unlicense|ofl|ufl)", re.I)
SOURCE_FILE = re.compile(r"\.(rs|c|h|py|toml|sh|html|hbs|json|in)$", re.I)


# Words that prove that a licence named without a text is printed somewhere.
PROOF = {
    "MIT": "Permission is hereby granted, free of charge",
    "Apache-2.0": "Apache License",
    "BSL-1.0": "Boost Software License",
}


def shipped_packages():
    """The packages that are linked into the program on any target; build and test tools are not."""
    found = {}
    for target in TARGETS:
        command = ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", target]
        data = json.loads(subprocess.check_output(command, cwd=ROOT))
        packages = {p["id"]: p for p in data["packages"]}
        nodes = {n["id"]: n for n in data["resolve"]["nodes"]}
        waiting, seen = [data["resolve"]["root"]], set()
        while waiting:
            package = waiting.pop()
            if package in seen:
                continue
            seen.add(package)
            for dep in nodes[package]["deps"]:
                if any(kind["kind"] is None for kind in dep["dep_kinds"]):
                    waiting.append(dep["pkg"])
        seen.remove(data["resolve"]["root"])
        found.update((i, packages[i]) for i in seen)
    return sorted(found.values(), key=lambda p: (p["name"].lower(), p["version"]))


def read(path):
    with open(path, encoding="utf-8", errors="replace") as file:
        lines = [line.rstrip() for line in file.read().replace("\r", "").split("\n")]
    return "\n".join(lines).strip()


def licence_texts(package):
    folder = os.path.dirname(package["manifest_path"])
    found = []
    for place, folders, names in os.walk(folder):
        folders[:] = sorted(d for d in folders if d not in ("tests", "examples", "benches", "target"))
        for name in sorted(names):
            if LICENCE_FILE.match(name) and not SOURCE_FILE.search(name):
                found.append(os.path.join(place, name))
    # Of a choice of licences the MIT one applies, so that the others need no copy.
    choice = re.split(r" OR |/", package["license"] or "")
    if "MIT" in [part.strip() for part in choice]:
        top = [f for f in found if os.path.dirname(f) == folder]
        mit = [f for f in top if "MIT" in os.path.basename(f).upper()]
        if mit:
            found = [f for f in found if f not in top or f in mit]
    return [text for text in map(read, found) if text]


def main():
    packages = shipped_packages()
    users = {}  # licence text to the packages that carry it
    without = []
    for package in packages:
        texts = licence_texts(package)
        for text in texts:
            users.setdefault(text, []).append(package)
        if not texts:
            without.append(package)
    printed = " ".join(users)
    for package in without:
        names = re.split(r" OR |/", package["license"])
        if not any(PROOF.get(name.strip(), "\0") in printed for name in names):
            raise SystemExit(f"{package['name']}: the text of {package['license']} is missing")
    font = read(os.path.join(ROOT, "assets", "fonts", "OFL.txt"))

    out = ["# Third-party notices", ""]
    out += ["Shellbeat Desktop contains the software and the font listed here.", ""]
    out += ["Made by tools/third-party-notices.py; do not edit.", "", "## Contents", ""]
    out.append("- Source Sans 3 (font): OFL-1.1")
    for p in packages:
        licence = p["license"] or "see the text below"
        out.append(f"- {p['name']} {p['version']}: {licence}, {p['repository'] or 'https://crates.io/crates/' + p['name']}")
    if without:
        out += ["", "## Packages that carry no licence text", ""]
        out += ["Their licence is the one named here; its text stands below with the packages that carry it.", ""]
        for p in without:
            authors = ", ".join(re.sub(r"\s*<[^>]*>?", "", a) for a in p["authors"])
            out.append(f"- {p['name']} {p['version']}: {p['license']}" + (f", {authors}" if authors else ""))
    out += ["", "## Source Sans 3", "", "```text", font, "```"]
    for text, owners in sorted(users.items(), key=lambda item: item[1][0]["name"].lower()):
        names = ", ".join(dict.fromkeys(f"{p['name']} {p['version']}" for p in owners))
        out += ["", f"## {names}", "", "```text", text, "```"]
    with open(os.path.join(ROOT, "THIRD-PARTY-NOTICES.md"), "w", encoding="utf-8", newline="\n") as file:
        file.write("\n".join(out) + "\n")
    print(f"{len(packages)} packages, {len(users)} licence texts, {len(without)} without a text")


main()
