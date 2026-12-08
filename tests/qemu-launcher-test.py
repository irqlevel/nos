#!/usr/bin/env python3
"""Boot the ISO using the machine described by scripts/qemu.sh.

The normal smoke boot has its own QEMU arguments, so it passed while the
documented launcher ran out of memory in the boot-time self-tests. Capture
the actual launcher's arguments in a scratch checkout, then boot that
machine headless, omitting only the GDB stub and host port forwards.

    tests/qemu-launcher-test.py [--keep]

Expects nos.iso to have been built. Exit code 0 means the boot, filesystem
self-test and DHCP all completed. SMOKE_TIMEOUT and SMOKE_QEMU have the same
meaning as in the smoke boot.
"""

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent.parent
MARKERS = (
    "After test",
    "Preempt is now on",
    "MountRootFs: mounted ramfs on / (rw)",
    "fstest: passed",
    "boot: complete",
    "DHCP ip: 10.0.2.15",
)


def launcher_args(tmp):
    # Run the script where it can write only scratch files. A stand-in for
    # QEMU records argv losslessly, including the default memory choice.
    (tmp / "scripts").mkdir()
    shutil.copy2(ROOT / "scripts/qemu.sh", tmp / "scripts/qemu.sh")
    (tmp / "nos.iso").symlink_to(ROOT / "nos.iso")
    recorder = tmp / "qemu-system-x86_64"
    recorder.write_text('#!/bin/bash\nprintf "%s\\0" "$@" > "$LAUNCHER_ARGS"\n')
    recorder.chmod(0o755)
    args_path = tmp / "argv"
    env = dict(os.environ, PATH=str(tmp) + os.pathsep + os.environ["PATH"],
               LAUNCHER_ARGS=str(args_path))
    subprocess.run([str(tmp / "scripts/qemu.sh")], cwd=tmp, env=env,
                   check=True, timeout=10)
    args = [os.fsdecode(arg) for arg in args_path.read_bytes().split(b"\0")[:-1]]
    if not args:
        raise RuntimeError("the launcher did not pass any QEMU arguments")

    # Do not supply memory or other machine options here. Only take away
    # the screen and fixed host ports, which are not needed by the test.
    headless = []
    arg_iter = iter(args)
    for arg in arg_iter:
        if arg == "-s":
            continue
        if arg == "-netdev":
            opts = next(arg_iter, "")
            headless += [arg, ",".join(opt for opt in opts.split(",")
                                       if not opt.startswith("hostfwd="))]
        else:
            headless.append(arg)
    return headless + ["-display", "none"]


def boot(tmp, qemu, timeout):
    args = launcher_args(tmp)
    serial = tmp / "nos.log"
    with (tmp / "qemu.log").open("wb") as output:
        vm = subprocess.Popen([qemu, *args], cwd=tmp, stdin=subprocess.DEVNULL,
                              stdout=output, stderr=subprocess.STDOUT)
        try:
            deadline = time.monotonic() + timeout
            missing = list(MARKERS)
            while time.monotonic() < deadline:
                if vm.poll() is not None:
                    raise RuntimeError(f"QEMU exited prematurely ({vm.returncode})")
                log = serial.read_text(errors="replace") if serial.exists() else ""
                if "PANIC:" in log or "fstest: FAILED" in log:
                    raise RuntimeError("kernel panic or self-test failure")
                missing = [marker for marker in MARKERS if marker not in log]
                if not missing:
                    print("qemu-launcher-test: PASSED")
                    return
                time.sleep(0.25)
            raise RuntimeError(f"timeout waiting for {', '.join(missing)}")
        finally:
            if vm.poll() is None:
                vm.terminate()
                try:
                    vm.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    vm.kill()
                    vm.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--keep", action="store_true", help="keep the scratch directory")
    args = parser.parse_args()
    tmp = Path(tempfile.mkdtemp(prefix="nos-qemu-launcher-"))
    try:
        if not (ROOT / "nos.iso").is_file():
            raise RuntimeError("nos.iso not found; build it first")
        qemu = shutil.which(os.environ.get("SMOKE_QEMU", "qemu-system-x86_64"))
        if not qemu:
            raise RuntimeError("qemu-system-x86_64 not found")
        boot(tmp, os.path.abspath(qemu), int(os.environ.get("SMOKE_TIMEOUT", "300")))
        return 0
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
        print(f"qemu-launcher-test: FAIL: {error}", file=sys.stderr)
        for name in ("qemu.log", "nos.log"):
            log = tmp / name
            if log.exists():
                print(f"--- last lines of {name} ---", file=sys.stderr)
                print("\n".join(log.read_text(errors="replace").splitlines()[-30:]),
                      file=sys.stderr)
        return 1
    finally:
        if args.keep:
            print(f"kept {tmp}")
        else:
            shutil.rmtree(tmp)


if __name__ == "__main__":
    sys.exit(main())
