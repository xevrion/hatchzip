#!/usr/bin/env python3
"""Writes src/main/assets/licenses.txt, the licence texts the About screen shows.

    python3 ci/licenses.py      (from android/app; needs cargo and the crates fetched)

For each crate linked into libhatchzip_android.so (the normal dependencies of
hatchzip-android on Android, as `cargo tree -p hatchzip-android` resolves
them, without proc macros or the workspace's own) it
copies the licence, copying and notice files the crate ships. The Java and
Kotlin libraries are all Apache-2.0, whose text closes the file. LicensesTest
fails when the file's crates differ from RUST_CRATES in ui/Licenses.kt; run
this after updating that list.
"""
import json
import os
import re
import subprocess

HERE = os.path.dirname(os.path.abspath(__file__))
APP = os.path.dirname(HERE)
REPO = os.path.dirname(os.path.dirname(APP))
OUT = os.path.join(APP, "src", "main", "assets", "licenses.txt")
FILES = re.compile(r"(?i)^(licen[cs]e|copying|notice|unlicense)")

# Crates that publish no licence file. Each is used under one of its
# licences, with the text from the crate named here.
FALLBACK = {
    # Same author and repository (dropbox/rust-alloc-no-stdlib) as alloc-no-stdlib.
    "alloc-stdlib": ("alloc-no-stdlib", "LICENSE", "BSD-3-Clause"),
    # MIT OR Apache-2.0; used under Apache-2.0, which needs no copyright line.
    "jni": ("anyhow", "LICENSE-APACHE", "Apache-2.0"),
    # The Rust bindings, MIT OR Apache-2.0, likewise. The UnRAR source they
    # build has its own licence, added from EXTRA below.
    "unrar-ng-sys": ("anyhow", "LICENSE-APACHE", "Apache-2.0"),
}

# Licence files a crate keeps below its root: the UnRAR licence, whose full
# text must go with every copy of UnRAR (LICENSE-UNRAR at the repository's
# root is the same text).
EXTRA = {
    "unrar-ng-sys": ["vendor/unrar/license.txt"],
}


# What libhatchzip_android.so links: hatchzip-android's normal dependencies
# on Android with the features its own build turns on, without proc macros.
# cargo tree resolves features for this package alone, as the app's build
# does; cargo metadata resolves them for the whole workspace, where the
# desktop app's keychain feature brings in crates Android never builds.
TREE = [
    "cargo", "tree", "--locked", "-p", "hatchzip-android", "--target", "aarch64-linux-android",
    "-e", "normal,no-proc-macro", "--features", "rar", "--prefix", "none", "--format", "{p}",
]


def shipped(meta):
    out = subprocess.check_output(TREE, cwd=REPO, text=True)
    # "name vX.Y.Z", then "(path)" for a local crate and "(*)" for a repeat.
    linked = {(f[0], f[1].removeprefix("v")) for f in (line.split() for line in out.splitlines()) if len(f) >= 2}
    pk = meta["packages"]
    crates = [p for p in pk if (p["name"], p["version"]) in linked and not p["name"].startswith("hatchzip-")]
    return sorted(crates, key=lambda p: (p["name"], p["version"])), {p["name"]: p for p in pk}


def texts(dir):
    names = sorted(f for f in os.listdir(dir) if FILES.match(f))
    return [(f, open(os.path.join(dir, f), encoding="utf-8").read().strip()) for f in names]


def main():
    meta = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", "aarch64-linux-android",
         "--features", "hatchzip-android/rar"],
        cwd=REPO,
    ))
    crates, by_name = shipped(meta)
    parts = []
    for p in crates:
        dir = os.path.dirname(p["manifest_path"])
        found = texts(dir)
        head = f"== {p['name']} {p['version']} ({p['license']})"
        if not found:
            src, file, used = FALLBACK[p["name"]]
            text = open(os.path.join(os.path.dirname(by_name[src]["manifest_path"]), file), encoding="utf-8").read().strip()
            found = [(f"{file}, used under {used}", text)]
        for extra in EXTRA.get(p["name"], []):
            found.append((extra, open(os.path.join(dir, extra), encoding="utf-8").read().strip()))
        body = "\n\n".join(f"-- {f}\n\n{t}" for f, t in found)
        parts.append(f"{head}\n\n{body}")
    apache = open(os.path.join(os.path.dirname(by_name["anyhow"]["manifest_path"]), "LICENSE-APACHE"), encoding="utf-8").read().strip()
    parts.append(f"== Android and Kotlin libraries (Apache-2.0)\n\n-- Apache License 2.0\n\n{apache}")
    os.makedirs(os.path.dirname(OUT), exist_ok=True)
    with open(OUT, "w", encoding="utf-8") as f:
        f.write("\n\n".join(parts) + "\n")


if __name__ == "__main__":
    main()
