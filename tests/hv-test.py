#!/usr/bin/env python3
"""hv test: the hypervisor module, loaded into a running kernel, turning the
CPU's virtualization extension on and -- above all -- off again, and running
its built-in guests under it.

The extension is the one piece of state a loadable module takes that does not
belong to the module: `EFER.SVME` and `MSR_VM_HSAVE_PA` on AMD, `CR4.VMXE`
and VMX root operation on Intel, are the CPU's, and they outlive an `rmmod`
that forgets them. What is left behind then is worse than a leak: the page
the CPU was told to save host state into has been freed and handed to
somebody else, and the code that would have turned it off has been unmapped.
Nothing in the kernel would say so, and the machine would go on looking
healthy until the next load.

So every check here that matters asks the *hardware*, not the module's own
bookkeeping: `hv` reports the mask it gets by sending each CPU an IPI that
reads the register. The load-unload-load round is the test -- if the first
unload left anything on, the second load says so, and it is a failure here.

What is checked, on x86-64 (the architecture where there is an extension at
all -- `-cpu max` gives QEMU's TCG an AMD-V with nested paging, and under
KVM it is whatever the host CPU has):

  - the module loads on a machine with an extension, and says which
  - `hv info` reports nested paging, which is what a guest cannot do without
  - it is off for every CPU to begin with, and a guest is not run on a CPU
    it is off for
  - `hv on <cpu>` turns it on for that CPU and no other: a guest bound to it
    runs, a guest bound to another is not run; `hv off` undoes it
  - `hv on` turns it on for every running CPU
  - every built-in guest does what it was told on the first CPU and on the
    last: port I/O and CPUID answered by the host, long mode with memory
    above 4 GiB and every register across a hypercall, a write past its
    memory stopped at the nested table, a triple fault that stops only the
    guest, a VMCB that breaks a rule refused with the rule named, a
    `cli; jmp $` the host's interrupts get through and the host stops,
    three VMs on one CPU that each read their own page through the TLB --
    two taking turns, and a third given an ASID one of them had, after the
    flush that ended their generation (meaningful on a CPU that keeps
    translations; TCG flushes on every entry) -- and a guest of two CPUs,
    each on a host CPU of its own, the first starting the second with INIT
    and a start-up IPI into real mode, the second reaching long mode and
    sending the first an IPI, and the first's APIC timer interrupting it;
    and a guest of two CPUs taking turns on the one host CPU by IPI, each
    finding its YMM registers, MXCSR and x87 control word as it left them
    at every turn, and YMM0-15 zero as it starts, its XSETBVs held to what
    a CPU takes. Under TCG the guests of two CPUs need QEMU 9.2 or later,
    which puts a real-mode guest through the nested page table; the test
    refuses an older one
  - a second `insmod`, a CPU that does not exist, a word that is not a
    subcommand and a guest that does not exist are each refused
  - `rmmod` with the extension on for every CPU turns it off for every CPU
  - loading it again finds nothing left on -- the check the rest is for --
    and keeps the VMs' folders in /vms, given no `vms=`
  - `insmod` given a parameter hv has not got, a `vms=` that is no absolute
    path or a `stop_secs=` past 600, refuses the load and says why; given
    `vms=<folder>`, `hv` and `hv vms` say that folder, and given
    `stop_secs=N`, `hv` says an unload gives the guests N s to turn
    themselves off -- 120 when insmod said nothing of it
  - `hv convert` makes qcow2 images qemu-img made of a disk made here --
    compressed, and version 2 -- the disk they were made of, as its SHA-256
    has it; refuses to write over a disk, an image cut short (leaving
    nothing behind) and a disk that is raw already (on arm64 too)
  - the hypervisor's tracepoints (`trace on hv`): every exit of the `exits`
    guest recorded -- its 21 port accesses, its CPUID and its HLT, each with
    what it was about, and nothing but the host's own interrupts besides --
    one task's, with its times; the `smp` guest's INIT and start-up IPIs and
    its second CPU's IPI, each written to the ICR and each ringing the CPU
    it is for, its timer's interrupt asked for once and both interrupts
    injected once (where the host injects them), every halt ended by a
    wake; a guest disk's (`trace on blk disk fs`): hvboot's reads of a disk
    it is given, each taken off the ring, picked up by the disk's task,
    served by the image then and there, done and given back, in order, slot
    by slot, and a file written, its ext4 transactions committed; and with
    the events off, nothing recorded
  - CloudHv started as a firmware VM reaches its Boot Manager and UEFI Shell,
    takes Down and Enter, executes a command through `hv exec`, and is saved
    and restored to another working Shell
  - nothing warned, and nothing panicked

and on arm64, where a hypervisor needs EL2 and this kernel dropped to EL1 in
its first hundred instructions:

  - given a parameter, the module refuses the load -- it takes none here
  - the module loads, says so, and refuses to run anything
  - `hv info` reports the exception level and what stage-2 would offer
  - `hv on` and `hv run` are refused rather than attempted
  - `hv convert`, which needs no guest, does what it does on x86-64
  - it unloads

    tests/hv-test.py [--arch x86_64|aarch64] [--tcg] [--keep]

Exit code 0 = every check passed.
"""

import argparse
import hashlib
import importlib.util
import json
import os
import platform
import random
import re
import shutil
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)

spec = importlib.util.spec_from_file_location("pt", os.path.join(HERE, "parttest.py"))
pt = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pt)

SHELL_PORT = pt.SHELL_PORT
CPUS = 4
ALL_CPUS = "0-%d" % (CPUS - 1)
ALL_MASK = "0x%x" % ((1 << CPUS) - 1)

# What `hv convert` is asked, with hv loaded -- on x86-64 from the boot
# script, on arm64 one at a time -- and what each must answer: images
# qemu-img made of a disk made here (convert_images), converted on nos's own
# root, ext4 as new installs get, and held to the disk by its SHA-256; a
# second conversion over the first refused; an image cut short refused and
# nothing left of it; a disk that is raw already refused, saying so; and the
# usage.
CONVERT = [
    "hv convert /img.qcow2 /img.raw",
    "sha256 /img.raw",
    "hv convert /img.qcow2 /img.raw",
    "hv convert /v2.qcow2 /v2.raw",
    "sha256 /v2.raw",
    "hv convert /cut.qcow2 /cut.raw",
    "ls /",
    "hv convert /disk.raw /disk2.raw",
    "hv convert",
]
# The disk the images are of: not a whole number of clusters, its last
# sector written.
CONVERT_SIZE = 6 * 1024 * 1024 + 3 * 512


def create_script(port):
    """What `hv create <name> <url>` is asked, from the test's web server --
    which QEMU's user network puts at 10.0.2.2 for nos -- and what each must
    answer (create_checks): a qcow2 image downloaded, made a disk and grown
    to size=, given the seed and a vm.toml -- at a port of the switch of its
    own, the first VM made, the VMs' folder not there yet; the same name
    again refused; a raw image taken as it is; a URL with nothing at it, a
    file that is no image and a size= under the image's refused, each
    leaving nothing; and an image of NBS's made, and a VM of one, on a host
    with no NBS: refused, leaving nothing (N10d3). A small raw image made a
    Windows VM gets CloudHv with Hyper-V, Windows' defaults and no seed.
    Finally local qcow2 and raw images in /images make disks held by SHA-256,
    without a download and with both sources left byte for byte."""
    url = "http://10.0.2.2:%d/" % port
    return [
        "hv create c1 %simg.qcow2 size=16M mem=512 password=nos port=3" % url,
        "ls /vms/c1",
        "sha256 /vms/c1/disk.raw",
        "cat /vms/c1/vm.toml",
        "hv create c1 %simg.qcow2" % url,
        "hv create c2 %sraw.img" % url,
        "sha256 /vms/c2/disk.raw",
        "hv create c3 %smissing.qcow2" % url,
        "hv create c4 %snotes.txt" % url,
        "hv create c5 %simg.qcow2 size=1M" % url,
        "ls /vms",
        "hv vms",
        "hv image i1 %simg.qcow2" % url,
        "hv create c7 image=nbs:i1",
        "ls /vms",
    ] + CLONE + [
        "hv create fwcloud %sraw.img windows" % url,
        "cat /vms/fwcloud/vm.toml",
        "ls /vms/fwcloud",
        "hv delete fwcloud",
        "hv create localq /images/local.qcow2 size=16M",
        "sha256 /vms/localq/disk.raw",
        "sha256 /images/local.qcow2",
        "hv create localr /images/raw.img",
        "sha256 /vms/localr/disk.raw",
        "sha256 /images/raw.img",
        "hv delete localq",
        "hv delete localr",
    ]


# What is done to the VMs made, once they are there, and what each must
# answer (clone_checks): c1 cloned to c6 -- its disk copied with its holes
# left out and held to c1's by its SHA-256, its seed made anew, its vm.toml
# c1's with a UUID of its own -- and the name taken refused; a forward added
# through the vm provider and kept in c6's vm.toml, the file as it was kept
# beside it, and taken out again; c6 made protected through the provider,
# a delete refused for it and then forced; the provider's list; and c2
# deleted keeping its disks, which stay, its folder no VM's.
CLONE = [
    "hv clone c1 c6",
    "ls /vms/c6",
    "sha256 /vms/c6/disk.raw",
    "cat /vms/c6/vm.toml",
    "hv clone c1 c6",
    'mgmt call vm forward_add {"name":"c6","port":8022,"guest_port":22}',
    "cat /vms/c6/vm.toml",
    "ls /vms/c6",
    'mgmt call vm forward_del {"name":"c6","port":8022}',
    'mgmt call vm config_set {"name":"c6","text":"kernel = \\"/lib/hvboot\\"\\nnet = true\\nprotected = true\\n"}',
    "hv delete c6",
    'mgmt call vm get {"name":"c6"}',
    "hv delete c6 force",
    "mgmt call vm list",
    "hv delete c2 keep-disks",
    "ls /vms/c2",
    "hv vms",
    # The hypervisor's file log, what is queued written first: every make,
    # clone and delete above, and every refusal of one (docs/logs.md)
    "logs sync",
    "cat /logs/hv.log",
    "hv clone c1 cb bulk bulk",
    "hv clone c1 cb bulk port=2",
    "sha256 /vms/cb/disk.raw",
    "hv clone c1 cb bulk",
    "sha256 /vms/cb/disk.raw",
    "hv delete cb",
    "hv clone c1 cb also=cc",
    "hv clone c1 cb bulk also=c1",
    "hv clone c1 cb bulk also=cc also=cd also=ce also=cf",
    "hv clone c1 cb bulk also=cc port=2",
    "sha256 /vms/cb/disk.raw",
    "sha256 /vms/cc/disk.raw",
    "cat /vms/cb/vm.toml",
    "cat /vms/cc/vm.toml",
    "hv delete cb",
    "hv delete cc",
    "imgstat",
]


# The size hv create grows the disk to, and a raw image's.
CREATE_SIZE = 16 * 1024 * 1024
RAW_SIZE = 2 * 1024 * 1024
# The key nos's sshd lets in, which hv create gives cloud-init.
TEST_KEY = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHVub3QtYS1yZWFsLWtleS1qdXN0LWEtdGVzdA hv-test"

# CloudHv entered as a PVH image, through its Boot Manager to the UEFI Shell.
# The ESC byte is Down's CSI sequence; Shell executes a command on CR, which
# the explicit \r gives hv exec before its usual LF.
UEFI = [
    "hv create uefi firmware hyperv mem=64",
    "cat /vms/uefi/vm.toml",
    "hv start uefi",
    "hv wait uefi secs=120 Press any key",
    "hv send uefi \\r",
    # Wait for the footer below both entries. The title appears while
    # the firmware is still drawing the menu.
    "hv wait uefi secs=60 ESC to exit",
    "hv send uefi \x1b[B\\r",
    "hv wait uefi secs=120 Shell>",
    "hv exec uefi secs=60 echo HV-UEFI-OK\\r",
    "hv save uefi /uefi.state",
    "hv restore /uefi.state",
    "hv send uefi \\r",
    "hv wait uefi secs=60 Shell>",
    "hv exec uefi secs=60 echo HV-UEFI-RESTORED\\r",
    "hv stop uefi secs=0",
    "hv delete uefi",
]

