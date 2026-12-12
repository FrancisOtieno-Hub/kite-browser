#!/usr/bin/env python3
"""Keeps Kite's version number in one place for the release workflow.

Kite's version is written in these places, which must always agree:
  package.json, src-tauri/tauri.conf.json, src-tauri/Cargo.toml, src-tauri/Cargo.lock
package-lock.json (twice) is kept in step by "set" but is not part of the agreement check: nothing reads its version,
and npm does not always update it.

Usage (run from anywhere; paths are relative to the repository root):
  python3 scripts/set-version.py show            print the current version (fails if the files disagree)
  python3 scripts/set-version.py check [X.Y.Z]   fail if the files disagree, or do not equal X.Y.Z when it is given
  python3 scripts/set-version.py set X.Y.Z       write X.Y.Z everywhere, then check it
"""
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent

# (file, pattern with the version as group 2, how many times it must match, whether "check" compares it)
PLACES = [
    ("package.json", r'(^\s*"version":\s*")([^"]+)(")', 1, True),
    ("package-lock.json", r'("name":\s*"kite-browser",\s*"version":\s*")([^"]+)(")', 2, False),
    ("src-tauri/tauri.conf.json", r'(^\s*"version":\s*")([^"]+)(")', 1, True),
    ("src-tauri/Cargo.toml", r'(^version\s*=\s*")([^"]+)(")', 1, True),
    ("src-tauri/Cargo.lock", r'(name = "kite-browser"\r?\nversion = ")([^"]+)(")', 1, True),
]
VERSION = re.compile(r"^\d+\.\d+\.\d+$")


def read(name):
    return (ROOT / name).read_text(encoding="utf-8")


def found_versions():
    """Every version found in every place, as (file, version) pairs. Fails if a place is missing or odd."""
    found = []
    for name, pattern, count, compared in PLACES:
        if not compared:
            continue
        matches = re.findall(pattern, read(name), flags=re.MULTILINE)
        if len(matches) < count:
            sys.exit(f"error: expected {count} version(s) in {name} but found {len(matches)}")
        # package.json and tauri.conf.json can contain other "version" keys further down; only the first one is the app's.
        for m in matches[:count]:
            found.append((name, m[1]))
    return found


def current():
    found = found_versions()
    distinct = sorted({v for _, v in found})
    if len(distinct) != 1:
        lines = "\n".join(f"  {n}: {v}" for n, v in found)
        sys.exit(f"error: the version numbers disagree:\n{lines}")
    return distinct[0]


def set_version(new):
    for name, pattern, count, _ in PLACES:
        text = read(name)
        done = 0

        def swap(m):
            nonlocal done
            if done >= count:
                return m.group(0)
            done += 1
            return m.group(1) + new + m.group(3)

        text = re.sub(pattern, swap, text, flags=re.MULTILINE)
        if done != count:
            sys.exit(f"error: could not change the version in {name}")
        (ROOT / name).write_text(text, encoding="utf-8", newline="")
    got = current()
    if got != new:
        sys.exit(f"error: wrote {new} but the files now say {got}")


def main(argv):
    cmd = argv[1] if len(argv) > 1 else ""
    if cmd == "show":
        print(current())
    elif cmd == "check":
        got = current()
        if len(argv) > 2 and got != argv[2]:
            sys.exit(f"error: the files say {got} but {argv[2]} was expected")
        print(f"ok: {got}")
    elif cmd == "set" and len(argv) == 3:
        if not VERSION.match(argv[2]):
            sys.exit(f"error: '{argv[2]}' is not a version like 0.1.4 (three numbers, no v)")
        set_version(argv[2])
        print(f"ok: {argv[2]}")
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv)
