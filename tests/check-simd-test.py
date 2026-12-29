"""A scalar function containing a vector instruction must fail the link check."""
from pathlib import Path
import subprocess
import sys
import tempfile


def reject(target, instructions, directory):
    obj = Path(directory) / "scalar.o"
    subprocess.run(["clang", "--target=" + target, "-x", "assembler", "-c", "-o", obj, "-"],
                   input=".text\n.globl scalar\nscalar:\n" + instructions, text=True, check=True)
    check = Path(__file__).resolve().parents[1] / "scripts" / "check-simd.py"
    result = subprocess.run([sys.executable, check, obj], capture_output=True, text=True)
    if result.returncode != 22 or result.stdout.count("in scalar:") != len(instructions.splitlines()):
        sys.exit("check-simd missed an instruction on " + target + "\n" + result.stdout + result.stderr)


with tempfile.TemporaryDirectory() as temporary:
    reject("x86_64-none-elf", "vpxor %ymm0,%ymm0,%ymm0\nkmovw %eax,%k1\ntilezero %tmm0\n"
           "ldmxcsr (%rax)\nstmxcsr (%rax)\nvldmxcsr (%rax)\nvstmxcsr (%rax)\n"
           "ldtilecfg (%rax)\nsttilecfg (%rax)\ntilerelease\n", temporary)
    reject("aarch64-none-elf", "movi v0.16b,#0\nmrs x1,fpcr\n", temporary)