CPU_MODELS = [
    "hv models",
    "hv models model=host avx2=off aes=off sha=off",
    "hv models model=IceLake-Server amx=on",
    "hv start /hvboot amx=on avx512=off",
    "hv start /hvboot simd=legacy",
    "hv create masked /hvboot model=host cpu=0 avx2=off avx512=off amx=off aes=off sha=off",
    "cat /vms/masked/vm.toml",
    "hv delete masked",
    "hv models model=host avx512=on",
    "hv models model=host amx=on",
    "hv models model=IvyBridge avx2=on",
]

# One line a command, in the order /etc/rc runs them. The test indexes the
# output by position, so the two lists are one thing.
SCRIPT = [
    "insmod /hv.ko",        # 0
    "hv info",              # 1
    "hv",                   # 2
    "hv run hypercall",     # 3
    "hv on 1",              # 4
    "hv",                   # 5
    "hv run hypercall 1",   # 6
    "hv run hypercall 2",   # 7
    "hv off",               # 8
    "hv",                   # 9
    "hv on",                # 10
    "hv",                   # 11
    "hv run all 0",         # 12
    "hv run all %d" % (CPUS - 1),  # 13
    "hv",                   # 14
    "insmod /hv.ko",        # 15
    "hv on 99",             # 16
    "hv nonsense",          # 17
    "hv run nonsense",      # 18
    "rmmod hv",             # 19
    "insmod /hv.ko",        # 20
    "hv",                   # 21
    "rmmod hv",             # 22
    "insmod /hv.ko vmz=/x", # 23
    "insmod /hv.ko vms=data",  # 24
    "insmod /hv.ko stop_secs=601",  # 25
    "insmod /hv.ko vms=/data/vms/ stop_secs=7",  # 26
    "hv",                   # 27
    "hv vms",               # 28
    "rmmod hv",             # 29
    "lsmod",                # 30
    "dmesg 400 hv:",        # 31
    # A PVH image (hypervisor/hv/src/pvh.rs): hvboot, started at its 32-bit entry with
    # paging off -- under VT-x, by unrestricted guest -- and given no disk.
    "insmod /hv.ko",        # 32
    "hv on",                # 33
    "hv boot /hvboot mem=64 secs=120 cmdline=hvboot.verbose",  # 34
    # And of two CPUs: the MP table written beside the start info, the
    # second CPU waiting for a start-up IPI that never comes.
    "hv boot /hvboot mem=64 cpus=2 secs=120 cmdline=hvboot.verbose",  # 35
] + UEFI + CPU_MODELS + [
    "rmmod hv",
] + [
    # `hv convert`, a cloud's qcow2 image made a raw disk (CONVERT, above),
    # and then `hv create` of a VM from a URL (create_script, below) --
    # whose lines need the port of the test's web server -- and an rmmod.
    "insmod /hv.ko",
] + CONVERT

# The hypervisor's tracepoints, after the creates' rmmod: two guests run
# with the group on, each window read and then cleared; then a guest disk's
# requests -- hvboot's reads of /disk.raw, given it as its disk -- and a
# file written, with the disk's groups and ext4's on; and a run with every
# event off. Indexed from the phase's first line (`trace_checks`).
TRACE = [
    "insmod /hv.ko",        # 0
    "hv on",                # 1
    "trace on hv",          # 2
    "hv run exits 0",       # 3
    "trace show 4096 hv",   # 4
    "trace dump 4096 hv",   # 5
    "trace clear",          # 6
    "hv run smp 0",         # 7
    "trace show 4096 hv",   # 8
    "trace dump 4096 hv",   # 9
    "trace clear",          # 10
    "trace off all",        # 11
    "trace on blk disk fs",  # 12
    "hv boot /hvboot mem=64 secs=120 disk=/disk.raw",  # 13
    "write /traced.txt the disk path, traced",  # 14
    # ext4 stages the write's transactions in a group a sync commits: its
    # commit in the window, said by the record's `why`
    "sync",                 # 15
    "trace show 4096 blk disk fs",  # 16
    "trace dump 4096 blk disk fs",  # 17
    "trace off all",        # 18
    "hv run exits 0",       # 19
    "trace show 4096 hv",   # 20
    "rmmod hv",             # 21
]

# The host's reader of a dump, shipped beside this (`--hv`): what the
# phase's dumps are read back with, its findings held to what the guests did.
decode_spec = importlib.util.spec_from_file_location("trace_decode", os.path.join(ROOT, "scripts", "trace-decode.py"))
decode = importlib.util.module_from_spec(decode_spec)
decode_spec.loader.exec_module(decode)

# What the `exits` guest does (hypervisor/hv/src/guests.rs): says "nos: ports and
# cpuid" a byte at a time through the debug port, reads it back once, asks
# CPUID once and halts.
EXITS_PORT = 0xE9
EXITS_OUT = len("nos: ports and cpuid")
EXITS_CPUID_LEAF = 0x4E4F5300
# The x2APIC's interrupt command register, and the `smp` guest's two
# vectors: its second CPU's IPI and its first's APIC timer.
MSR_X2APIC_ICR = 0x830
SMP_IPI_VECTOR = 0x40
SMP_TIMER_VECTOR = 0x41
# hv_exit's info for a port access's IN, and for a write (hypervisor/hv/src/tp.rs).
IO_IN = 0x100
WRITE = 0x1
# What the trace says a pid off a task's stack is (tp::NO_TASK_PID).
NO_TASK_PID = 0xFFFFFFFF

# hvboot, as `make` builds it, and the checked-in CloudHv firmware: the PVH
# images the script boots.
HVBOOT = os.path.join(ROOT, "out", "x86_64", "hvboot")
CLOUDHV = os.path.join(ROOT, "build", "image", "CLOUDHV.fd")

# What `hv run all` has to have said about each guest, beyond its verdict.
GUESTS = {
    "exits": [r'said\s+"nos: ports and cpuid"', r"1 port in, 20 port out, 1 cpuid"],
    "uart": [r"brought up the 8250, read its scratch register back, and sent 35 bytes through it"],
    "hypercall": [r'said\s+"nos: long mode"', r"15 registers went out at the hypercall and 15 answers came back"],
    "fault": [r"nested page fault at gpa 0x1ff000, error 0x1[0-9a-f]{8}, rip 0x8009",
              r"the instruction it was told to, its state read whole"],
    "absent": [r"nested page fault at gpa 0xfed803c0, error 0x1[0-9a-f]{8}, rip 0x801b",
               r"both reads found all ones through one read-only page"],
    "mmio": [r"14 stores and loads of every size decoded and performed, each value where it belonged"],
    "triple": [r"shutdown \(triple fault\)"],
    "refused": [r"not entered -- the VMCB breaks a rule: CR0.NW is set without CR0.CD"],
    "spin": [r"stopped\s+by the host", r"interrupts got through [1-9]\d* times"],
    "tpr": [r"wrote 15 to its CR8 and read it back, the CPU keeping the shadow itself, and the host's CR8 is still 0"],
    "asid": [r"vm C was given ASID \d+, which vm [AB] had, after \d+ generation\(s\) ended, and read its own too"],
    "smp": [r"cpu 1 started by INIT and a start-up IPI, came up in real mode and reached long mode",
            r"its IPI reached cpu 0, whose one-shot APIC timer then ran out and interrupted it",
            r"stopped\s+both CPUs halted with interrupts off"],
    "ioapic": [r"two edges taken, none while masked; three levels, each sent again at its EOI while the line "
               r"stayed up, its remote IRR set in service and clear after",
               r"the IO-APIC sent 5, 3 of them levels, 3 ended by EOI"],
    # What the guest sees has to be the same whoever delivers its
    # interrupts; who does is said after the dash -- the host here.
    "apicv": [r"CR8 5 held 0x50 and 0x30, both read in IRR; CR8 0 let 0x50 in, then 0x30 with 0x70 nested in its "
              r"handler, ISR showing each in service; three levels from the IO-APIC, sent again at each EOI while "
              r"the line stayed up; nothing left in service -- the host injected all six",
              r"the IO-APIC sent 3, 3 of them levels, 3 ended by EOI"],
    # KVM's PV EOI, its interrupts the host's to inject on either backend:
    # two EOIs through the guest's word, done by the host at the next exit,
    # and two by the register.
    "pveoi": [r"0x50 alone ended through the word, its EOI the host's at the next exit; 0x70, nested over 0x30, "
              r"through it too, the word read clear while 0x70 waited in IRR, and 0x30's own EOI by the register "
              r"after, whose exit did 0x70's first; nothing left in service; with PV EOI off, 0x50 by the register, "
              r"the word never set -- 2 EOIs through the word, 2 by the register"],
    # At least one write answered in the world switch, or the guest looked
    # at nothing (`check_kgs` refuses none); then the two bases as left.
    # QEMU's TCG gives AMD-V no next-RIP save, and its world switch then
    # answers no write: said so, the bases held to the same either way.
    "kgs": [r"(?:[1-9]\d* of its 128 writes of the ICR and the TSC deadline answered in the world switch;|no "
            r"next-RIP save, so none of its writes answered in the world switch -- and) the GS base and KERNEL_GS_BASE "
            r"as its swapgs left them"],
    "cache": [r"it read CR0 back as 0x[0-9a-f]+, CD and NW as it wrote them, and no host CPU's own CR0 has either"],
    # Who hands the second CPU's IPIs over -- the host here -- is said after
    # the colon; that the first took them all is what has to be the same.
    "posted": [r"the first CPU took all 1000 of the second's IPIs while it spun, the host handing each over"],
    "debug": [r"both #DBs its own handler's: the single step's with DR6\.BS, after the NOP; the ICEBP's with no bit",
              r"2 exceptions given back"],
    # Every add once, whoever detects split locks: stepped past where the
    # CPU does (the EX44's, Hertz's -- not under QEMU, which gives a guest
    # no detection), run straight through where it does not.
    "splitlock": [r"all 101 adds ran once each"],
    # RSM, any CPL's, once stopped its whole VM under AMD-V, and INVD the
    # guest's kernel's under both: a #UD of its own, and stepped past.
    "instr": [r"its RSM a #UD of its own handler's, at the RSM -- (?:the host's to give|the CPU's own); its INVD "
              r"stepped past; its single step over a CPUID a #DB after it, DR6.BS set; and it ran on to its halt"],
    # Its reads are stopped and answered by the host -- 11 accesses
    # performed -- except on QEMU's TCG, which checks a read of CR4 against
    # CR0's intercept and so never stops one: 5, its writes. The guest's own
    # check knows which by the hypervisor's CPUID signature.
    # The host performs every access, 11 of them, or on QEMU's TCG -- which
    # stops no read of CR4 -- the 5 writes; and refuses a bit its CPUID does
    # not offer -- PKE where it has no PKU, CET where it has -- PAE cleared and
    # bit 32. A CPU may refuse the last two itself, before its intercept, as
    # the AX41's Zen 2 does under KVM: then 9 and 1, and the guest says so.
    "cr4": [r"while the CPU's CR4 kept MCE; (?:PKE|CET), PAE cleared and bit 32 each a #GP, CR4 as it was",
            r"(?:it read back what it wrote, MCE cleared and then PGE set|its reads the CPU's own, QEMU's TCG)",
            r"\b(?:(?:11|5) of CR4 performed, 3 refused|9 of CR4 performed, 1 refused\b.*\n(?:.*\n)*.*"
            r"2 of them the CPU's own, before its intercept)"],
    # Every MSR comes to the policy on both backends, so this one says the
    # same under either.
    "msr": [r"VIRT_SPEC_CTRL, FLUSH_CMD, LS_CFG and an invalid variable MTRR base each a #GP its own handler took",
            r"CPUID offers no VIRT_SSBD, no INVLPGB and no PMU, and says a hypervisor is there",
            r"\b11 rdmsr, 7 wrmsr, 4 refused"],
    # Two VMs, one after the other on the CPU the guests run on: offered
    # exactly the speculation controls the host switches -- none under
    # QEMU's TCG, which has none, every access a #GP -- and where it has
    # them, SPEC_CTRL its own: the second reads 0 where the first left its
    # own, each runs under its bits over the host's and the CPU's is the
    # host's alone after; three IBPBs asked each, all answered before the
    # next entry. Which the CPU has is `hv info`'s to say, and checked
    # against it below (`check_controls`).
    "spec": [r"(?:no speculation control offered, as the host switches none -- the CPU's own CPUID offers "
             r"SPEC_CTRL 0x[0-9a-f]+ and PRED_CMD 0x[0-9a-f]+: every access to SPEC_CTRL and PRED_CMD a #GP"
             r"|SPEC_CTRL 0x[0-9a-f]+ and PRED_CMD 0x[0-9a-f]+ offered, as the host switches them; vm B read "
             r"SPEC_CTRL as 0 where vm A had left 0x[0-9a-f]+, each read back its own \(0x[0-9a-f]+ and 0x[0-9a-f]+\) "
             r"and ran under it over the host's, as read off the CPU, bit 62 refused, the CPU's the host's alone "
             r"after; [03] IBPBs asked each, all answered before the next entry; PRED_CMD's read and bit 1 a #GP)",
             r"\b4 and 4 rdmsr, 6 and 6 wrmsr"],
    # Two VMs, one after the other on the CPU the guests run on: the second
    # must read 0 where the first left its own, and each one's breakpoint,
    # on an instruction of its own, fire -- DR0-DR3 made its own before each
    # of its entries. An execution breakpoint: QEMU's TCG never gets past a
    # store a data breakpoint watches in a nested guest.
    "dr": [r"vm B read DR0-DR3 as 0 where vm A had left its own, each read back the pattern it wrote",
           r"each one's breakpoint fired at its own address: DR6\.B0, at its ret",
           r"\b14 and 14 movs of debug registers performed, 1 and 1 exceptions given back"],
    # Two CPUs taking turns on the CPU the guests run on, by IPI: each has to
    # find YMM0-15 0 as it starts, though the other's pattern was in the
    # CPU's registers, and its YMM registers, MXCSR and x87 control word as
    # it left them at every turn -- put back by the host each time the other
    # had had the CPU (`hvarch::x86::fp`); its XSETBVs held to what a CPU
    # takes, and leaf 0xD as a CPU gives it. The XSETBV with CR4.OSXSAVE
    # clear is a #UD the CPU raises itself under VT-x, and the host's under
    # QEMU's TCG, whose intercept comes first: 6 or 5 refused.
    "avx": [r"XSAVE and AVX offered(?: \(AVX2 too\))?, OSXSAVE with CR4's, XCR0 1 to 7, the six XSETBVs a CPU "
            r"refuses refused, leaf 0xD's sizes 576 and 832",
            r"YMM0-15 0 at each CPU's start, and its YMM registers, MXCSR and control word its own at all 64 of "
            r"its turns",
            r"cpu 0: \d+ \(\d XSETBV, [56] refused;.*cpu 1: \d+ \(\d XSETBV, [56] refused;"],
    # Two VMs, one after the other on the CPU the guests run on: the second
    # must read TSC_AUX as 0 where the first left its own -- each one's put
    # into the CPU before its entries (`hvarch::x86::msrs`) -- by RDTSCP,
    # RDPID and RDMSR, each where its CPUID offers it and a #UD where not.
    # Which are offered is `hv info`'s to say, and checked against it below
    # (`check_offers`); INVPCID is on neither QEMU's TCG nor a Zen 2.
    # Two CPUs taking turns on the CPU the guests run on, by IPI, as avx's
    # do: where PKU is offered -- as `hv info` says, checked below
    # (`check_pkru`) -- each has to find PKRU 0 as it starts and its own at
    # every turn, whatever its XCR0 says of PKRU; RDPKRU a #UD before PKE.
    "pkru": [r"(?:PKU offered, OSPKE with CR4.PKE, XCR0 0x203 and 1, PKRU's component of 8 bytes at \d+; PKRU 0 "
             r"at each CPU's start, and its own at all 64 of its turns, put back \d+ and \d+ times"
             r"|no PKU offered, as this CPU switches no PKRU -- its own CPUID has(?: no)? PKU: RDPKRU a #UD; all 64 "
             r"turns each taken)"],
    "tscaux": [r"RDTSCP yes, RDPID (?:yes|no), INVPCID (?:yes|no), as its CPUID said -- the CPU's own CPUID "
               r"has(?: no)? RDPID and has(?: no)? INVPCID; vm B read TSC_AUX as 0 where vm A had left its own, each "
               r"read back the value it wrote -- bit 32 refused -- and INVPCID (?:ran types 0 to 3, 4 a #GP|was a #UD)",
               r"\b3 and 3 rdmsr, 2 and 2 wrmsr, 1 and 1 refused"],
}

