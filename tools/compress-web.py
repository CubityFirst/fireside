#!/usr/bin/env python3
"""Puts Brotli copies of a browser build's files next to them, for the server to send as they are.

    tools/compress-web.py DIR        # tools/build-web.sh runs this on what it built

A copy is called `<file>.<hash of the file>.<hash of the copy>.br`, each hash being the first 16 hex
digits of a SHA-256. The server only sends a copy whose hashes both fit, so one left over from
another build, or only half written, is never used (see crates/fireside-server/src/web/site.rs).

Needs the `brotli` command. Takes a minute or two: the app is big and this is Brotli's slowest level.
"""

import hashlib
import os
import pathlib
import re
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor

COPY = re.compile(r"\.[0-9a-f]{16}\.[0-9a-f]{16}\.br$")
# Smaller files fit in the first packets either way.
MIN_BYTES = 1024


def digest(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()[:16]


def compress(path: pathlib.Path) -> pathlib.Path | None:
    """Writes the copy of `path`, unless it would hardly be smaller."""
    raw = path.read_bytes()
    if len(raw) < MIN_BYTES:
        return None
    # From stdin, so that it's a copy of the bytes that were hashed.
    packed = subprocess.run(["brotli", "-q", "11", "-c"], input=raw, stdout=subprocess.PIPE, check=True).stdout
    if len(packed) > len(raw) * 0.95:
        return None
    copy = path.with_name(f"{path.name}.{digest(raw)}.{digest(packed)}.br")
    partial = path.with_name(f".{copy.name}.partial")
    partial.write_bytes(packed)
    os.replace(partial, copy)
    return copy


def main() -> None:
    root = pathlib.Path(sys.argv[1])
    files = [p for p in root.rglob("*") if p.is_file() and not any(s.startswith(".") for s in p.relative_to(root).parts)]
    old = {p for p in files if COPY.search(p.name)}
    # The biggest first: it takes longer than all the others together.
    todo = sorted((p for p in files if p not in old), key=lambda p: p.stat().st_size, reverse=True)
    with ThreadPoolExecutor(min(4, os.cpu_count() or 1)) as pool:
        made = {copy for copy in pool.map(compress, todo) if copy}

    # Copies of files that changed or went, and the folders that only held those.
    for copy in old - made:
        copy.unlink()
        folder = copy.parent
        while folder != root and not any(folder.iterdir()):
            folder.rmdir()
            folder = folder.parent
    print(f"Compressed {len(made)} files to {sum(p.stat().st_size for p in made):,} bytes")


if __name__ == "__main__":
    main()
