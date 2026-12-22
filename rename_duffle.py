#!/usr/bin/env python3
"""One-shot rename: duffle -> duffle across the repo (text files only)."""
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent

# Ordered: most specific first
REPLACEMENTS = [
    ("Duffle", "Duffle"),
    ("DUFFLE", "DUFFLE"),
    ("duffle", "duffle"),
    ("Duffle", "Duffle"),
    ("duffle", "duffle"),
    ("Duffle IT Operations", "Duffle IT Operations"),
    ("DUFFLE IT OPERATIONS", "DUFFLE IT OPERATIONS"),
    ("Duffle", "Duffle"),
    ("DUFFLE", "DUFFLE"),
    ("duffle", "duffle"),
]

BINARY_EXTS = {
    ".exe", ".dll", ".pdb", ".db", ".sqlite", ".sqlite3", ".ico", ".icns",
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svgz", ".woff", ".woff2",
    ".ttf", ".otf", ".eot", ".zip", ".gz", ".tar", ".7z", ".bin", ".so",
    ".dylib", ".a", ".lib", ".o", ".rlib", ".wasm", ".pdf", ".mp4", ".mp3",
}
SKIP_DIRS = ("src-tauri/target", "node_modules/", ".git/")


def tracked_files():
    out = subprocess.run(
        ["git", "ls-files", "-z"], cwd=ROOT, capture_output=True, check=True
    ).stdout
    for p in out.decode().split("\0"):
        if not p:
            continue
        if any(s in p for s in SKIP_DIRS):
            continue
        yield ROOT / p


def untracked_files():
    out = subprocess.run(
        ["git", "ls-files", "--others", "--exclude-standard", "-z"],
        cwd=ROOT, capture_output=True, check=True,
    ).stdout
    for p in out.decode().split("\0"):
        if not p:
            continue
        if p.startswith(".neiman/"):
            continue
        path = ROOT / p
        if path.suffix.lower() in BINARY_EXTS:
            continue
        if not path.is_file():
            continue
        try:
            path.read_text(encoding="utf-8")
        except (UnicodeDecodeError, ValueError):
            continue
        yield path


def main():
    changed = []
    for f in list(tracked_files()) + list(untracked_files()):
        if f.suffix.lower() in BINARY_EXTS:
            continue
        try:
            text = f.read_text(encoding="utf-8")
        except (UnicodeDecodeError, ValueError, OSError):
            continue
        new = text
        for old, rep in REPLACEMENTS:
            new = new.replace(old, rep)
        if new != text:
            f.write_text(new, encoding="utf-8")
            changed.append(str(f.relative_to(ROOT)))
    print(f"{len(changed)} files updated")
    for c in changed:
        print(" ", c)


if __name__ == "__main__":
    sys.exit(main())