# Five of the guests test a mechanism each vendor has its own way: AMD-V's
# software VMCB check (`refused`), its ASID recycling (`asid`), its shadow
# TPR (`tpr`), its CR4 intercepts (`cr4`) and its intercept of DR0-DR3
# (`dr`). Under Intel VT-x the CPU refuses a bad VMCS itself; the ASID is a
# VPID held for the guest's life, so the third VM gets one of the first two's
# back; CR8 is the host's, so the guest is stopped at each access and
# answered from a shadow -- where the CPU has no APIC virtualization
# (`GUESTS_APICV`); a write of CR4 stops it only where it changes a bit
# the host keeps -- three of five -- its reads the read shadow's, and PAE
# cleared the CPU's own #GP; and every `mov` of a debug register stops it,
# DR6's and DR7's in its #DB handler too -- eighteen. What each says differs;
# the rest is one, `debug` among it: a #DB given back with the DR6 the exit
# said.
GUESTS_VMX = {
    "refused": [r"the CPU refused the VMCS at entry for invalid guest state"],
    "asid": [r"vm C was given VPID \d+, which vm [AB] had, and read its own too"],
    "tpr": [r"wrote 15 to its CR8 and read it back, stopped at each and answered from the shadow, and the host's CR8 is still 0"],
    "cr4": [r"it read back what it wrote, MCE cleared and then PGE set -- the read shadow's -- while the CPU's CR4 "
            r"kept MCE",
            r"(?:PKE|CET) and bit 32 each a #GP, and PAE cleared the CPU's own #GP, CR4 as it was",
            r"\b3 of CR4 performed, 2 refused"],
    "dr": [r"vm B read DR0-DR3 as 0 where vm A had left its own, each read back the pattern it wrote",
           r"each one's breakpoint fired at its own address: DR6\.B0, at its ret",
           r"\b18 and 18 movs of debug registers performed, 1 and 1 exceptions given back"],
}


def module(arch):
    ko = pt.module_path(arch, "hv")
    if not os.path.exists(ko):
        sys.exit("no %s -- make modules ARCH=%s first" % (ko, arch))
    return ko


