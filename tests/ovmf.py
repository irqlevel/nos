"""Matching OVMF code and variable templates for x86-64 QEMU tests."""

import os
import shutil


def ovmf():
    """UEFI for QEMU's two flash chips -- its code, and the variables a copy
    of which each boot takes -- as this host has it: QEMU's own (Homebrew's
    among them), or a distribution's ovmf package. None where there is none."""
    qemu = shutil.which("qemu-system-x86_64")
    if not qemu:
        return None
    share = os.path.join(os.path.dirname(os.path.dirname(os.path.realpath(qemu))), "share", "qemu")
    for code, variables in ((os.path.join(share, "edk2-x86_64-code.fd"), os.path.join(share, "edk2-i386-vars.fd")),
                            ("/usr/share/OVMF/OVMF_CODE_4M.fd", "/usr/share/OVMF/OVMF_VARS_4M.fd"),
                            ("/usr/share/OVMF/OVMF_CODE.fd", "/usr/share/OVMF/OVMF_VARS.fd"),
                            ("/usr/share/qemu/edk2-x86_64-code.fd", "/usr/share/qemu/edk2-i386-vars.fd"),
                            ("/usr/share/edk2/ovmf/OVMF_CODE.fd", "/usr/share/edk2/ovmf/OVMF_VARS.fd")):
        if os.path.exists(code) and os.path.exists(variables):
            return code, variables
    return None
