#!/usr/bin/env python3
"""One-shot rename: Duffle -> Duffle (brand identifiers only; keeps animate-pulse etc.)."""
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent

LITERAL = [
    ("com.duffle", "com.duffle"),
    ("@duffle", "@duffle"),
    ("duffle-platform", "duffle-platform"),
    ("duffle-api", "duffle-api"),
    ("duffle-web", "duffle-web"),
    ("duffle-desktop", "duffle-desktop"),
    ("duffle_", "duffle_"),
    ("duffle.db", "duffle.db"),
    ("duffle.log", "duffle.log"),
    ("duffle.key", "duffle.key"),
    ("duffle main wifi", "duffle main wifi"),
]
REGEX = [
    (re.compile(r"\bPulse\b"), "Duffle"),
    (re.compile(r"\bPULSE\b"), "DUFFLE"),
]

BINARY_EXTS = {
    ".exe", ".dll", ".pdb", ".db", ".sqlite", ".sqlite3", ".ico", ".icns",
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svgz", ".woff", ".woff2",
    ".ttf", ".otf", ".eot", ".zip", ".gz", ".tar", ".7z", ".bin", ".so",
    ".dylib", ".a", ".lib", ".o", ".rlib", ".wasm", ".pdf", ".mp4", ".mp3",
}
SKIP_DIRS = ("src-tauri/target", "node_modules/", ".git/")


def candidate_files():
    for args in (["git", "ls-files", "-z"], ["git", "ls-files", "--others", "--exclude-standard", "-z"]):
        out = subprocess.run(args, cwd=ROOT, capture_output=True, check=True).stdout
        for p in out.decode().split("\0"):
            if not p or p.startswith(".neiman/"):
                continue
            if any(s in p for s in SKIP_DIRS):
                continue
            path = ROOT / p
            if not path.is_file() or path.suffix.lower() in BINARY_EXTS:
                continue
            yield path


def main():
    changed = []
    for f in candidate_files():
        try:
            text = f.read_text(encoding="utf-8")
        except (UnicodeDecodeError, ValueError, OSError):
            continue
        new = text
        for old, rep in LITERAL:
            new = new.replace(old, rep)
        for pat, rep in REGEX:
            new = pat.sub(rep, new)
        if new != text:
            f.write_text(new, encoding="utf-8")
            changed.append(str(f.relative_to(ROOT)))
    print(f"{len(changed)} files updated")
    for c in changed:
        print(" ", c)


if __name__ == "__main__":
    sys.exit(main())