def convert_images(tmp, rootdir):
    """What `hv convert` is given, in the root: qcow2 images qemu-img made of
    a disk made here -- compressed, version 3, clusters of 64 KiB; and
    version 2, of 4 KiB, stored -- the first cut short two thirds into its
    data, and a disk that is raw already. The disk's SHA-256: what `sha256`
    must print of each conversion."""
    if shutil.which("qemu-img") is None:
        sys.exit("hv-test needs qemu-img (QEMU's, beside qemu-system-*) for the hv convert checks")
    rng = random.Random(7)
    disk = os.path.join(tmp, "convert.raw")
    with open(disk, "wb") as f:
        f.truncate(CONVERT_SIZE)
        for _ in range(24):
            at = rng.randrange(CONVERT_SIZE)
            n = min(rng.choice([1, 512, 4096, 65536, 100000, rng.randrange(1, 300000)]), CONVERT_SIZE - at)
            f.seek(at)
            f.write(rng.randbytes(n) if rng.random() < 0.5 else (b"nos hv convert " * (n // 15 + 1))[:n])
        f.seek(CONVERT_SIZE - 512)
        f.write(rng.randbytes(512))
    img = os.path.join(rootdir, "img.qcow2")
    subprocess.run(["qemu-img", "convert", "-f", "raw", "-O", "qcow2", "-c", disk, img], check=True)
    subprocess.run(["qemu-img", "convert", "-f", "raw", "-O", "qcow2", "-o", "compat=0.10,cluster_size=4k", disk,
                    os.path.join(rootdir, "v2.qcow2")], check=True)
    # Past the L2 table at 0x40000, two thirds into the clusters after it:
    # clusters start past the cut, whatever the one it lands in holds.
    cut = os.path.join(rootdir, "cut.qcow2")
    shutil.copy(img, cut)
    data = 0x50000
    os.truncate(cut, data + (os.path.getsize(img) - data) * 2 // 3)
    with open(os.path.join(rootdir, "disk.raw"), "wb") as f:
        f.write(bytes(510) + b"\x55\xaa" + bytes(4096))
    with open(disk, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


def create_images(tmp, rootdir):
    """What the web server serves `hv create`: the compressed image the
    convert checks have, a raw disk -- a partition table's signature, and
    random bytes -- and a file that is no image. The two images are also put
    in a local /images library. The SHA-256 the two disks must have once made:
    the first's grown to CREATE_SIZE, the second's as it is; and the local
    qcow2 source's unchanged SHA-256."""
    www = os.path.join(tmp, "www")
    os.makedirs(www)
    shutil.copy(os.path.join(rootdir, "img.qcow2"), www)
    rng = random.Random(11)
    raw = bytearray(rng.randbytes(RAW_SIZE))
    raw[510:512] = b"\x55\xaa"
    with open(os.path.join(www, "raw.img"), "wb") as f:
        f.write(raw)
    with open(os.path.join(www, "notes.txt"), "w") as f:
        f.write("no disk here\n" * 100)
    library = os.path.join(rootdir, "images")
    os.makedirs(library)
    shutil.copy(os.path.join(rootdir, "img.qcow2"), os.path.join(library, "local.qcow2"))
    shutil.copy(os.path.join(www, "raw.img"), os.path.join(library, "raw.img"))
    with open(os.path.join(library, "local.qcow2"), "rb") as f:
        local = hashlib.sha256(f.read()).hexdigest()
    with open(os.path.join(tmp, "convert.raw"), "rb") as f:
        disk = f.read()
    grown = hashlib.sha256(disk + bytes(CREATE_SIZE - len(disk))).hexdigest()
    return www, grown, hashlib.sha256(raw).hexdigest(), local


def web_server(root):
    """A web server on the test machine serving `root`, which QEMU's user
    network puts at 10.0.2.2 for nos: the server, and its port."""
    import functools
    import http.server
    import threading

    class Quiet(http.server.SimpleHTTPRequestHandler):
        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Quiet, directory=root))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, server.server_address[1]


def create_checks(out, grown, raw, local):
    """What `hv create <name> <url>` and its local-file form answered to
    create_script, in order."""
    pt.check("hv create from a URL: a qcow2 image downloaded, made a 16 MiB disk, its seed given the key and a "
             "password, and a vm.toml written",
             "/vms/c1/vm.toml written -- hv start c1 boots it: hvboot, a 16 MiB disk, cloud-init given 1 key and a "
             "password" in out[0], out[0])
    pt.check("its folder: the disk, the seed and the vm.toml -- the download gone",
             all(f in out[1] for f in ("disk.raw", "seed.iso", "vm.toml")) and "img.qcow2" not in out[1]
             and re.search(r"\b65536\s+seed\.iso", out[1]) is not None, out[1])
    pt.check("the disk is the one the image was made of, grown with zeros to size= (its SHA-256)", grown in out[2],
             out[2] + "\nwant " + grown)
    pt.check("the vm.toml boots it by hvboot -- the system image's, unless told -- the disk first and the seed "
             "read-only, on the switch at the port asked for, restarted",
             all(w in out[3] for w in ('kernel = "/lib/hvboot"', "memory = 512",
                                       'disks = ["disk.raw", "seed.iso:ro"]', "net = true", "restart = true",
                                       "port = 3")),
             out[3])
    pt.check("a name that has a vm.toml is refused", "is there already -- not written over" in out[4], out[4])
    pt.check("a raw image is taken as it is", "/vms/c2/vm.toml written" in out[5] and "a 2 MiB disk" in out[5], out[5])
    pt.check("byte for byte", raw in out[6], out[6] + "\nwant " + raw)
    pt.check("a URL with nothing at it is refused, saying so", "the server answered 404" in out[7], out[7])
    pt.check("a file that is no image is refused, saying so", "is no image this knows" in out[8], out[8])
    pt.check("a size= under the image's disk is refused", "is less than the image's disk" in out[9], out[9])
    pt.check("and those three left nothing behind",
             "c1" in out[10] and "c2" in out[10] and not any(n in out[10] for n in ("c3", "c4", "c5")), out[10])
    pt.check("hv vms lists the two made", "c1  not running" in out[11] and "c2  not running" in out[11], out[11])
    pt.check("hv image with no NBS here: refused before a download, saying to load nbs-mds.ko",
             "insmod /nbs-mds.ko" in out[12] and "download" not in out[12], out[12])
    pt.check("hv create ... image=nbs: with no NBS here: refused, saying the same",
             "insmod /nbs-mds.ko" in out[13], out[13])
    pt.check("and neither left anything behind: no folder, no download",
             "c7" not in out[14] and ".image-" not in out[14], out[14])
    clone_checks(out[15:15 + len(CLONE)], grown)
    tail = out[15 + len(CLONE):]
    fw = tail[:4]
    pt.check("a raw image made a Windows VM: CloudHv with Hyper-V, its defaults, one disk and no cloud-init files",
             len(fw) == 4 and "boots it: CloudHv with Hyper-V" in fw[0] and "no cloud-init seed" in fw[0]
             and all(w in fw[1] for w in ('kernel = "/lib/CLOUDHV.fd"', "firmware = true", "hyperv = true",
                                          "memory = 4096", "cpus = 2", 'disks = ["disk.raw"]'))
             and "seed.iso" not in fw[1]
             and all(w in fw[2] for w in ("disk.raw", "vm.toml"))
             and all(w not in fw[2] for w in ("seed.iso", "user-data"))
             and "deleted" in fw[3], "\n".join(fw))
    made = tail[4:]
    pt.check("a local qcow2 is converted without a download, its disk grown as a URL's would be",
             len(made) == 8 and "/vms/localq/vm.toml written" in made[0] and "download:" not in made[0]
             and grown in made[1], "\n".join(made[:2]))
    pt.check("and the local qcow2 itself is left byte for byte", len(made) == 8 and local in made[2],
             made[2] if len(made) > 2 else made)
    pt.check("a local raw is copied, not renamed or removed: the VM's disk and the source both byte for byte",
             len(made) == 8 and "/vms/localr/vm.toml written" in made[3] and "download:" not in made[3]
             and raw in made[4] and raw in made[5], "\n".join(made[3:6]))
    pt.check("and both local VMs deleted", len(made) == 8 and "deleted" in made[6] and "deleted" in made[7],
             "\n".join(made[6:]))


def clone_checks(out, grown):
    """What CLONE was answered, in order: out[0] is its first line's."""
    import json

    def answer(text):
        """The JSON a `mgmt call` printed, or None."""
        try:
            return json.loads(text.strip().splitlines()[0])
        except (ValueError, IndexError):
            return None

    pt.check("hv clone: c1's disk copied into c6 with its holes left out, a seed of its own made, its vm.toml written",
             re.search(r"/vms/c6/disk\.raw: \d+ MiB written of 16 MiB, the rest holes", out[0]) is not None
             and "/vms/c6/vm.toml written -- hv start c6 boots it, at 10.0.100.2 (port 0), cloud-init given a seed of "
                 "its own" in out[0],
             out[0])
    written = re.search(r"/vms/c6/disk\.raw: (\d+) MiB written of 16 MiB", out[0])
    pt.check("and only what the disk has written: its 16 MiB are mostly a hole",
             written is not None and int(written.group(1)) < 16, out[0])
    pt.check("c6's folder: the disk, the seed, the user-data kept and the vm.toml",
             all(f in out[1] for f in ("disk.raw", "seed.iso", "user-data", "vm.toml")), out[1])
    pt.check("the disk is c1's, byte for byte (its SHA-256)", grown in out[2], out[2] + "\nwant " + grown)
    uuid = re.search(r'uuid = "([0-9a-f-]{36})"', out[3])
    pt.check("c6's vm.toml is c1's, with a UUID of its own and a port of its own: the lowest no vm.toml names",
             all(w in out[3] for w in ('kernel = "/lib/hvboot"', "memory = 512",
                                       'disks = ["disk.raw", "seed.iso:ro"]', "net = true", "port = 0"))
             and "port = 3" not in out[3] and uuid is not None, out[3])
    pt.check("a clone to a name that has a folder is refused", "is there already -- not written over" in out[4],
             out[4])
    added = answer(out[5])
    pt.check("the vm provider adds a forward to c6, which is not running: kept, not relayed",
             added == {"kept": True, "live": False}, out[5])
    pt.check("kept in c6's vm.toml, the rest of the file as it was",
             'forward = ["8022:22"]' in out[6] and out[6].count("uuid = ") == 1
             and (uuid is None or uuid.group(1) in out[6])
             and out[6].startswith(out[3].rstrip("\n").splitlines()[0]), out[6])
    pt.check("and the file as it was kept beside it", "vm.toml.prev" in out[7], out[7])
    pt.check("the forward taken out again", answer(out[8]) == {"kept": True, "live": False}, out[8])
    pt.check("a vm.toml set through the provider, protected", answer(out[9]) == {"changed": True}, out[9])
    pt.check("a protected vm's delete refused without force",
             "c6 is protected -- force deletes it all the same" in out[10], out[10])
    got = answer(out[11]) or {}
    vm = got.get("vm", {})
    pt.check("the provider says so of it, and that it is off",
             vm.get("protected") is True and vm.get("state") == "off" and vm.get("name") == "c6", out[11])
    pt.check("and deleted with it", re.search(r"hv: c6 deleted -- \d+ files and folders taken away", out[12])
             is not None, out[12])
    listed = answer(out[13]) or {}
    names = sorted(v.get("name") for v in listed.get("vms", []))
    pt.check("the provider's list: c1 and c2, both off", names == ["c1", "c2"]
             and all(v.get("state") == "off" for v in listed.get("vms", [])), out[13])
    pt.check("c2 deleted, its disks kept", "hv: c2 deleted" in out[14] and "/vms/c2/disk.raw kept" in out[14]
             and "/vms/c2/seed.iso kept" in out[14], out[14])
    pt.check("its disks alone left in its folder", "disk.raw" in out[15] and "seed.iso" in out[15]
             and "vm.toml" not in out[15] and "user-data" not in out[15], out[15])
    pt.check("which is no vm's: hv vms lists c1 alone", "c1  not running" in out[16] and "c2" not in out[16],
             out[16])
    log = out[18]
    pt.check("bulk is accepted only once", "hv clone <from>" in out[19], out[19])
    pt.check("a bulk disk copy with its own port",
             "bulk copy of 16 MiB" in out[20] and "/vms/cb/vm.toml written" in out[20]
             and "(port 2)" in out[20], out[20])
    pt.check("the bulk disk including its holes matches the original", grown in out[21], out[21])
    pt.check("a bulk clone refuses an existing VM without changing its disk",
             "is there already" in out[22] and grown in out[23], out[22] + out[23])
    pt.check("the bulk clone can be removed after the copy", "hv: cb deleted" in out[24], out[24])
    pt.check("additional destinations require bulk and the batch is bounded",
             all("hv clone <from>" in out[i] for i in (25, 27)), out[25] + out[27])
    pt.check("a rejected second destination leaves the first name free",
             "a name of its own" in out[26] and "/vms/cb/vm.toml written" in out[28]
             and "/vms/cc/vm.toml written" in out[28], out[26] + out[28])
    pt.check("both queued bulk copies match the original", grown in out[29] and grown in out[30],
             out[29] + out[30])
    uuids = re.findall(r'uuid = "([0-9a-f-]{36})"', out[31] + out[32])
    pt.check("each destination has its own identity and port", len(set(uuids)) == 2
             and "port = 2" in out[31] and "port = 0" in out[32], out[31] + out[32])
    pt.check("both clones delete cleanly and release their images", "hv: cb deleted" in out[33]
             and "hv: cc deleted" in out[34] and "hits vfs refresh" in out[35] and "/vms/" not in out[35],
             out[33] + out[34] + out[35])

    def said(pattern):
        return re.search(r"(?m)^\S+Z " + pattern, log) is not None

    url = r"http://10\.0\.2\.2:\d+/"
    pt.check("hv.log: c1 and c2 made, each of its URL, with its vm.toml and its disk's size",
             said(r"vm c1 made of %simg\.qcow2 -- /vms/c1/vm\.toml, a 16 MiB disk$" % url)
             and said(r"vm c2 made of %sraw\.img -- /vms/c2/vm\.toml, a 2 MiB disk$" % url), log)
    pt.check("and each make refused, with why: c1 again, c3's 404, c4's no image, c5's size, c7 with no NBS",
             said(r"vm c1 not made of %simg\.qcow2 -- .*is there already" % url)
             and said(r"vm c3 not made of %smissing\.qcow2 -- .*404" % url)
             and said(r"vm c4 not made of %snotes\.txt -- .*is no image" % url)
             and said(r"vm c5 not made of %simg\.qcow2 -- .*less than the image's disk" % url)
             and said(r"vm c7 not made of the image .*nbs-mds\.ko"), log)
    pt.check("c6 cloned from c1, and the clone to its name again refused",
             said(r"vm c6 cloned from c1 -- /vms/c6/vm\.toml, \d+ files? copied, \d+ MiB written$")
             and said(r"vm c6 not cloned from c1 -- .*is there already"), log)
    pt.check("c6's delete refused as protected, then forced; c2 deleted keeping its two disks",
             said(r"vm c6 not deleted -- c6 is protected")
             and said(r"vm c6 deleted -- \d+ files and folders taken away, 0 disks kept, by force$")
             and said(r"vm c2 deleted -- \d+ files and folders taken away, 2 disks kept$"), log)


def convert_checks(out, digest):
    """What `hv convert` answered to CONVERT, in order."""
    size_mib = -(-CONVERT_SIZE // (1024 * 1024))
    m = re.search(r"hv: /img\.raw: \d+ MiB written of %d MiB, the rest holes -- (\d+) clusters inflated" % size_mib,
                  out[0])
    pt.check("hv convert: a compressed qcow2 image made a raw disk, its compressed clusters inflated",
             "qcow2 version 3" in out[0] and m is not None and int(m.group(1)) > 0, out[0])
    pt.check("and the disk is the one the image was made of, byte for byte (its SHA-256)", digest in out[1],
             out[1] + "\nwant " + digest)
    pt.check("a conversion over a disk that is there is refused", "is there already -- not written over" in out[2],
             out[2])
    pt.check("a version 2 image of 4 KiB clusters converts", "qcow2 version 2" in out[3] and "MiB written" in out[3],
             out[3])
    pt.check("to the same disk", digest in out[4], out[4] + "\nwant " + digest)
    pt.check("an image cut short is refused, as one", "is the image whole?" in out[5] and "written of" not in out[5],
             out[5])
    pt.check("and leaves no disk behind", "cut.raw" not in out[6] and "img.raw" in out[6], out[6])
    pt.check("a disk that is raw already is refused, saying so", "raw disk" in out[7] and "already" in out[7], out[7])
    pt.check("and hv convert alone says how it is used", "hv convert <image> <disk|device|nbs:volume>" in out[8], out[8])


def rootfs(tmp, arch, rc=None, library=None):
    """A root filesystem carrying hv.ko -- and on x86-64 hvboot and CloudHv,
    the PVH images the script boots -- the images `hv convert` is given, an
    optional local image library copied to /images, and an /etc/rc when one
    is wanted. The image, and the SHA-256 of the disk the images are of."""
    rootdir = os.path.join(tmp, "rootdir")
    os.makedirs(os.path.join(rootdir, "etc", "ssh"), exist_ok=True)
    shutil.copy(module(arch), rootdir)
    with open(os.path.join(rootdir, "etc", "ssh", "authorized_keys"), "w") as f:
        f.write("# the key hv create gives cloud-init\n%s\n" % TEST_KEY)
    digest = convert_images(tmp, rootdir)
    if library is not None:
        shutil.copytree(library, os.path.join(rootdir, "images"))
    if arch == "x86_64":
        if not os.path.exists(HVBOOT):
            sys.exit("no %s -- make first" % HVBOOT)
        shutil.copy(HVBOOT, os.path.join(rootdir, "hvboot"))
        # And where the system image keeps it, which hv create boots by.
        os.makedirs(os.path.join(rootdir, "lib"), exist_ok=True)
        shutil.copy(HVBOOT, os.path.join(rootdir, "lib", "hvboot"))
        if not os.path.exists(CLOUDHV):
            sys.exit("no %s -- make first" % CLOUDHV)
        shutil.copy(CLOUDHV, os.path.join(rootdir, "lib", "CLOUDHV.fd"))
    if rc is not None:
        with open(os.path.join(rootdir, "etc", "rc"), "w") as f:
            f.write("# tests/hv-test.py\n" + "\n".join(rc) + "\n")

    image = os.path.join(tmp, "root.img")
    subprocess.run([os.path.join(ROOT, "scripts", "mkrootfs.sh"), image, "80", rootdir, "1024"],
                   cwd=ROOT, check=True, stdout=subprocess.DEVNULL)
    return image, digest


def blocks(log):
    """What each command of the boot script printed. `RunScript` echoes
    "> <command>" before it runs one, so the log splits there."""
    out = []
    body = None
    for line in open(log, errors="replace").read().splitlines():
        if line.startswith("> "):
            body = []
            out.append((line[2:], body))
        elif body is not None:
            body.append(line)
    return [(cmd, "\n".join(lines)) for cmd, lines in out]


def host_flag(flag):
    """Whether the host CPU advertises `flag`: which extension `-cpu host`
    under KVM would hand the guest."""
    try:
        with open("/proc/cpuinfo") as f:
            return re.search(r"^flags\s*:.*\b%s\b" % flag, f.read(), re.M) is not None
    except OSError:
        return False


def host_has_svm():
    """An AMD host, whose `-cpu host` gives the guest AMD-V."""
    return host_flag("svm")


def host_has_vmx():
    """An Intel host, whose `-cpu host` gives the guest Intel VT-x -- nested,
    since nos is itself a guest of KVM. Both backends are tested this way now:
    AMD-V on an AMD host, VT-x on an Intel one, and AMD-V under TCG where
    there is no KVM (TCG has no VT-x)."""
    return host_flag("vmx")


def qemu_version(binary):
    """QEMU's version, as a tuple of ints, or None when it will not say."""
    try:
        out = subprocess.run([binary, "--version"], capture_output=True, text=True).stdout
    except OSError:
        return None
    m = re.search(r"version (\d+)\.(\d+)", out)
    return (int(m.group(1)), int(m.group(2))) if m else None


# The first TCG that puts the accesses of a guest with paging off through
# its nested page table: before it, a real-mode guest's accesses go to the
# host's own memory. The smp guest's second CPU starts in real mode, as
# every CPU a start-up IPI starts does -- so under an older TCG it would run
# out of nos's memory, and corrupt it.
TCG_REAL_MODE = (9, 2)


def x86(args):
    """nos.iso, with the whole script in /etc/rc: there is no remote shell
    on the ISO's command line, and a linear script needs none."""
    kvm = os.path.exists("/dev/kvm") and not args.tcg and (host_has_svm() or host_has_vmx())
    version = qemu_version("qemu-system-x86_64")
    if not kvm and (version is None or version < TCG_REAL_MODE):
        sys.exit("QEMU %s under TCG: the smp guest needs %d.%d or later, which puts a real-mode guest "
                 "through the nested page table -- older, its second CPU would run out of nos's own memory"
                 % (("%d.%d" % version if version else "of unknown version",) + TCG_REAL_MODE))

    tmp = tempfile.mkdtemp(prefix="nos-hv-")
    log = os.path.join(tmp, "serial.log")
    # The images hv create downloads, served before the script is written:
    # its lines say the server's port. The convert checks' images are made
    # into a root of their own first, for it to take one.
    staged = os.path.join(tmp, "staged")
    os.makedirs(staged)
    convert_images(tmp, staged)
    www, grown, raw, local = create_images(tmp, staged)
    server, port = web_server(www)
    script = SCRIPT + create_script(port) + ["rmmod hv"] + TRACE + [RC_LAST]
    image, digest = rootfs(tmp, "x86_64", script, library=os.path.join(staged, "images"))

    ext = "the host's AMD-V" if host_has_svm() else "the host's Intel VT-x (nested)"
    print("accelerator: %s" % ("KVM, " + ext if kvm else "TCG, -cpu max (AMD-V)"))
    # -cpu max, not the default: qemu64 reports SVM without nested paging,
    # and a hypervisor that will not shadow page tables has no use for that.
    # Cores of two threads, as the servers' are: under KVM on an AMD host
    # that is what has `hv on` set STIBP on every CPU, which the read-back
    # of IA32_SPEC_CTRL below then holds it to.
    argv = ["qemu-system-x86_64", "-display", "none", "-m", "1G",
            "-smp", "%d,sockets=1,cores=%d,threads=2" % (CPUS, CPUS // 2),
            "-cpu", "host" if kvm else "max",
            "-cdrom", os.path.join(ROOT, "nos.iso"), "-serial", "file:" + log,
            "-drive", "file=%s,format=raw,id=drive0,if=none" % image,
            "-device", "virtio-blk-pci,drive=drive0,disable-legacy=on,disable-modern=off",
            # The network hv create downloads through: the web server above.
            "-device", "virtio-net-pci,netdev=net0,disable-legacy=on,disable-modern=off",
            "-netdev", "user,id=net0"]
    if kvm:
        argv += ["-enable-kvm"]

    p = subprocess.Popen(argv, cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        if not pt.check("boots", pt.wait_log(log, "boot: complete", 400)):
            return
        if not pt.check("the boot script runs to the end",
                        pt.wait_log(log, "> " + script[-1], 200)):
            return
        # The last command's own output lands after the marker above: the
        # end of the script is waited for by it (`RC_DONE`).
        wait_done(log, 600)
        expect = set(args.expect) | (set() if kvm else TCG_OFFERS)
        x86_checks(blocks(log), script, digest, grown, raw, local, expect)
    finally:
        server.shutdown()
        pt.kill(p)
        if args.keep:
            print("log at " + log)
        else:
            shutil.rmtree(tmp, ignore_errors=True)


# The last line of the x86-64 script, and how the console shows it has run:
# its echo and the line it prints. Once the shell has the console, the
# kernel's own "rc: /etc/rc done" goes to dmesg and not to the console --
# waited for, every run idled ten minutes at the end -- so the end is marked
# with a command's output instead, as hv-linux-test's is.
RC_LAST = "version"
RC_DONE = re.compile(r"(?m)^> version\n.+\n")


TRACE_LINE = re.compile(r"^\s*\d+\.\d+\s+\d+\s+((?:hv|blk|disk|image|bio|ext4)_\w+):((?: \w+=\S+)*)\s*$")


def trace_records(text):
    """The hv records `trace show` printed: (event, {field: value}) in time
    order, a number's value an int -- hex, decimal, or a time's ns."""
    recs = []
    for line in text.splitlines():
        m = TRACE_LINE.match(line)
        if not m:
            continue
        fields = {}
        for word in m.group(2).split():
            key, value = word.split("=", 1)
            if value.endswith("us") and re.match(r"^\d+\.\d{3}us$", value):
                whole, frac = value[:-2].split(".")
                fields[key] = int(whole) * 1000 + int(frac)
            elif re.match(r"^0x[0-9A-Fa-f]+$", value):
                fields[key] = int(value, 16)
            elif re.match(r"^\d+$", value):
                fields[key] = int(value)
            else:
                fields[key] = value
        recs.append((m.group(1), fields))
    return recs


def trace_checks(out):
    """The hypervisor's tracepoints: what `TRACE` ran, by its lines."""
    pt.check("trace on hv turns the group's events on", re.search(r"\b6\b", out[2]) is not None
             and "no event" not in out[2], out[2])

    # The `exits` guest's run: every exit of its own recorded, each with
    # what it was about -- and nothing else but the host's interrupts.
    recs = trace_records(out[4])
    exits = [f for e, f in recs if e == "hv_exit"]
    io = [f for f in exits if f.get("reason") == "io"]
    outs = [f for f in io if f.get("detail") == EXITS_PORT and f.get("info") == 1]
    ins = [f for f in io if f.get("detail") == EXITS_PORT and f.get("info") == 1 | IO_IN]
    pt.check("hv_exit records every port access of the exits guest: %d bytes out to 0xE9 and one read back, a "
             "byte each" % EXITS_OUT, len(outs) == EXITS_OUT and len(ins) == 1 and len(io) == EXITS_OUT + 1, out[4])
    pt.check("and its one CPUID, of its leaf, and its HLT",
             [f.get("detail") for f in exits if f.get("reason") == "cpuid"] == [EXITS_CPUID_LEAF]
             and len([f for f in exits if f.get("reason") == "hlt"]) == 1, out[4])
    pt.check("and nothing else of it but the host's own interrupts",
             all(f.get("reason") in ("io", "cpuid", "hlt", "host") for f in exits)
             and all(e == "hv_exit" for e, _ in recs), out[4])
    pids = {f.get("pid") for f in exits}
    pt.check("all of them CPU 0's, of one task", exits != [] and all(f.get("vcpu") == 0 for f in exits)
             and len(pids) == 1 and NO_TASK_PID not in pids, out[4])
    # Times: each entry's out of the guest since the last exit, but the
    # first -- the one before it was not timed -- and nothing a second long.
    pt.check("each with its time in the guest, and out of it since the exit before but the first's",
             all(f.get("guest_ns", -1) < 10 ** 9 and f.get("since_ns", -1) < 10 ** 9 for f in exits)
             and all(f.get("out_ns", 0) > 0 for f in exits[1:]), out[4])

    decode_exits(out[5])

    # The `smp` guest's run: the first CPU's INIT, its de-assert and two
    # start-up IPIs written to the ICR, the second's IPI to the first; each
    # rings the CPU it is for -- but the de-assert, which does nothing.
    recs = trace_records(out[8])
    exits = [f for e, f in recs if e == "hv_exit"]
    icr = lambda cpu: [f for f in exits if f.get("vcpu") == cpu and f.get("reason") == "msr"
                       and f.get("detail") == MSR_X2APIC_ICR and f.get("info") == WRITE]
    pt.check("hv_exit records the smp guest's ICR writes: CPU 0's INIT, de-assert and two start-up IPIs, CPU 1's "
             "IPI", len(icr(0)) == 4 and len(icr(1)) == 1, out[8])
    pid = {cpu: {f.get("pid") for f in exits if f.get("vcpu") == cpu} for cpu in (0, 1)}
    pt.check("each CPU's records of one task of its own",
             all(len(pid[c]) == 1 for c in (0, 1)) and pid[0] != pid[1], out[8])
    rings = [f for e, f in recs if e == "hv_ring"]
    p0 = next(iter(pid[0]), None)
    p1 = next(iter(pid[1]), None)
    pt.check("hv_ring: CPU 1 rung by CPU 0's task for the INIT and both start-up IPIs",
             len([f for f in rings if f.get("vcpu") == 1 and f.get("pid") == p0]) >= 3, out[8])
    pt.check("and CPU 0 by CPU 1's for its IPI",
             len([f for f in rings if f.get("vcpu") == 0 and f.get("pid") == p1]) >= 1, out[8])
    timers = [f for e, f in recs if e == "hv_timer"]
    pt.check("hv_timer: CPU 0's one-shot APIC timer asked for once",
             len(timers) == 1 and timers[0].get("vcpu") == 0, out[8])
    # Injected under VT-x's APIC virtualization too: the CPU delivers a guest's
    # interrupts itself only to an x2APIC its guest has software-enabled
    # (`Lapic::delivers_itself`), and the smp guest never sets its SVR's
    # enable bit -- so its IPI and its timer's interrupt are the run loop's to
    # inject whatever the CPU offers. Held to "none injected" where the CPU
    # had APIC virtualization, the check failed under nested VT-x on every
    # tree; the apicv guest is the one whose interrupts the CPU delivers.
    injects = [f for e, f in recs if e == "hv_inject" and f.get("kind") == "apic"]
    pt.check("hv_inject: the IPI and the timer's interrupt each injected into CPU 0 once",
             sorted(f.get("vector") for f in injects) == [SMP_IPI_VECTOR, SMP_TIMER_VECTOR]
             and all(f.get("vcpu") == 0 for f in injects), out[8])
    # A halt and what woke it, one after the other, CPU by CPU.
    halts = [(e, f) for e, f in recs if e in ("hv_halt", "hv_wake")]
    alternate = True
    for cpu in (0, 1):
        seq = [e for e, f in halts if f.get("vcpu") == cpu]
        alternate = alternate and seq == ["hv_halt", "hv_wake"] * (len(seq) // 2) and len(seq) % 2 == 0
    pt.check("hv_halt and hv_wake: CPU 0 halted for its IPI and its timer, every halt ended by a wake",
             alternate and any(f.get("vcpu") == 0 and f.get("until") == "timer" for e, f in halts if e == "hv_halt"),
             out[8])

    decode_smp(out[9])
    disk_checks(out[12], out[13], out[16])
    decode_disk(out[17])

    pt.check("with every event off, the exits guest's run records nothing", "hv_" not in out[20], out[20])
    pt.check("and hv unloads after", "hv unloaded" in out[21], out[21])


def decoded(dump, what):
    """A dump's records and window, as trace-decode.py reads them -- and its
    `--hv` report of them, run as it is shipped, which has to say `what`."""
    lines = dump.splitlines()
    with tempfile.NamedTemporaryFile("w", suffix=".dump", delete=False) as f:
        f.write(dump)
    try:
        run = subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "trace-decode.py"), "--hv", f.name],
                             capture_output=True, text=True)
    finally:
        os.unlink(f.name)
    pt.check("trace-decode.py --hv reads the dump back: %s" % what, run.returncode == 0 and what in run.stdout,
             run.stdout + run.stderr)
    return decode.records(lines), decode.window_start(lines)


def chrome_of(dump):
    """The dump as trace-decode.py writes it in Chrome's trace format: its
    events, or none when it could not."""
    tmp = tempfile.mkdtemp(prefix="nos-hv-chrome-")
    try:
        path, out = os.path.join(tmp, "dump.txt"), os.path.join(tmp, "chrome.json")
        with open(path, "w") as f:
            f.write(dump)
        run = subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "trace-decode.py"), "--chrome", out, path],
                             capture_output=True, text=True)
        if run.returncode != 0:
            return []
        with open(out) as f:
            return json.load(f)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def decode_exits(dump):
    """The `exits` guest's dump, decoded: its exits by reason and by what
    they were about -- each with what it cost the host after it -- as the
    guest made them. And first the decoder's own check of its pairing, on a
    window it makes up of what no guest here reaches: the device's commands,
    a refusal, an entry turned back, a vCPU's number two VMs' tasks have."""
    run = subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "trace-decode.py"), "--selftest"],
                         capture_output=True, text=True)
    pt.check("trace-decode.py --selftest: every pairing as it should be", run.returncode == 0,
             run.stdout + run.stderr)
    recs, start = decoded(dump, "hv: ")
    reasons, details, vcpus = decode.hv_exits(recs, start or 0)
    count = lambda r: reasons.get(r, {}).get("n", 0)
    pt.check("decoded: the exits guest's 21 port accesses, its CPUID and its HLT, by reason",
             count("io") == EXITS_OUT + 1 and count("cpuid") == 1 and count("hlt") == 1, str(reasons.keys()))
    pt.check("and by what each was about: 20 outs to the debug port and one in",
             details.get(("io", "debug out"), {}).get("n") == EXITS_OUT
             and details.get(("io", "debug in"), {}).get("n") == 1, str(details.keys()))
    pt.check("each exit but the last with the host's time after it, from the next entry",
             len(reasons["io"]["out"]) == EXITS_OUT + 1 and all(ns > 0 for ns in reasons["io"]["out"]),
             str(reasons.get("io")))
    pt.check("one vCPU, in its guest part of the time", len(vcpus) == 1
             and all(0 < v["guest_ns"] <= (v["last"] - v["first"]) for v in vcpus.values()), str(vcpus))
    slices = [e for e in chrome_of(dump) if e.get("ph") == "X" and e.get("cat") == "hv"]
    pt.check("and in Chrome's trace format: its vCPU's track, a slice each stretch in its guest and each exit out of it",
             len([e for e in slices if e["name"] == "guest"]) >= EXITS_OUT + 3
             and len([e for e in slices if e["name"] == "io debug out"]) >= EXITS_OUT - 1
             and all(e["dur"] >= 0 for e in slices), "%d slices" % len(slices))


