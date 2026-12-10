#!/usr/bin/env python3
"""Which workspace crates a batch needs to test, for the lander (SOMMELIER_AFFECTED_ONLY=1).

Usage: affected-crates.py CHANGED_FILES PASS_CACHE GPU_CRATES EXTRA FINGERPRINT_OUT
  CHANGED_FILES   file with one changed path per line (relative to the repository root)
  PASS_CACHE      file with lines "<crate> <fingerprint>" of crates that passed before
  GPU_CRATES      space separated crates that run under the run lock
  EXTRA           space separated "crate=path" words: files outside a crate's folder that it
                  reads (a path of "." means the whole repository)
  FINGERPRINT_OUT written with "<crate> <fingerprint>" for every crate this batch tests

Runs in the worktree at the batch tip. Prints three lines: "test: ...", "gpu: ..." and
"cached: ...". A crate is affected when a changed file lies in its folder or in one of its EXTRA
paths, or when it depends (normal, dev or build) on an affected crate. Changes to the workspace's
own build inputs (root Cargo.toml, Cargo.lock, toolchain, .cargo/, lint configs) affect every crate,
and so does any other file outside every crate folder, unless SOMMELIER_UNREAD_PATHS says no crate
reads it (space separated words: "dir/" for a folder, "*.ext" for a file type).
A crate is left out when its fingerprint is in PASS_CACHE: the fingerprint covers the git trees of
its folder, its EXTRA paths and every workspace crate it depends on, the global build inputs, the
compiler version and the OS build (which carries the GPU driver), so the same code with the same
compiler on the same system has passed before.
Exit 2 on any problem; the lander then tests the whole workspace as before.
"""

import hashlib
import json
import os
import subprocess
import sys

GLOBAL = ("Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml", ".cargo/",
          "clippy.toml", ".clippy.toml", "rustfmt.toml", ".rustfmt.toml")


def run(*cmd):
    return subprocess.run(cmd, check=True, capture_output=True, text=True).stdout


def tree(path):
    """Git object id of a path at HEAD, or "-" when it does not exist."""
    r = subprocess.run(["git", "rev-parse", "HEAD:" + path if path != "." else "HEAD^{tree}"],
                       capture_output=True, text=True)
    return r.stdout.strip() if r.returncode == 0 else "-"


def system():
    """The OS and its build: a macOS update brings a new GPU driver."""
    try:
        return run("sw_vers")
    except (OSError, subprocess.CalledProcessError):
        return " ".join(os.uname())


def unread(path, word):
    if word.startswith("*."):
        return path.endswith(word[1:])
    return under(path, word)


def under(path, folder):
    return folder in ("", ".") or path == folder or path.startswith(folder.rstrip("/") + "/")


def main(changed_file, cache_file, gpu_words, extra_words, fp_out):
    root = run("git", "rev-parse", "--show-toplevel").strip()
    meta = json.loads(run("cargo", "metadata", "--format-version", "1", "--no-deps", "--locked"))
    members = set(meta["workspace_members"])
    pkgs = {}
    for p in meta["packages"]:
        if p["id"] in members:
            d = os.path.relpath(os.path.dirname(p["manifest_path"]), root)
            pkgs[p["name"]] = {"dir": d, "deps": set(), "manifest": p["manifest_path"]}
    by_manifest = {os.path.dirname(v["manifest"]): k for k, v in pkgs.items()}
    for p in meta["packages"]:
        if p["name"] in pkgs:
            for dep in p["dependencies"]:
                if dep.get("path") and dep["path"] in by_manifest:
                    pkgs[p["name"]]["deps"].add(by_manifest[dep["path"]])

    extra = {}
    for w in extra_words.split():
        name, _, path = w.partition("=")
        if name in pkgs and path:
            extra.setdefault(name, []).append(path)

    unread_words = os.environ.get("SOMMELIER_UNREAD_PATHS", "").split()
    changed = [l.strip() for l in open(changed_file) if l.strip()]
    direct = set()
    every = False
    for f in changed:
        owners = [n for n, v in pkgs.items() if under(f, v["dir"])]
        if owners:
            # The deepest folder owns the file (a crate may sit inside another crate's folder).
            direct.add(max(owners, key=lambda n: len(pkgs[n]["dir"])))
        hit = False
        for n, paths in extra.items():
            if any(under(f, p) for p in paths):
                direct.add(n)
                # "." (the whole repository) says nothing about who else reads the file.
                hit = hit or any(p not in ("", ".") and under(f, p) for p in paths)
        if owners:
            continue
        if f in GLOBAL or any(f.startswith(g) for g in GLOBAL if g.endswith("/")):
            every = True
        elif not hit and not any(unread(f, w) for w in unread_words):
            every = True

    affected = set(pkgs) if every else set(direct)
    grew = True
    while grew:
        grew = False
        for n, v in pkgs.items():
            if n not in affected and v["deps"] & affected:
                affected.add(n)
                grew = True

    def closure(n, seen=None):
        seen = set() if seen is None else seen
        for d in pkgs[n]["deps"]:
            if d not in seen:
                seen.add(d)
                closure(d, seen)
        return seen

    rustc = run("rustc", "-vV") + system()
    glob = "".join(f"{g}={tree(g.rstrip('/'))};" for g in GLOBAL)

    def fingerprint(n):
        parts = [rustc, glob]
        for c in sorted({n} | closure(n)):
            parts.append(f"{c}={tree(pkgs[c]['dir'])}")
            parts.extend(f"{c}+{p}={tree(p)}" for p in extra.get(c, []))
        return hashlib.sha256("\n".join(parts).encode()).hexdigest()[:32]

    passed = set()
    if os.path.exists(cache_file):
        passed = {tuple(l.split()[:2]) for l in open(cache_file) if len(l.split()) >= 2}

    gpu = set(gpu_words.split())
    test, gpu_test, cached = [], [], []
    with open(fp_out, "w") as out:
        for n in sorted(affected):
            fp = fingerprint(n)
            if (n, fp) in passed:
                cached.append(n)
                continue
            (gpu_test if n in gpu else test).append(n)
            out.write(f"{n} {fp}\n")
    print("test:", " ".join(test))
    print("gpu:", " ".join(gpu_test))
    print("cached:", " ".join(cached))


if __name__ == "__main__":
    if len(sys.argv) != 6:
        sys.exit(__doc__)
    try:
        main(*sys.argv[1:])
    except Exception as e:  # noqa: BLE001 - any problem means: test everything
        print(f"affected-crates: {e}", file=sys.stderr)
        sys.exit(2)
