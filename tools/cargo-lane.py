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

- Keeps the whole output in a file when it goes to a pipe or a file, and ends by saying where and how
  cargo exited. So `... | tail -20` loses nothing: what it left out can be read without building again.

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
import threading
import time

LIGHT = {"add", "fetch", "fmt", "generate-lockfile", "help", "locate-project", "metadata", "pkgid", "remove", "search"}
LIGHT |= {"tree", "update", "version"}
MEMORY_WAIT = 600
# How long the output of finished builds is kept.
LOG_DAYS = 2


def mute(stream) -> None:
    """For when whoever read it has gone (`| head`): what's written from now on goes nowhere."""
    os.dup2(os.open(os.devnull, os.O_WRONLY), stream.fileno())


def say(text: str) -> None:
    try:
        print(f"cargo-lane: {text}", file=sys.stderr, flush=True)
    except OSError:
        mute(sys.stderr)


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


def run(args: list[str], env: dict[str, str], log: pathlib.Path) -> int:
    """Runs cargo. Unless someone's watching in a terminal, also writes what it prints to `log`."""
    if sys.stdout.isatty() and sys.stderr.isatty():
        return subprocess.call(["cargo", *args], env=env)
    with open(log, "wb") as file:
        file.write(f"cargo {' '.join(args)}\n".encode())
        lock = threading.Lock()
        cargo = subprocess.Popen(["cargo", *args], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)

        def copy(source, target) -> None:
            for line in source:
                with lock:
                    file.write(line)
                    try:
                        target.write(line)
                        target.flush()
                    except OSError:
                        mute(target)  # The file still gets everything.

        threads = [
            threading.Thread(target=copy, args=pair, daemon=True)
            for pair in ((cargo.stdout, sys.stdout.buffer), (cargo.stderr, sys.stderr.buffer))
        ]
        for thread in threads:
            thread.start()
        code = cargo.wait()
        # Not for ever: a server that sccache started along the way can keep the pipes open after cargo.
        until = time.monotonic() + 5
        for thread in threads:
            thread.join(timeout=max(0, until - time.monotonic()))
    say(f"cargo exited with {code}. Everything it printed is in {log.as_posix()}")
    return code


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
    for old in folder.glob("*.log"):
        try:
            if time.time() - old.stat().st_mtime > LOG_DAYS * 86400:
                old.unlink()
        except OSError:
            pass  # Still being written, or another build got to it first.
    try:
        return run(args, env, folder / f"{command}-{os.getpid()}.log")
    except KeyboardInterrupt:
        return 130
    finally:
        slot.close()


if __name__ == "__main__":
    sys.exit(main())