def decode_smp(dump):
    """The `smp` guest's dump, decoded: the rings between its CPUs each
    paired with the next entry of the CPU rung, and CPU 0's halts."""
    recs, start = decoded(dump, "rings ")
    halts, timers, injects, rings, unpaired = decode.hv_wakes(recs, start or 0)
    paired = [ns for row in rings.values() for ns in row["to_entry"]]
    pt.check("decoded: the IPIs' rings each paired with its CPU's next entry, after it",
             len(paired) >= 4 and all(ns >= 0 for ns in paired), str(rings))
    pt.check("and CPU 0's halts and how they ended", len(halts["halted"]) >= 1
             and sum(halts["how"].values()) == len(halts["halted"]), str(halts))
    pt.check("and its one timer interrupt", sum(len(v) for v in timers.values()) == 1, str(timers))


def decode_disk(dump):
    """The disk phase's dump, decoded: hvboot's two reads each paired from
    the virtio disk to the image and back, in its four stretches."""
    recs, start = decoded(dump, "disk: ")
    d = decode.disk_requests(recs, start or 0)
    whole = [q for q in d["requests"] if q["complete"] is not None]
    pt.check("decoded: hvboot's two reads, each paired through every hand-off, nothing left over",
             len(whole) == 2 and len(d["requests"]) == 2 and d["stray"] == 0, str(d["requests"]))
    pt.check("the MBR goes to the device asynchronously, the hole completes in place",
             all(q["submit"] <= q["start"] <= q["done"] <= q["complete"] and q["ok"] == 1
                 and q["op"] == "read" for q in whole)
             and sorted((q["offset"], q["how"]) for q in whole) == [(0, "async"), (1024, "at_once")], str(whole))
    pt.check("no synchronous drain for a sector-sized MBR, ext4's commits read",
             not d["syncs"] and len(d["commits"]) >= 1,
             "%d syncs, %d commits" % (len(d["syncs"]), len(d["commits"])))
    slices = [e for e in chrome_of(dump) if e.get("ph") == "X" and e.get("cat") == "disk"]
    pt.check("Chrome's two disk slices keep both completion paths",
             sorted(e["args"].get("how") for e in slices) == ["async", "at_once"]
             and all(e["dur"] > 0 for e in slices), str(slices))


