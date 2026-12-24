#!/usr/bin/env python3
"""Runs cargo when the computer has room for it, reusing dependencies other checkouts have built.

    python tools/cargo-lane.py test -p fireside-server     # anything you'd give cargo

For when several checkouts of this repository build at once. Each build on its own uses every core
and several GB of memory, so a few together make each other slower than taking turns would, and can
run the computer out of memory. This:

- Takes turns: only so many builds run at once, across all checkouts. The rest wait, and say what
  they wait for. A build that's stopped or crashes gives up its place.
- Waits for memory before starting. After ten minutes it goes ahead with fewer jobs.
- Shares the cores out between the places, unless CARGO_BUILD_JOBS is set.
- Uses sccache when it's installed, so a dependency built in one checkout isn't built again in the
  next. That needs incremental builds off, which also keeps `target` much smaller. Unlike a shared
  target folder, it can't mix up two checkouts' code.

Commands that hardly compute anything (fmt, metadata, tree...) go straight through. The exit code is
cargo's own. Settings, as environment variables:

    FIRESIDE_LANE_SLOTS    builds at once (default: one per 8 threads)
    FIRESIDE_LANE_MEMORY   GB that must be free to start (default 10; 0 doesn't check)
"""

import ctypes
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import time

LIGHT = {"add", "fetch", "fmt", "generate-lockfile", "help", "locate-project", "metadata", "pkgid", "remove", "search"}
LIGHT |= {"tree", "update", "version"}
MEMORY_WAIT = 600


def say(text: str) -> None:
    print(f"cargo-lane: {text}", file=sys.stderr, flush=True)


def free_gb() -> float | None:
    """Memory programs can still ask for. On Windows that includes the page file, and running out of it
    is what makes rustc fail."""
    if sys.platform == "win32":

        class Status(ctypes.Structure):
            _fields_ = [("length", ctypes.c_ulong), ("load", ctypes.c_ulong)] + [
                (name, ctypes.c_ulonglong)
                for name in ("total", "available", "total_commit", "free_commit", "total_virtual", "free_virtual", "extended")
            ]

        status = Status(length=ctypes.sizeof(Status))
        if not ctypes.windll.kernel32.GlobalMemoryStatusEx(ctypes.byref(status)):
            return None
        return status.free_commit / 2**30
    try:
        for line in pathlib.Path("/proc/meminfo").read_text().splitlines():
            if line.startswith("MemAvailable:"):
                return int(line.split()[1]) / 2**20
    except OSError:
        pass
    return None


def try_lock(path: pathlib.Path):
    """Takes the lock on `path`, which the system lets go of when this process ends, however it ends."""
    file = open(path, "a+b")
    try:
        if sys.platform == "win32":
            import msvcrt

            # Far past the note about who has it, since a locked range can't be read by others.
            file.seek(1 << 20)
            msvcrt.locking(file.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            import fcntl

            fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        file.close()
        return None
    return file


def take_slot(folder: pathlib.Path, slots: int, what: str):
    said = False
    while True:
        for n in range(slots):
            if file := try_lock(folder / f"slot-{n}"):
                file.truncate(0)
                file.write(what.encode())
                file.flush()
                return file
        if not said:
            notes = [(folder / f"slot-{n}").read_bytes().decode(errors="replace") for n in range(slots)]
            say("waiting for a place. Building now:" + "".join(f"\n  {note}" for note in notes if note))
            said = True
        time.sleep(1)


def wait_for_memory(need: float) -> bool:
    """Whether there was enough in time."""
    began = said = None
    while (free := free_gb()) is not None and free < need:
        began = began or time.monotonic()
        if time.monotonic() - began > MEMORY_WAIT:
            say(f"still only {free:.0f} GB of memory free, so this goes ahead with fewer jobs")
            return False
        if not said:
            say(f"waiting for memory: {free:.0f} GB free, {need:g} GB needed")
            said = True
        time.sleep(3)
    return True


def main() -> int:
    args = sys.argv[1:]
    if not args or args[0] in ("-h", "--help"):
        print(__doc__)
        return 0
    command = next((a for a in args if not a.startswith(("-", "+"))), None)
    if command is None or command in LIGHT:
        return subprocess.call(["cargo", *args])

    threads = os.cpu_count() or 1
    slots = max(1, int(os.environ.get("FIRESIDE_LANE_SLOTS") or threads // 8))
    need = float(os.environ.get("FIRESIDE_LANE_MEMORY") or 10)
    env = dict(os.environ)
    env.setdefault("CARGO_INCREMENTAL", "0")
    if env["CARGO_INCREMENTAL"] == "0" and "RUSTC_WRAPPER" not in env and (sccache := shutil.which("sccache")):
        env["RUSTC_WRAPPER"] = sccache

    folder = pathlib.Path(tempfile.gettempdir()) / "fireside-cargo-lane"
    folder.mkdir(exist_ok=True)
    # Held until this process ends.
    slot = take_slot(folder, slots, f"{os.getcwd()}: cargo {' '.join(args)}"[:500])
    jobs = max(1, threads // slots)
    if not wait_for_memory(need):
        jobs = max(1, jobs // 4)
        env["CARGO_BUILD_JOBS"] = str(min(jobs, int(env.get("CARGO_BUILD_JOBS") or jobs)))
    env.setdefault("CARGO_BUILD_JOBS", str(jobs))
    try:
        return subprocess.call(["cargo", *args], env=env)
    except KeyboardInterrupt:
        return 130
    finally:
        slot.close()


if __name__ == "__main__":
    sys.exit(main())