def disk_checks(on, boot, shown):
    """A guest disk's requests, traced: hvboot's reads of /disk.raw -- a
    disk of an MBR's signature and nothing else, which it reads its sectors
    of and gives up on -- each taken off the ring, picked up by the disk's
    task and completed in order. The initialized 512-byte MBR goes as a
    single device command. The hole is filled from zeros without I/O."""
    pt.check("trace on blk disk fs turns the disk path's events on", re.search(r"\b9 events on", on) is not None,
             on)
    pt.check("hvboot, given /disk.raw, reads it and finds nothing to boot",
             "cannot boot" in boot and "the guest powered itself off" in boot, boot)
    recs = trace_records(shown)
    submits = [f for e, f in recs if e == "blk_submit"]
    pt.check("blk_submit: hvboot's reads of its disk, vda, taken off the ring -- its MBR at 0 first",
             submits != [] and all(f.get("disk") == 0 and f.get("op") == "read" for f in submits)
             and submits[0].get("offset") == 0 and submits[0].get("len") == 512, shown)
    # Each request, slot by slot, through every stage in order: no stage of
    # it before the one before, every stage of it there, done well.
    order = ["blk_submit", "disk_start", "bio_submit", "bio_done", "disk_done", "blk_complete"]
    fast = ["blk_submit", "disk_start", "disk_done", "blk_complete"]
    seen = [e for e, f in recs if e in order or e == "image_sync"]
    pt.check("the MBR goes through the device and the hole needs no submission", seen == order + fast, shown)
    bios = [f for e, f in recs if e == "bio_submit"]
    completed = [f for e, f in recs if e == "bio_done"]
    pt.check("one sector read with its own successful completion",
             len(bios) == len(completed) == 1 and bios[0]["count"] == 1 and bios[0]["write"] == 0
             and completed[0]["ok"] == 1 and completed[0]["refused"] == 0
             and all(bios[0][k] == completed[0][k] for k in ("entry", "buffer")), shown)
    vcpu = {f.get("pid") for f in submits}
    task = {f.get("pid") for e, f in recs if e in ("disk_start", "disk_done", "image_sync")}
    pt.check("the disk's records its own task's, not the vCPU's", len(task) == 1 and not (task & vcpu), shown)
    done = [f for e, f in recs if e == "disk_done"]
    pt.check("disk_done: one asynchronous request, then the zero-filled read",
             [(f.get("how"), f.get("ok")) for f in done] == [("async", 1), ("at_once", 1)], shown)
    completes = [f for e, f in recs if e == "blk_complete"]
    pt.check("blk_complete: each given back well, from the slot it went out in",
             [(f.get("slot"), f.get("offset")) for f in completes] == [(f.get("slot"), f.get("offset")) for f in submits]
             and all(f.get("ok") == 1 for f in completes), shown)
    commits = [f for e, f in recs if e == "ext4_commit"]
    pt.check("ext4_commit: the file written committed through the journal by the sync, its transactions in one "
             "group, each commit with its blocks and its time",
             commits != [] and any(f.get("why") == "sync" and f.get("txns", 0) >= 1 for f in commits)
             and all(f.get("ok") == 1 and f.get("blocks", 0) > 0 and f.get("ns", 0) > 0 for f in commits),
             shown)


def wait_done(log, timeout):
    """Wait for the script's last command to have printed (`RC_DONE`)."""
    end = time.time() + timeout
    while time.time() < end:
        if RC_DONE.search(open(log, errors="replace").read()):
            return True
        time.sleep(0.5)
    return False


def guest_report(text, name):
    """What `hv run` said about one guest: from its first line to its verdict."""
    m = re.search(r"^hv: guest %s -- .*?^hv: guest %s .*?$" % (name, name), text, re.M | re.S)
    return m.group(0) if m else ""


# Under VT-x with APIC virtualization (`hv info`): CR8 is the virtual APIC's
# VTPR, never an exit, and an x2APIC guest's interrupts are the CPU's to
# deliver and its EOIs the CPU's to take -- but for the three level-triggered
# ones, which it stops the guest after, for the IO-APIC.
GUESTS_APICV = {
    "tpr": [r"wrote 15 to its CR8 and read it back, the CPU keeping it in the virtual APIC's VTPR, and the "
            r"host's CR8 is still 0"],
    "apicv": [GUESTS["apicv"][0].replace("the host injected all six",
                                         "the CPU delivered all six itself and took their EOIs, stopping the guest "
                                         "after the three level-triggered ones for the IO-APIC"),
              GUESTS["apicv"][1]],
}


# And with posted interrupts too (`hv info`): another CPU's IPIs taken by the
# first in its guest, each notified, the first leaving its guest a handful of
# times rather than once an IPI.
GUESTS_POSTED = {
    "posted": [r"the first CPU took all 1000 of the second's IPIs while it spun, each posted and \d+ notified -- "
               r"taken in its guest, which it left \d+ times",
               r"posted\s+1000 interrupts posted for a CPU to take in its guest"],
}


def check_all_guests(text, cpu, backend, apicv, posted):
    """`hv run all <cpu>`: every guest ran there and did what it was told."""
    guests = dict(GUESTS)
    if backend == "vmx":
        guests.update(GUESTS_VMX)
    if apicv:
        guests.update(GUESTS_APICV)
    if posted:
        guests.update(GUESTS_POSTED)
    m = re.search(r"^hv: (\d+) of (\d+) guests ok$", text, re.M)
    pt.check("every built-in guest does what it was told on cpu %d" % cpu,
             m is not None and m.group(1) == m.group(2) and int(m.group(2)) >= len(guests), text)
    for name, patterns in guests.items():
        report = guest_report(text, name)
        good = ("hv: guest %s ok" % name) in report and all(re.search(p, report) for p in patterns)
        if name in ("smp", "posted"):
            # Its first CPU there, its second on another CPU of its own.
            good = good and re.search(r"ran on\s+cpu %d and (?!%d,)\d+," % (cpu, cpu), report) is not None
        elif name in ("avx", "pkru"):
            # Both its CPUs there.
            good = good and re.search(r"ran on\s+cpu %d and cpu %d," % (cpu, cpu), report) is not None
        elif name == "kgs":
            # Its first CPU there; its second never started.
            good = good and re.search(r"ran on\s+cpu %d and \(cpu 1 never entered\)," % cpu, report) is not None
        elif name != "refused":
            good = good and re.search(r"ran on\s+cpu %d," % cpu, report) is not None
        pt.check("  %s, on cpu %d" % (name, cpu), good, report or text)


def check_offers(info, text, cpu):
    """The tscaux guest was offered RDTSCP, RDPID and INVPCID as `hv info`
    says they run in a guest -- which its own check holds the instructions
    to."""
    said = [m.group(1) if m else None for m in
            (re.search(r"%s in a guest\s+(yes|no)" % name, info) for name in ("RDTSCP", "RDPID", "INVPCID"))]
    report = guest_report(text, "tscaux")
    m = re.search(r"RDTSCP (yes|no), RDPID (yes|no), INVPCID (yes|no), as its CPUID said", report)
    pt.check("  tscaux on cpu %d offered RDTSCP, RDPID and INVPCID as hv info says they run (%s)"
             % (cpu, ", ".join(str(s) for s in said)),
             m is not None and list(m.groups()) == said, report or text)


def check_pkru(info, text, cpu):
    """The pkru guest was offered PKU exactly where `hv info` says a guest's
    PKRU is switched."""
    pku = re.search(r"PKU in a guest\s+yes", info) is not None
    report = guest_report(text, "pkru")
    offered = "PKU offered, OSPKE" in report
    pt.check("  pkru on cpu %d offered PKU %s, as hv info says" % (cpu, "yes" if pku else "no"),
             offered == pku and ("no PKU offered" in report) != pku, report or text)


def check_controls(info, text, cpu):
    """The spec guest was offered speculation controls exactly where `hv
    info` says a guest has them of its own -- on a CPU that has them, which
    QEMU's TCG does not -- and asked for its IBPBs where it has IBPB."""
    spec_ctrl = re.search(r"SPEC_CTRL in a guest\s+yes", info) is not None
    ibpb = re.search(r"IBPB in a guest\s+yes", info) is not None
    report = guest_report(text, "spec")
    m = re.search(r"SPEC_CTRL (0x[0-9a-f]+) and PRED_CMD (0x[0-9a-f]+) offered", report)
    offered = (m is not None and int(m.group(1), 16) != 0, m is not None and int(m.group(2), 16) != 0)
    asked = re.search(r"\b([03]) IBPBs asked each", report)
    good = offered == (spec_ctrl, ibpb) and (asked is None or (asked.group(1) == "3") == ibpb)
    pt.check("  spec on cpu %d offered SPEC_CTRL %s and IBPB %s, as hv info says a guest has them"
             % (cpu, "yes" if spec_ctrl else "no", "yes" if ibpb else "no"), good, report or text)


# What a guest is offered of the features a CPU may have and the hypervisor
# may withhold -- PKU, RDTSCP, RDPID, INVPCID, the speculation controls --
# is decided, said by `hv info` and expected by the guests' checks all from
# the same few functions, which agreeing among themselves hold nothing to
# the CPU: a change that stopped offering one would have its guest pass its
# reduced branch, saying the CPU had none. So what a machine must offer is
# said here, from outside: QEMU's TCG `-cpu max` -- the gate's -- offers
# PKU, RDTSCP and RDPID, and a run on silicon names its own (`--expect`:
# the EX44 all five, the AX41 SPEC_CTRL and IBPB). Each guest's sentence
# says, besides, what the CPU's own CPUID has.
TCG_OFFERS = {"pku", "rdtscp", "rdpid"}
OFFER_NAMES = {"pku": "PKU", "rdtscp": "RDTSCP", "rdpid": "RDPID", "invpcid": "INVPCID", "spec": "SPEC_CTRL",
               "ibpb": "IBPB"}


def x86_checks(ran, script, digest, grown, raw, local, expect=frozenset()):
    if not pt.check("every line of the script ran", [c for c, _ in ran] == script,
                    "\n".join(c for c, _ in ran)):
        return
    out = [text for _, text in ran]

    pt.check("the module loads", "hv loaded at" in out[0], out[0])

    info = out[1]
    backend = "vmx" if "Intel VT-x" in info else "svm"
    pt.check("the CPU has an extension a guest can run under",
             re.search(r"^hv: .* -- ready$", info, re.M) is not None, info)
    pt.check("with nested paging, which is what makes a guest's memory the CPU's",
             re.search(r"(nested paging|extended page tables)\s+yes", info) is not None, info)
    pt.check("and AVX for a guest, its YMM registers and XCR0 switched with it",
             re.search(r"AVX in a guest\s+yes", info) is not None, info)
    pt.check("and RDTSCP, its TSC_AUX switched with it -- every CPU this runs on has it",
             re.search(r"RDTSCP in a guest\s+yes", info) is not None, info)
    for name in sorted(expect):
        label = OFFER_NAMES[name]
        pt.check("and %s for a guest, as this machine's CPU has it" % label,
                 re.search(r"%s in a guest\s+yes" % label, info) is not None, info)

    pt.check("it is off for every CPU to begin with",
             "on for cpu none of %s" % ALL_CPUS in out[2], out[2])
    pt.check("and a guest is not run where it is off",
             re.search(r"^hv: guest hypercall not run -- the extension is not on for cpu \d+", out[3], re.M)
             is not None, out[3])

    pt.check("hv on <cpu> turns it on for that CPU", "turned on for cpu 1" in out[4], out[4])
    pt.check("and for no other", "on for cpu 1 of %s" % ALL_CPUS in out[5], out[5])
    pt.check("a guest bound to that CPU runs there",
             "hv: guest hypercall ok" in out[6] and re.search(r"ran on\s+cpu 1,", out[6]) is not None, out[6])
    pt.check("and a guest bound to another is not run",
             "hv: guest hypercall not run -- the extension is not on for cpu 2" in out[7], out[7])

    pt.check("hv off turns it off again", "turned off for cpu 1" in out[8], out[8])
    pt.check("and the CPU says so", "on for cpu none of %s" % ALL_CPUS in out[9], out[9])

    pt.check("hv on turns it on for every CPU",
             "turned on for cpu %s" % ALL_CPUS in out[10], out[10])
    pt.check("and every CPU says so",
             "on for cpu %s of %s" % (ALL_CPUS, ALL_CPUS) in out[11], out[11])

    apicv = re.search(r"APIC virtualization\s+yes", info) is not None
    posted = re.search(r"posted interrupts\s+yes", info) is not None
    print("APIC virtualization: %s, posted interrupts: %s" % ("yes" if apicv else "no", "yes" if posted else "no"))
    check_all_guests(out[12], 0, backend, apicv, posted)
    check_all_guests(out[13], CPUS - 1, backend, apicv, posted)
    check_offers(info, out[12], 0)
    check_offers(info, out[13], CPUS - 1)
    check_controls(info, out[12], 0)
    check_controls(info, out[13], CPUS - 1)
    check_pkru(info, out[12], 0)
    check_pkru(info, out[13], CPUS - 1)
    pt.check("no guest failed", "FAILED" not in out[12] + out[13], out[12] + out[13])

    # Every guest above ran a VM of its own on CPU 0 and on CPU 3 -- after
    # another guest's there: an IBPB between each two where the CPU has
    # one (`hv::spec`) -- the one after every exit, on an AMD CPU a guest
    # could otherwise steer the host's branches or returns on (BTI,
    # Retbleed, SRSO): Zen 2 under KVM on the AX41 -- and a count of them
    # either way, under both extensions.
    m = re.search(r"guests switched on a CPU (\d+) times(, an IBPB between each two \((\d+) issued\)"
                  r"|; an IBPB after every exit, (\d+) issued, is between each two)?", out[14])
    switches = int(m.group(1)) if m else 0
    pt.check("the guests switched on a CPU at least twice a guest, each switch counted",
             switches >= 2 * len(GUESTS), out[14])
    pt.check("and each with an IBPB where the CPU has one",
             m is not None and (m.group(3) is None and m.group(4) is None and "has no IBPB" in out[14]
                                or m.group(3) is not None and int(m.group(3)) == switches
                                or m.group(4) is not None and int(m.group(4)) >= switches), out[14])
    # Read back from every CPU's register, where `hv on` set one: what it
    # set is still there after the guests.
    pt.check("and every CPU's IA32_SPEC_CTRL is what the host runs with there: what hv on set kept, no guest's "
             "bits left over it", "IA32_SPEC_CTRL on cpu" not in out[14], out[14])

    pt.check("a second insmod is refused", "loaded at" not in out[15], out[15])
    pt.check("a CPU that does not exist is refused", "is not a CPU" in out[16], out[16])
    pt.check("and a word that is not a subcommand", "no such thing" in out[17], out[17])
    pt.check("and a guest that does not exist", "run which guest?" in out[18], out[18])

    pt.check("rmmod with it on for every CPU unloads", "hv unloaded" in out[19], out[19])

    # The one that the rest of them are for: this load asks every CPU what it
    # has, and it has to be nothing -- after every guest above has run.
    pt.check("loading it again finds it off for every CPU", "hv loaded at" in out[20], out[20])
    pt.check("and nothing was left on by the unload before it",
             "on for cpu none of %s" % ALL_CPUS in out[21], out[21])
    pt.check("with no vms= the vms are kept in /vms",
             re.search(r"^hv: vms kept in /vms$", out[21], re.M) is not None, out[21])
    pt.check("and with no stop_secs= an unload gives the guests 120 s to turn themselves off",
             re.search(r"^hv: an unload -- rmmod, nos's poweroff or reboot -- presses the guests' power buttons "
                       r"and gives them 120 s to turn themselves off$", out[21], re.M) is not None, out[21])
    pt.check("it unloads again", "hv unloaded" in out[22], out[22])

    # Its parameters, vms= and stop_secs=: a word it has not got, a path
    # that is no folder's and a time past the most refuse the load, each
    # said; a folder is kept, its slash let go, and a time is said.
    pt.check("a parameter hv has not got refuses the load",
             '"vmz" is not a parameter of hv\'s' in out[23] and "loaded at" not in out[23], out[23])
    pt.check("and so does vms= with no absolute path",
             "vms=data is not an absolute path" in out[24] and "loaded at" not in out[24], out[24])
    pt.check("and so does stop_secs= past 600",
             "stop_secs=601 is not a number of seconds 0..600" in out[25] and "loaded at" not in out[25], out[25])
    pt.check("vms=<folder> and stop_secs=N load", "hv loaded at" in out[26], out[26])
    pt.check("and hv says where the vms are kept", "vms kept in /data/vms, as insmod was told" in out[27], out[27])
    pt.check("and what an unload gives the guests",
             "presses the guests' power buttons and gives them 7 s to turn themselves off, as insmod was told"
             in out[27], out[27])
    pt.check("and hv vms looks there", "no /data/vms" in out[28], out[28])
    pt.check("it unloads", "hv unloaded" in out[29], out[29])
    pt.check("and leaves no module behind", "no modules loaded" in out[30], out[30])

    # What the module traced: not on the serial console, because the shell
    # suppresses trace output there once it starts, so the script asks dmesg.
    logged = out[31]
    pt.check("the kernel log says the extension went off for every CPU on the unload",
             "extension off for cpu mask %s" % ALL_MASK in logged, logged)
    pt.check("and nothing warned", "WARNING" not in logged, logged)

    # A PVH image: hvboot, at its 32-bit entry with paging off, reads the
    # start info hv laid out -- its RAM and the command line, hv's TSC rate
    # after the VM's own words -- finds no disk, says so, and turns the
    # guest off through its ACPI, which is what ends the VM.
    for i, what in ((34, "of one CPU"), (35, "of two CPUs")):
        pvh = out[i]
        pt.check("a PVH image boots, %s: hvboot, at its 32-bit entry, reads the start info hv laid out" % what,
                 re.search(r'hvboot: started by PVH: 6\d MiB of RAM, its command line "hvboot\.verbose', pvh)
                 is not None, pvh)
        pt.check("and, given no disk, says so and turns the guest off by its ACPI",
                 "hvboot: cannot boot: no virtio disk" in pvh and "the guest powered itself off" in pvh, pvh)
    uefi = out[36:36 + len(UEFI)]
    pt.check("CloudHv is made a firmware Hyper-V VM in its vm.toml",
             'kernel = "/lib/CLOUDHV.fd"' in uefi[1] and "firmware = true" in uefi[1]
             and "hyperv = true" in uefi[1], uefi[1])
    for i, what in ((3, "its Boot Manager prompt"), (5, "the boot-device menu"), (7, "the UEFI Shell")):
        pt.check("CloudHv reaches " + what, "printed" in uefi[i] and "has not printed" not in uefi[i], uefi[i])
    pt.check("the UEFI Shell executes a command typed through hv exec",
             re.search(r"(?:^|\n)HV-UEFI-OK\r?$", uefi[8], re.M) is not None and "no prompt" not in uefi[8], uefi[8])
    pt.check("a running firmware VM is saved and restored",
             "saved into" in uefi[9] and "restored from" in uefi[10], uefi[9] + uefi[10])
    pt.check("and its restored UEFI Shell answers again",
             "printed" in uefi[12] and "has not printed" not in uefi[12]
             and re.search(r"(?:^|\n)HV-UEFI-RESTORED\r?$", uefi[13], re.M) is not None
             and "no prompt" not in uefi[13], uefi[12] + uefi[13])
    pt.check("and the firmware VM stops and is deleted",
             "stopped -- on request" in uefi[-2] and "deleted" in uefi[-1], uefi[-2] + uefi[-1])

    models = out[36 + len(UEFI):36 + len(UEFI) + len(CPU_MODELS)]
    pt.check("the server CPU models are listed",
             all(name in models[0] for name in ("IvyBridge", "Skylake-Server", "IceLake-Server", "SapphireRapids",
                                                "EPYC-Milan", "EPYC-Genoa")), models[0])
    pt.check("a masked host CPU is available", "model=host available" in models[1]
             and all(key + "=off" in models[1] for key in ("avx2", "avx512", "amx", "aes", "sha")), models[1])
    pt.check("AMX outside the model or without AVX-512 is refused",
             "model has no AMX" in models[2] and "requires avx512=on" in models[3], models[2] + models[3])
    pt.check("the removed simd option is refused", "not an option" in models[4], models[4])
    pt.check("hv create keeps the model, pinning and disabled features",
             'model = "host"' in models[6] and "cpu = 0" in models[6]
             and all(key + " = false" in models[6] for key in ("avx2", "avx512", "amx", "aes", "sha")),
             models[5] + models[6])
    pt.check("the masked folder is removed", "deleted" in models[7], models[7])
    for name, result in zip(("avx512", "amx"), models[8:10]):
        reported = re.search(r"^\s*%s\s+(yes|no)\b" % name, info, re.M)
        if reported and reported.group(1) == "yes":
            ok = "model=host available" in result and "avx512=on" in result
            ok = ok and ("amx=on" if name == "amx" else "amx=off") in result
        else:
            ok = reported is not None and "requires %s support" % name in result
        pt.check("host %s admission agrees with hv info" % name, ok, result or info)

    pt.check("Ivy Bridge cannot request AVX2", "IvyBridge has no AVX2" in models[10], models[10])
    after_uefi = 36 + len(UEFI) + len(CPU_MODELS)
    pt.check("and hv unloads after it", "hv unloaded" in out[after_uefi], out[after_uefi])

    pt.check("hv loads for hv convert", "hv loaded at" in out[after_uefi + 1], out[after_uefi + 1])
    convert_checks(out[after_uefi + 2:after_uefi + 2 + len(CONVERT)], digest)
    at = after_uefi + 2 + len(CONVERT)
    # Of what is left: the creates, then `rmmod hv`, TRACE and `RC_LAST`.
    created = len(script) - 2 - len(TRACE) - at
    create_checks(out[at:at + created], grown, raw, local)
    pt.check("and unloads after it", "hv unloaded" in out[at + created], out[at + created])
    at += created + 1
    trace_checks(out[at:at + len(TRACE)])


def arm64(args):
    """The arm64 boot has a remote shell on its command line, so the checks
    run one command at a time rather than from a script."""
    tmp = tempfile.mkdtemp(prefix="nos-hv-")
    log = os.path.join(tmp, "serial.log")
    image, digest = rootfs(tmp, "aarch64")

    hvf = platform.system() == "Darwin" and platform.machine() == "arm64" and not args.tcg
    accel = ["-accel", "hvf", "-cpu", "host"] if hvf else ["-accel", "tcg", "-cpu", "cortex-a72"]
    argv = ["qemu-system-aarch64", "-M", "virt,gic-version=3", "-smp", str(CPUS),
            "-m", "1024"] + accel + [
        "-kernel", os.path.join(ROOT, "nos-arm64.img"),
        "-append", "root=auto udpshell=%d" % SHELL_PORT,
        "-global", "virtio-mmio.force-legacy=false",
        "-drive", "file=%s,format=raw,id=hd0,if=none" % image,
        "-device", "virtio-blk-device,drive=hd0",
        "-device", "virtio-net-device,netdev=net0",
        "-netdev", "user,id=net0,hostfwd=udp::%d-:%d" % (SHELL_PORT, SHELL_PORT),
        "-serial", "file:" + log, "-display", "none"]

    p = subprocess.Popen(argv, cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        if not pt.check("boots", pt.wait_log(log, "boot: complete", 120 if hvf else 300)):
            return
        sh = pt.Shell()
        refused = sh.run("insmod /hv.ko vms=/data/vms")
        pt.check("given a parameter, the module refuses the load -- it takes none here",
                 "takes none" in refused and "loaded at" not in refused, refused)
        pt.check("the module loads", "hv loaded at" in sh.run("insmod /hv.ko"))

        info = sh.run("hv info")
        pt.check("and says a guest cannot run here", "not implemented" in info, info)
        pt.check("naming the exception level it is at", re.search(r"running at\s+EL1", info) is not None, info)
        pt.check("and what stage-2 would translate into",
                 re.search(r"stage-2 output\s+\d+ bits", info) is not None, info)

        status = sh.run("hv")
        pt.check("its status says the same", "no guest can run here" in status, status)
        on = sh.run("hv on")
        pt.check("hv on is refused rather than attempted", "cannot turn it on" in on, on)
        guests = sh.run("hv run all")
        pt.check("and so is hv run", "no guest can run here" in guests, guests)
        # What needs no guest runs here as on x86-64: a disk made of an image.
        convert_checks([sh.run(cmd) for cmd in CONVERT], digest)

        pt.check("it unloads", "hv unloaded" in sh.run("rmmod hv"))
        pt.check("and leaves no module behind", "no modules loaded" in sh.run("lsmod"))
    finally:
        pt.kill(p)
        if args.keep:
            print("log at " + log)
        else:
            shutil.rmtree(tmp, ignore_errors=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--arch", choices=("x86_64", "aarch64"), default="x86_64")
    ap.add_argument("--tcg", action="store_true", help="do not use KVM or HVF")
    ap.add_argument("--keep", action="store_true", help="keep the serial log")
    ap.add_argument("--expect", type=lambda v: [w for w in v.split(",") if w], default=[],
                    help="features this machine's CPU has that a guest must be offered, comma-separated: "
                         + ", ".join(sorted(OFFER_NAMES)) + " (QEMU's TCG -cpu max: %s, always)"
                         % ", ".join(sorted(TCG_OFFERS)))
    args = ap.parse_args()
    unknown = [w for w in args.expect if w not in OFFER_NAMES]
    if unknown:
        sys.exit("hv-test: --expect takes %s, not %s" % (", ".join(sorted(OFFER_NAMES)), ", ".join(unknown)))

    if args.arch == "x86_64":
        x86(args)
    else:
        arm64(args)

    print()
    if pt.failures:
        print("FAILED: " + ", ".join(pt.failures))
        return 1
    print("hv-test: OK (%s)" % args.arch)
    return 0


if __name__ == "__main__":
    sys.exit(main())
