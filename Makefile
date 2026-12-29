ARCH ?= x86_64
# The release name: the tag HEAD sits exactly on, or "dev" when it sits
# between tags. Overridable, and separate from GIT_DESC below -- one says
# which release this claims to be, the other says exactly what was compiled.
GIT_TAG = $(shell git describe --tags --exact-match 2>/dev/null)
VERSION ?= $(if $(GIT_TAG),$(GIT_TAG),dev)

# The commit the kernel was built from, and whether the tree had uncommitted
# changes at the time. Both are recomputed on every invocation of make; the
# generated header below is only rewritten when the answer changes, so a build
# from an unchanged tree still rebuilds nothing.
GIT_REV = $(shell git rev-parse --short HEAD 2>/dev/null || echo unknown)
# Tracked files only: an untracked stray in the tree is not a change to what
# was built, and treating it as one would mark almost every build dirty.
GIT_DIRTY = $(shell git status --porcelain -uno 2>/dev/null | head -1 | grep -q . && echo -dirty)
# Overridable, and lazily evaluated so that an override does not even run git:
# the Docker builder image has no git in it, so scripts/build-iso-docker.sh
# works this out on the host and passes it in.
GIT_DESC ?= $(GIT_REV)$(GIT_DIRTY)
# UBSAN=1: the kernel's C++ built with clang's undefined-behaviour sanitizer,
# the handlers in src/base/kernel/ubsan.cpp (docs/build.md). A flavour of its
# own: its objects live apart, so switching keeps the other's, and the final
# images -- named alike in both -- are relinked on a switch (the flavour
# stamp below), so a plain build never ships an instrumented kernel made
# earlier, or the other way round.
UBSAN ?=
# RUSTUB=1: the other half, the Rust one. rustc has no UBSan, but core checks
# the preconditions of its own unsafe operations (-Zub-checks, which follows
# -Cdebug-assertions) -- an unaligned or null pointer in ptr::read/write,
# overlapping copy_nonoverlapping, a bad slice::from_raw_parts, get_unchecked
# past the end, unreachable_unchecked -- and -Coverflow-checks catches
# arithmetic that wraps where it was not meant to. A failed check is a panic
# through the kernel's #[panic_handler], which is what UBSAN=1's first report
# is too. -Z build-std puts the checks inside core as well as our crates.
RUSTUB ?=
RUST_UB_CFG = $(if $(filter 1,$(RUSTUB)),--config profile.release.debug-assertions=true --config profile.release.overflow-checks=true)
# The two are independent, and the stamp below names the pair: the C++ objects
# of an instrumented build live apart (OUT), the Rust staticlib and the modules
# do not, so a switch of either has to rebuild them (see $(RUST_LIB) and the
# .ko rule) and relink the image.
# Hardware qualification builds. Ordinary images admit AVX2 and NEON only.
SIMD_WIDE ?=
FLAVOR = $(if $(filter 1,$(UBSAN)),ubsan,plain)$(if $(filter 1,$(RUSTUB)),+rustub)$(if $(filter avx512 amx,$(SIMD_WIDE)),+$(SIMD_WIDE))
OUT = out/$(ARCH)$(if $(filter 1,$(UBSAN)),-ubsan)

# Per-arch toolchain and flags. x86_64 flags are the historical ones (order
# preserved: -mcmodel=kernel then -mcmodel=large, large wins) plus -mno-80387.
# With SSE off, floating point inside a function silently falls back to the
# x87, whose registers the context switch saves no more than the XMM ones --
# two tasks using it would share one register stack. Without the x87 it
# becomes calls to the soft-float helpers the Rust staticlib's
# compiler_builtins links anyway, which touch no FP state at all: what arm64's
# -mgeneral-regs-only already made of it.
TARGET_x86_64 = x86_64-none-elf
ARCH_CXXFLAGS_x86_64 = -mno-sse -mno-80387 -mcmodel=kernel -mcmodel=large -mno-red-zone
LD_x86_64 = ld
NM_x86_64 = nm
RUST_TARGET_x86_64 = x86_64-unknown-none
LDSCRIPT_x86_64 = build/linker-x86_64.ld
KERNEL_x86_64 = kernel64.elf

TARGET_aarch64 = aarch64-none-elf
ARCH_CXXFLAGS_aarch64 = -mgeneral-regs-only -mno-outline-atomics
LD_aarch64 = ld.lld
NM_aarch64 = llvm-nm
RUST_TARGET_aarch64 = aarch64-unknown-none-softfloat
LDSCRIPT_aarch64 = build/linker-arm64.ld
KERNEL_aarch64 = kernel-arm64.elf
OBJCOPY = llvm-objcopy
# Rust's v0 names nm leaves mangled: those of the functions LLVM gave a suffix
# of its own (`.llvm.<n>`: made visible across a crate's codegen units), which
# GNU nm's demangler does not take -- llvm-nm's takes them, and writes the
# suffix after the name as " (.llvm.<n>)". The symbol tables cut the suffix
# either way and demangle what is left with this, so that a backtrace, a
# profile and memsites name them as the rest, on either architecture alike.
CXXFILT = llvm-cxxfilt
# The kernel and every module, as each is linked, held to using no vector,
# x87 or MMX register outside the code the kernel lends them to -- the crypto
# crate's CRYPTOGAMS assembly, in a SIMD section (src/base/kernel/simd.h):
# what once made SSE fault at run time, before the vector unit was turned
# on for the sections, fails the link now (scripts/check-simd.py).
SIMD_CHECK = python3 scripts/check-simd.py

TARGET = $(TARGET_$(ARCH))
LD = $(LD_$(ARCH))
NM = $(NM_$(ARCH))
RUST_TARGET = $(RUST_TARGET_$(ARCH))
LDSCRIPT = $(LDSCRIPT_$(ARCH))
KERNEL = $(KERNEL_$(ARCH))

CPPFLAGS = -I$(CURDIR)/src/base -I$(CURDIR)/src/base/lib -I$(OUT)
CXXFLAGS = --target=$(TARGET) -std=c++20 -g3 -ggdb3 -fno-exceptions -fno-rtti -ffreestanding -nostdlib -fno-builtin -fno-omit-frame-pointer -Wall -Wextra -Wformat=2 -Werror $(ARCH_CXXFLAGS_$(ARCH)) -DKERNEL_VERSION=\"$(VERSION)\"
# Optimised. Until 2026-10 the C++ had no -O at all, so clang's -O0; the
# rest keeps what a stack walk needs whatever the optimiser does -- every
# frame on the frame-pointer chain:
#   -mno-omit-leaf-frame-pointer   a leaf the profiler interrupts still has a
#                                  frame, so its caller is in the sample
#   -fno-optimize-sibling-calls    a tail call does not replace the caller's
#                                  frame, so the caller is in a backtrace
# and drops two optimisations a kernel's code is not written for:
#   -fno-strict-aliasing           the heap's headers, a pool's pages, the
#                                  page tables are all raw memory read through
#                                  the struct of the moment
#   -fno-delete-null-pointer-checks  a null check after a dereference stays,
#                                  to report what it catches
# Signed overflow stays undefined (no -fwrapv): UBSAN=1 builds report it.
CXX_OPT = -O2 -mno-omit-leaf-frame-pointer -fno-optimize-sibling-calls -fno-strict-aliasing \
    -fno-delete-null-pointer-checks
CXXFLAGS += $(CXX_OPT)
# `function` checks an indirect call against a signature put in front of
# every function, which the Rust and assembly callees here do not have;
# `vptr` needs RTTI.
UBSAN_CXXFLAGS = -fsanitize=undefined -fno-sanitize=function,vptr -DNOS_UBSAN=1
CXXFLAGS += $(if $(filter 1,$(UBSAN)),$(UBSAN_CXXFLAGS))
LDFLAGS = -nostdlib -z max-page-size=4096
CC = clang
CXX = clang -x c++
ASM = nasm
AR = ar
MKRESCUE ?= $(shell which grub2-mkrescue grub-mkrescue 2> /dev/null | head -n1)

CXX_SRC_x86_64 =   \
    src/base/arch/x86_64/grub.cpp    \
    src/base/arch/x86_64/microcode.cpp \
    src/base/arch/x86_64/microcode_file.cpp \
    src/base/arch/x86_64/cpu_start.cpp \
    src/base/arch/x86_64/pci_x86.cpp \
    src/base/arch/x86_64/hal_x86.cpp \
    src/base/arch/x86_64/hal_random.cpp \
    src/base/arch/x86_64/simd_x86.cpp \
    src/base/arch/x86_64/builtin_pt.cpp \
    src/base/drivers/serial.cpp  \
    src/base/arch/x86_64/pic.cpp \
    src/base/drivers/pit.cpp \
    src/base/drivers/hpet.cpp \
    src/base/drivers/8042.cpp    \
    src/base/drivers/acpi.cpp    \
    src/base/arch/x86_64/lapic.cpp   \
	src/base/arch/x86_64/pmu.cpp	\
	src/base/arch/x86_64/percpu.cpp	\
    src/base/arch/x86_64/ioapic.cpp  \
    src/base/arch/x86_64/vtd.cpp  \
    src/base/drivers/vga.cpp \
    src/base/drivers/font8x16.cpp \
    src/base/drivers/fb_console.cpp \
    src/base/drivers/screen.cpp \
    src/base/drivers/pci.cpp \
    src/base/drivers/msix.cpp \
    src/base/drivers/msi.cpp \
    src/base/drivers/rtc.cpp \
    src/base/kernel/icxxabi.cpp    \
    src/base/kernel/interrupt.cpp   \
    src/base/kernel/interrupt_stats.cpp \
    src/base/kernel/task.cpp \
    src/base/kernel/task_stdio.cpp \
    src/base/kernel/test.cpp \
    src/base/kernel/main.cpp \
    src/base/kernel/klog.cpp \
    src/base/kernel/trace_ring.cpp \
    src/base/kernel/tracepoint.cpp \
    src/base/kernel/trace_window.cpp \
    src/base/kernel/timer.cpp    \
    src/base/kernel/panic.cpp    \
    src/base/kernel/ubsan.cpp \
    src/base/kernel/debug.cpp    \
    src/base/kernel/atomic.cpp   \
    src/base/arch/x86_64/gdt.cpp  \
    src/base/arch/x86_64/gdt_descriptor.cpp   \
    src/base/arch/x86_64/idt_descriptor.cpp   \
    src/base/arch/x86_64/idt.cpp  \
    src/base/kernel/cpu.cpp  \
    src/base/kernel/cmd.cpp  \
    src/base/kernel/line_editor.cpp \
    src/base/kernel/input.cpp \
    src/base/kernel/mutex.cpp \
    src/base/kernel/wait_group.cpp \
    src/base/kernel/event.cpp \
    src/base/kernel/softirq.cpp \
    src/base/kernel/simd.cpp \
    src/base/kernel/irq_balance.cpp \
    src/base/arch/x86_64/exception.cpp    \
    src/base/kernel/dmesg.cpp    \
    src/base/kernel/sched.cpp    \
    src/base/kernel/eevdf.cpp    \
    src/base/kernel/numa.cpp    \
    src/base/kernel/preempt.cpp  \
    src/base/kernel/time.cpp \
    src/base/arch/x86_64/tsc.cpp \
    src/base/kernel/spin_lock.cpp \
    src/base/kernel/watchdog.cpp \
    src/base/kernel/object_table.cpp \
    src/base/kernel/parameters.cpp \
    src/base/kernel/raw_spin_lock.cpp \
    src/base/kernel/profiler.cpp \
    src/base/kernel/raw_rw_spin_lock.cpp \
    src/base/kernel/rw_mutex.cpp \
    src/base/kernel/stack_trace.cpp \
    src/base/kernel/stack_probe.cpp \
    src/base/kernel/symtab.cpp \
    src/base/kernel/memsites.cpp \
    src/base/kernel/pass1_tables.cpp \
    src/base/kernel/rust_ffi.cpp \
    src/base/kernel/module.cpp \
    src/base/lib/stdlib.cpp  \
    src/base/lib/format.cpp \
    src/base/lib/bitmap.cpp \
    src/base/lib/grub_env.cpp \
    src/base/lib/list_entry.cpp  \
    src/base/lib/error.cpp   \
    src/base/mm/memory_map.cpp   \
    src/base/mm/new.cpp  \
    src/base/mm/allocator.cpp   \
    src/base/mm/heap_usage.cpp   \
    src/base/mm/alloc_sites.cpp \
    src/base/mm/page_allocator.cpp  \
    src/base/mm/va_allocator.cpp \
    src/base/mm/pool.cpp    \
    src/base/mm/page_table.cpp \
    src/base/mm/page_zeroer.cpp \
    src/base/mm/block_allocator.cpp \

CXX_SRC_aarch64 = \
    src/base/arch/arm64/main_arm64.cpp \
    src/base/arch/arm64/fdt.cpp \
    src/base/arch/arm64/board.cpp \
    src/base/arch/arm64/pl011.cpp \
    src/base/arch/arm64/stdlib_c.cpp \
    src/base/arch/arm64/cpu_arm64.cpp \
    src/base/arch/arm64/cpu_start_arm64.cpp \
    src/base/arch/arm64/hal_arm64.cpp \
    src/base/arch/arm64/hal_random.cpp \
    src/base/arch/arm64/simd_arm64.cpp \
    src/base/arch/arm64/time_arm64.cpp \
    src/base/arch/arm64/builtin_pt.cpp \
    src/base/arch/arm64/gicv3.cpp \
    src/base/arch/arm64/exception_arm64.cpp \
    src/base/arch/arm64/interrupt_arm64.cpp \
    src/base/arch/arm64/generic_timer.cpp \
    src/base/arch/arm64/pci_ecam.cpp \
    src/base/arch/arm64/its.cpp \
    src/base/arch/arm64/msix_its.cpp \
    src/base/drivers/msi.cpp \
    src/base/arch/arm64/x86_driver_stubs.cpp \
    src/base/drivers/pci.cpp \
    src/base/kernel/icxxabi.cpp \
    src/base/kernel/klog.cpp \
    src/base/kernel/trace_ring.cpp \
    src/base/kernel/tracepoint.cpp \
    src/base/kernel/trace_window.cpp \
    src/base/kernel/dmesg.cpp \
    src/base/kernel/panic.cpp \
    src/base/kernel/ubsan.cpp \
    src/base/kernel/debug.cpp \
    src/base/kernel/stack_trace.cpp \
    src/base/kernel/stack_probe.cpp \
    src/base/kernel/symtab.cpp \
    src/base/kernel/memsites.cpp \
    src/base/kernel/pass1_tables.cpp \
    src/base/kernel/atomic.cpp \
    src/base/kernel/spin_lock.cpp \
    src/base/kernel/raw_spin_lock.cpp \
    src/base/kernel/profiler.cpp \
    src/base/kernel/raw_rw_spin_lock.cpp \
    src/base/kernel/preempt.cpp \
    src/base/kernel/parameters.cpp \
    src/base/kernel/watchdog.cpp \
    src/base/kernel/task.cpp \
    src/base/kernel/task_stdio.cpp \
    src/base/kernel/sched.cpp \
    src/base/kernel/eevdf.cpp \
    src/base/kernel/numa.cpp \
    src/base/kernel/cpu.cpp \
    src/base/kernel/timer.cpp \
    src/base/kernel/mutex.cpp \
    src/base/kernel/wait_group.cpp \
    src/base/kernel/event.cpp \
    src/base/kernel/rw_mutex.cpp \
    src/base/kernel/object_table.cpp \
    src/base/kernel/softirq.cpp \
    src/base/kernel/simd.cpp \
    src/base/kernel/interrupt_stats.cpp \
    src/base/kernel/rust_ffi.cpp \
    src/base/kernel/module.cpp \
    src/base/kernel/test.cpp \
    src/base/kernel/cmd.cpp \
    src/base/kernel/line_editor.cpp \
    src/base/kernel/input.cpp \
    src/base/lib/stdlib.cpp \
    src/base/lib/format.cpp \
    src/base/lib/error.cpp \
    src/base/lib/bitmap.cpp \
    src/base/lib/grub_env.cpp \
    src/base/lib/list_entry.cpp \
    src/base/mm/memory_map.cpp \
    src/base/mm/new.cpp \
    src/base/mm/allocator.cpp \
    src/base/mm/heap_usage.cpp \
    src/base/mm/alloc_sites.cpp \
    src/base/mm/page_allocator.cpp \
    src/base/mm/va_allocator.cpp \
    src/base/mm/pool.cpp \
    src/base/mm/page_table.cpp \
    src/base/mm/page_zeroer.cpp \
    src/base/mm/block_allocator.cpp \

CXX_SRC = $(CXX_SRC_$(ARCH))

# NASM sources (x86 only)
ASM_SRC_x86_64 =    \
    src/base/arch/x86_64/boot64.asm \
    src/base/arch/x86_64/asm.asm \
    src/base/arch/x86_64/stdlib_asm.asm
ASM_SRC_aarch64 =
ASM_SRC = $(ASM_SRC_$(ARCH))

# GNU-as sources assembled by clang (arm64 only)
ASM_S_SRC_x86_64 =
ASM_S_SRC_aarch64 = \
    src/base/arch/arm64/boot.S \
    src/base/arch/arm64/asm.S \
    src/base/arch/arm64/vectors.S \
    src/base/arch/arm64/string.S
ASM_S_SRC = $(ASM_S_SRC_$(ARCH))

OBJS = $(patsubst src/base/%.cpp,$(OUT)/%.o,$(CXX_SRC)) $(patsubst src/base/%.asm,$(OUT)/%.o,$(ASM_SRC)) $(patsubst src/base/%.S,$(OUT)/%.o,$(ASM_S_SRC))
DEPS = $(patsubst src/base/%.cpp,$(OUT)/%.d,$(CXX_SRC))

RUST_LIB_x86_64 = src/crates/target/x86_64-unknown-none/release/libkernel.a
RUST_LIB_aarch64 = src/crates/target/aarch64-unknown-none-softfloat/release/libkernel.a
RUST_LIB = $(RUST_LIB_$(ARCH))

# Cargo works out what to recompile, but make has to know when to call it at
# all: without these prerequisites the $(RUST_LIB) rule never re-runs once the
# archive exists, and a plain `make` after editing Rust silently links the
# stale staticlib.  Hence `make rust && make nocheck` in tests/smoke-test.sh.
# Every file of a crate's src/ is one, not its .rs alone: what a crate takes
# in whole as it compiles (include_str!, a provider's descriptor) is a
# source too -- a descriptor changed alone rebuilt nothing, and hv.ko went on
# registering the one it was built with.
RUST_SRC = $(shell find src/crates -path src/crates/target -prune -o \( -name '*.rs' -o -path '*/src/*' \) -type f -print) \
    $(shell find src/crates \( -path src/crates/target -o -path src/crates/vendor \) -prune -o -name Cargo.toml -print) \
    $(wildcard src/crates/Cargo.lock src/crates/.cargo/config.toml src/crates/rust-toolchain.toml)

.PHONY: all check nocheck clean rust smoke modules image hvboot

# The generated .d files are ordinary makefiles, so the first target of the
# first one make reads becomes the default goal -- on an incremental build a
# bare `make` built one .o instead of the kernel, while a clean tree (no .d
# files yet) built everything. Pin the goal so it does not depend on what
# out/ happens to contain.
.DEFAULT_GOAL := all

-include $(DEPS)

ifeq ($(ARCH),x86_64)
all: check nos.iso modules hvboot $(OUT)/modules.bound
nocheck: nos.iso modules hvboot $(OUT)/modules.bound
else
all: check nos-arm64.img modules $(OUT)/modules.bound
nocheck: nos-arm64.img modules $(OUT)/modules.bound
endif

# cppcheck over the C++; the Rust workspace's layout held to its rules
# (scripts/check-crates.py: a crate in an area's directory and a member; one
# under common/ with no kernel in it and its unsafe forbidden); and every
# link the site and the documents make into the tree, and every path to a
# gate, a tool or a fuzzer the tree names, held to naming something there
# (scripts/check-links.py); and every spelling of a function
# that crosses a language or a crate -- its ffi declaration, its definition in
# Rust or C++, a C++ declaration of a Rust export, a fuzzer's stand-in --
# held to one signature (scripts/check-ffi.py); and the crypto crate's
# assembly what its CRYPTOGAMS sources make, nobody's edit
# (scripts/cryptogams.sh --check).
check: $(CXX_SRC)
	cppcheck --error-exitcode=22 --inline-suppr -q src/base || exit 1
	python3 scripts/check-crates.py
	python3 scripts/check-links.py
	python3 scripts/check-ffi.py
	python3 tests/check-simd-test.py
	sh scripts/cryptogams.sh --check

# The kernel the ISO and the system image carry has no debug info: GRUB loads
# its segments alone, and the machine names its frames by its own symbol
# table. bin/kernel64.elf keeps the lines of its C++ and its Rust, for GDB and
# scripts/memsites.py.
nos.iso: build/grub.cfg $(KERNEL)
	rm -rf iso
	mkdir -p iso/boot/grub
	mkdir -p bin
	$(OBJCOPY) --strip-debug $(KERNEL) iso/boot/kernel64.elf
	python3 scripts/bootstamp.py iso/boot/kernel64.elf $(MODULE_ABI)
	cp $(KERNEL) bin/kernel64.elf
	cp build/grub.cfg iso/boot/grub/grub.cfg
	$(MKRESCUE) -o nos.iso iso
	rm -rf iso

# nos.iso with TEST_ISO_ARGS added to its kernel's command line, for a gate
# that needs a parameter nos.iso does not give -- `make nos-test.iso
# TEST_ISO_ARGS=hugepages=6G`, then `hv-linux-test.py --nos-iso nos-test.iso`.
# Phony: what it holds is the variable's, which make cannot see change.
.PHONY: nos-test.iso
nos-test.iso: build/grub.cfg $(KERNEL)
	rm -rf iso-test
	mkdir -p iso-test/boot/grub
	$(OBJCOPY) --strip-debug $(KERNEL) iso-test/boot/kernel64.elf
	sed 's|^\(\s*multiboot2 /boot/kernel64.elf\)|\1 $(TEST_ISO_ARGS)|' build/grub.cfg > iso-test/boot/grub/grub.cfg
	grep -q 'multiboot2 /boot/kernel64.elf .*$(TEST_ISO_ARGS)' iso-test/boot/grub/grub.cfg
	$(MKRESCUE) -o nos-test.iso iso-test
	rm -rf iso-test

$(OUT)/%.o: src/base/%.asm
	@mkdir -p $(dir $@)
	$(ASM) -felf64 $< -o $@
$(OUT)/%.o: src/base/%.S
	@mkdir -p $(dir $@)
	$(CC) --target=$(TARGET) $(CPPFLAGS) -c $< -o $@
# Rewritten only when the revision changes, so an unchanged tree does not
# recompile the two files that include it. The order-only prerequisite below
# guarantees it exists before the first compile; -MMD then makes those two
# objects depend on it properly from the next build on.
.PHONY: $(OUT)/version_gen.h.stamp
$(OUT)/version_gen.h.stamp:
	@mkdir -p $(OUT)
	@printf '/* generated by the Makefile; do not edit */\n#pragma once\n#define KERNEL_GIT_REV "%s"\n' '$(GIT_DESC)$(if $(filter 1,$(UBSAN)),+ubsan)$(if $(filter 1,$(RUSTUB)),+rustub)' > $(OUT)/version_gen.h.tmp
	@cmp -s $(OUT)/version_gen.h.tmp $(OUT)/version_gen.h || mv $(OUT)/version_gen.h.tmp $(OUT)/version_gen.h
	@rm -f $(OUT)/version_gen.h.tmp

$(OUT)/version_gen.h: $(OUT)/version_gen.h.stamp
	@test -f $@

$(OUT)/%.o: src/base/%.cpp | $(OUT)/version_gen.h
	@mkdir -p $(dir $@)
	$(CXX) $(CPPFLAGS) $(CXXFLAGS) -MMD -c $< -o $@

# The sanitizer's own runtime is not checked by the sanitizer.
$(OUT)/kernel/ubsan.o: CXXFLAGS += -fno-sanitize=all

# Which flavour the final images were last linked as: rewritten only when
# that changes, as version_gen.h is, and a prerequisite of the link -- so a
# switch relinks, and a build in the same flavour relinks nothing.
FLAVOR_STAMP = out/flavor-$(ARCH)
.PHONY: $(FLAVOR_STAMP).check
$(FLAVOR_STAMP).check:
	@mkdir -p out
	@echo '$(FLAVOR)' > $(FLAVOR_STAMP).tmp
	@cmp -s $(FLAVOR_STAMP).tmp $(FLAVOR_STAMP) || mv $(FLAVOR_STAMP).tmp $(FLAVOR_STAMP)
	@rm -f $(FLAVOR_STAMP).tmp

$(FLAVOR_STAMP): $(FLAVOR_STAMP).check
	@test -f $@

# Changing the admitted SIMD profiles has to rebuild the CPU probe even
# when its source is older than the object from a previous build.
$(OUT)/arch/x86_64/simd_x86.o: $(FLAVOR_STAMP)
$(OUT)/arch/x86_64/simd_x86.o: CXXFLAGS += $(if $(filter avx512 amx,$(SIMD_WIDE)),-DNOS_AVX512) $(if $(filter amx,$(SIMD_WIDE)),-DNOS_AMX)

# --offline: every dependency source is vendored in src/crates/vendor, so a
# build that wants the network is a build with a dependency that was never
# vendored -- fail saying so rather than quietly fetching it (scripts/vendor.sh).
rust:
	cd src/crates && cargo build --offline --release --target $(RUST_TARGET) $(RUST_UB_CFG)

# With the lines of its code -- debug info of no more than that, in sections
# the image does not load -- so that a frame of the kernel's Rust is a file
# and a line to the host's tools: scripts/memsites.py, GDB, llvm-symbolizer.
$(RUST_LIB): $(RUST_SRC) $(FLAVOR_STAMP)
	cd src/crates && NOS_MODULE_ABI=$(MODULE_ABI) CARGO_PROFILE_RELEASE_DEBUG=line-tables-only \
	    cargo build --offline --release --target $(RUST_TARGET) $(RUST_UB_CFG)

# Loadable kernel modules (docs/modules.md): the crates under src/crates/modules,
# each built on its own into a position-independent staticlib -- the module,
# kmod, kcore, core and alloc, everything but the kernel functions it calls --
# and linked into an ELF shared object, a .ko, for kernel/module.cpp to load.
# They get a target directory of their own, being compiled with flags the
# kernel's Rust is not: PIC; the small code model on x86, where the kernel's
# large one has no position-independent form worth having; and
# compiler-builtins' own memcpy and friends, so that a module imports nothing
# but the kernel's API.
MODULES = hello modtest slowexit blkload netblk netload sshd nosh deploy hv heapbench numabench edit api tlsbench ipcnet cluster nbs-mds nbs-cs nbsload vnet
MODULE_KO = $(patsubst %,$(OUT)/modules/%.ko,$(MODULES))
MODULE_RUSTFLAGS_x86_64 = ["-Ccode-model=small","-Crelocation-model=pic"]
MODULE_RUSTFLAGS_aarch64 = ["-Crelocation-model=pic"]
MODULE_LDEMU_x86_64 = elf_x86_64
MODULE_LDEMU_aarch64 = aarch64elf
# -Bsymbolic binds a module's references to itself at link time, which leaves
# the loader RELATIVE relocations and the kernel's functions to resolve;
# separate-loadable-segments on 4 KiB pages gives every segment pages of its
# own, which the loader needs to give each its own permissions. The linked
# object then gets a .nos_syms section: its functions, "<offset> <name>" a
# line, in address order and demangled by llvm-nm -C and $(CXXFILT) -- Rust's
# v0 names would need a demangler in the kernel otherwise -- which the loader
# keeps so a backtrace through a module can name its frames.
MODULE_LDFLAGS = -m $(MODULE_LDEMU_$(ARCH)) -shared -Bsymbolic --gc-sections \
    -z separate-loadable-segments -z max-page-size=4096 -z norelro \
    -z noexecstack -z now --build-id=none --hash-style=sysv \
    --version-script=src/crates/base/kmod/module.ver -u nos_module_info
# The kernel interface a module is built against, and which the loader holds
# it to: a digest of the ffi crate's sources, and of the tracepoints' payloads
# kcore declares (base/kcore/src/trace/events.rs) -- bytes a module's sites hand
# the kernel's emit(), which holds them to the kernel's descriptions. The
# boot holds the image's payloads to those; a module of other payloads is
# one the loader refuses, not records printed wrong or an emit()'s BUG_ON.
#
# The ffi crate's sources are every .rs under its src, those in a directory
# of their own too: one there was neither hashed nor scanned for exports.
# And the digest is held to being one: a source it names that is not there
# (moved away, as events.rs could be) was left out of it without a word --
# the shell takes no notice of cat's failure -- and on a host with no
# sha256sum it was empty, which every module built so matched.
MODULE_FFI_SRC = $(sort $(shell find src/crates/base/ffi/src -name '*.rs'))
# And the management bus's wire (common/ipc/mgmtwire), whose status codes a
# provider of a module's answers in and the bus reads: compiled into both,
# and once outside the digest.
MODULE_ABI_SRC = $(MODULE_FFI_SRC) src/crates/base/kcore/src/trace/events.rs \
    $(sort $(shell find src/crates/common/ipc/mgmtwire/src -name '*.rs'))
MODULE_ABI := $(shell cat $(MODULE_ABI_SRC) | sha256sum | cut -c1-64)
ifneq ($(filter-out clean,$(if $(MAKECMDGOALS),$(MAKECMDGOALS),all)),)
ifneq ($(filter-out $(wildcard $(MODULE_ABI_SRC)),$(MODULE_ABI_SRC)),)
$(error the module interface's digest names what is not there: $(filter-out $(wildcard $(MODULE_ABI_SRC)),$(MODULE_ABI_SRC)))
endif
ifneq ($(shell printf '%s' '$(MODULE_ABI)' | grep -Ec '^[0-9a-f]{64}$$'),1)
$(error the module interface's digest is "$(MODULE_ABI)", not 64 hex digits: is sha256sum there?)
endif
endif

modules: $(MODULE_KO)

$(OUT)/modules/deploy.ko: $(wildcard build/image/setup/*)

$(OUT)/modules/%.ko: $(RUST_SRC) src/crates/base/kmod/module.ver $(FLAVOR_STAMP)
	@mkdir -p $(dir $@)
	cd src/crates && NOS_MODULE_ABI=$(MODULE_ABI) cargo build --offline --release \
	    --target $(RUST_TARGET) -p mod-$* --target-dir target/modules \
	    --config 'target.$(RUST_TARGET).rustflags=$(MODULE_RUSTFLAGS_$(ARCH))' \
	    --config 'unstable.build-std-features=["compiler-builtins-mem"]' $(RUST_UB_CFG)
	ld.lld $(MODULE_LDFLAGS) -o $@.elf src/crates/target/modules/$(RUST_TARGET)/release/libmod_$(subst -,_,$*).a
	@$(SIMD_CHECK) $@.elf || { rm -f $@.elf; exit 1; }
	llvm-nm -n -C --defined-only $@.elf | awk '$$2 ~ /^[tTwW]$$/ { a = $$1; sub(/^[0-9a-fA-F]+ [tTwW] /, ""); sub(/ \(\.llvm\.[0-9]+\)$$/, ""); if ($$0 ~ /^_R/) sub(/\.llvm\.[0-9]+$$/, ""); print a " " $$0 }' | \
	    $(CXXFILT) > $@.syms
	$(OBJCOPY) --add-section .nos_syms=$@.syms $@.elf $@
	@rm -f $@.elf $@.syms

# hvboot (docs/hypervisor.md, "A guest's own kernel"): the loader a guest of
# hv is started in, by PVH, to boot the kernel on its own disk -- a program
# of the guest's, not of the kernel's, and x86-64's alone. Built on its own,
# as a module is, with flags of its own: static, and the small code model,
# as it runs where hvboot.ld links it, at 1 MiB; compiler-builtins' memcpy
# and friends, there being no other. Then linked by that script into the
# ELF whose PVH note hv starts it at.
HVBOOT = $(OUT)/hvboot
HVBOOT_RUSTFLAGS = ["-Ccode-model=small","-Crelocation-model=static"]
HVBOOT_LDFLAGS = -m elf_x86_64 -static -nostdlib --gc-sections --build-id=none -z noexecstack \
    -z max-page-size=4096 -T src/crates/hypervisor/hvboot/hvboot.ld

ifeq ($(ARCH),x86_64)
hvboot: $(HVBOOT)
else
hvboot:
endif

$(HVBOOT): $(RUST_SRC) src/crates/hypervisor/hvboot/hvboot.ld $(FLAVOR_STAMP)
	@mkdir -p $(dir $@)
	cd src/crates && cargo build --offline --release --target $(RUST_TARGET) -p hvboot --target-dir target/hvboot \
	    --config 'target.$(RUST_TARGET).rustflags=$(HVBOOT_RUSTFLAGS)' \
	    --config 'unstable.build-std-features=["compiler-builtins-mem"]' $(RUST_UB_CFG)
	ld.lld $(HVBOOT_LDFLAGS) -o $@ src/crates/target/hvboot/$(RUST_TARGET)/release/libhvboot.a

$(OUT)/kernel/module.o: CXXFLAGS += -DNOS_MODULE_ABI=\"$(MODULE_ABI)\"
$(OUT)/kernel/module.o: $(MODULE_ABI_SRC)

# The functions the ffi crate declares in its extern blocks, one a line --
# read as text, which make check holds to a parse of every block
# (scripts/check-ffi.py): a block this does not see exports nothing.
define ffi_functions
awk '/^(unsafe )?extern "C" \{/ { inblock = 1; next } inblock && /^\}/ { inblock = 0; next } inblock && match($$0, /fn [A-Za-z_][A-Za-z0-9_]*/) { print substr($$0, RSTART + 3, RLENGTH - 3) }' $(MODULE_FFI_SRC) | LC_ALL=C sort -u
endef

# The functions a module may bind to: those the ffi crate declares in its
# extern blocks that the kernel defines. Generated from pass1.elf like the
# symbol table, and linked into the final kernel only -- kernel/module.cpp has
# the empty weak table pass 1 gets instead.
$(OUT)/module_exports.S: $(OUT)/pass1.elf $(MODULE_FFI_SRC) build/module-exports.awk
	@echo "Generating module export table..."
	@$(ffi_functions) > $@.ffi
	@$(NM) -g --defined-only $< | awk 'NF == 3 && ($$2 == "T" || $$2 == "W") { print $$3 }' | LC_ALL=C sort -u > $@.defined
	@LC_ALL=C comm -12 $@.ffi $@.defined | awk -f build/module-exports.awk > $@
	@rm -f $@.ffi $@.defined

# Each function the ffi crate declares that the Rust staticlib defines, a
# symbol every link of the kernel must take in (-u): a function only modules
# call -- kernel_blockq_*, which hv.ko alone does -- sits in a member of the
# staticlib that nothing in the image refers to, which the linker leaves out
# as it would any other, and the export table, made from what pass 1 took
# in, then has no entry for it. Which members nothing refers to moves with
# every change to how rustc cuts a crate into codegen units: the blockq
# functions went from the image with commits that never touched them, and
# hv.ko could not be loaded while every build passed.
$(OUT)/ffi_keep.rsp: $(RUST_LIB) $(MODULE_FFI_SRC)
	@$(ffi_functions) > $@.ffi
	@$(NM) -g --defined-only $(RUST_LIB) 2>/dev/null | awk 'NF == 3 && ($$2 == "T" || $$2 == "W") { print $$3 }' | LC_ALL=C sort -u > $@.defined
	@LC_ALL=C comm -12 $@.ffi $@.defined | sed 's/^/-u /' > $@
	@rm -f $@.ffi $@.defined
	@test -s $@ || { echo "$@: no function of the ffi crate's in $(RUST_LIB)"; rm -f $@; exit 1; }

# Every module this build makes is one the kernel it makes can load: each
# function a .ko imports is in the kernel's export table. One that is not is
# refused by insmod at run time -- with the build green, and found only by
# the test that loads that module, on the arch it is built for.
#
# And none defines a function the ffi crate declares: a module whose crates
# reach one that defines kernel exports -- a layer, events, random -- links
# a copy of its own, -Bsymbolic binds the module's calls to it, and the
# check above sees no import to miss. Its state is then a second table the
# kernel never sees: an event of the module's own looked up in the kernel's
# as another module's.
$(OUT)/modules.bound: $(MODULE_KO) $(OUT)/module_exports.S $(MODULE_FFI_SRC)
	@grep -o '\.asciz "[A-Za-z0-9_]*"' $(OUT)/module_exports.S | sed 's/^\.asciz "//; s/"$$//' | LC_ALL=C sort -u > $@.exports
	@$(ffi_functions) > $@.ffi
	@fail=0; for ko in $(MODULE_KO); do \
	    llvm-nm -u --format=just-symbols $$ko | LC_ALL=C sort -u | LC_ALL=C comm -23 - $@.exports > $@.missing; \
	    if [ -s $@.missing ]; then fail=1; \
	        echo "$$ko imports what the kernel this build makes does not export: $$(tr '\n' ' ' < $@.missing)"; fi; \
	    llvm-nm --defined-only --format=just-symbols $$ko | LC_ALL=C sort -u | LC_ALL=C comm -12 - $@.ffi > $@.own; \
	    if [ -s $@.own ]; then fail=1; \
	        echo "$$ko defines what the kernel exports, a copy of its own: $$(tr '\n' ' ' < $@.own)"; fi; \
	done; rm -f $@.exports $@.ffi $@.missing $@.own; [ $$fail = 0 ]
	@touch $@

$(OUT)/module_exports.o: $(OUT)/module_exports.S
	$(CC) --target=$(TARGET) -c $< -o $@

# The boot self-test (test_modules in kernel/test.cpp) loads modtest.ko out of
# the kernel's own image, which this puts it in.
$(OUT)/modtest_blob.S: $(OUT)/modules/modtest.ko
	@printf '/* generated by the Makefile; do not edit */\n    .section .rodata.nos_modtest_ko, "a"\n    .balign 16\n    .globl nos_modtest_ko\nnos_modtest_ko:\n    .incbin "%s"\nnos_modtest_ko_end:\n    .balign 8\n    .globl nos_modtest_ko_size\nnos_modtest_ko_size:\n    .quad nos_modtest_ko_end - nos_modtest_ko\n' '$(CURDIR)/$<' > $@

$(OUT)/modtest_blob.o: $(OUT)/modtest_blob.S $(OUT)/modules/modtest.ko
	$(CC) --target=$(TARGET) -c $< -o $@

nos-arm64.img: $(KERNEL)
	$(OBJCOPY) -O binary $< $@
	@mkdir -p bin
	cp $(KERNEL) bin/kernel-arm64.elf

# The system image (docs/install.md): the kernel, every module built with it,
# hvboot and the CloudHv guest firmware, the GRUB entries that boot it, the
# default /etc/rc, nos-install and
# nos-setup -- the installer's dialog, which a provider's rescue system runs
# from the image mounted (scripts/installer/install.sh) -- in one read-only
# squashfs that nos-install pours onto a server's partition or a whole disk.
# A file added to it is added to nos-install's LAYOUT too -- and to SYSTEM,
# when an update replaces it -- or nos-install refuses the image. x86-64
# only: what boots it is the machine's own GRUB, over Multiboot2. Owners,
# times and modes are fixed, so the same build makes the same bytes and the
# image's sha256 names what is in it. The revision in its VERSION is read
# from the header the kernel was compiled with, so the two cannot differ;
# VERSION, the release name, is the make variable, as the kernel's is -- give
# `make image` the one the kernel was built with.
#
# PANEL_BUNDLE, the management panel's bundle released with it
# (scripts/panel-bundle.py), and PANEL_BUNDLE_URL, where the release has it,
# put both in /lib/panel/bundle -- the URL and the bundle's SHA-256, which
# `api panel create` fetches it by and holds it to. Without them the image
# has no /lib/panel, and `api panel create` is told bundle= and sha256=.
IMAGE = nos-$(ARCH).squashfs
IMAGE_STAGE = $(OUT)/image
# The licenses whose notice the kernel, its modules and the guest firmware
# carry, each in the image's /lib/licenses: CRYPTOGAMS', whose assembly the
# crypto crate runs (src/crates/base/crypto/cryptogams/README.md), and
# CloudHv's EDK2, Xen and LZMA notices (build/image/CLOUDHV.license), and
# stormnic-mlx4 and stormnic-mlx5 notices (drivers/net/).
LICENSES = src/crates/base/crypto/cryptogams/LICENSE build/image/CLOUDHV.license \
    src/crates/drivers/net/mlx4/LICENSE src/crates/drivers/net/mlx4/NOTICE \
    src/crates/drivers/net/mlx5/LICENSE src/crates/drivers/net/mlx5/NOTICE
PANEL_BUNDLE ?=
PANEL_BUNDLE_URL ?=
# Release-only files live outside the paths nos-install copies to a root.
RELEASE_FILES ?=
ifneq ($(RELEASE_FILES),)
.PHONY: force-release-image
$(IMAGE): force-release-image
endif

ifeq ($(ARCH),x86_64)
image: $(IMAGE)
else
image:
	@echo "image: x86-64 only -- a server's GRUB boots it, over Multiboot2" >&2; exit 1
endif

$(IMAGE): $(KERNEL) $(MODULE_KO) $(HVBOOT) build/image/nos.cfg build/image/rc $(wildcard build/image/setup/*) scripts/nos-install \
		scripts/installer/nos-setup scripts/system-manifest.py build/image/choose.cfg $(LICENSES) build/image/CLOUDHV.fd
	rm -rf $(IMAGE_STAGE) $@.tmp
	mkdir -p $(IMAGE_STAGE)/boot/grub $(IMAGE_STAGE)/lib/modules $(IMAGE_STAGE)/lib/licenses $(IMAGE_STAGE)/etc
	install -m 0644 src/crates/base/crypto/cryptogams/LICENSE $(IMAGE_STAGE)/lib/licenses/CRYPTOGAMS
	install -m 0644 build/image/CLOUDHV.license $(IMAGE_STAGE)/lib/licenses/CLOUDHV
	install -m 0644 src/crates/drivers/net/mlx4/LICENSE $(IMAGE_STAGE)/lib/licenses/MLX4
	install -m 0644 src/crates/drivers/net/mlx4/NOTICE $(IMAGE_STAGE)/lib/licenses/MLX4-NOTICE
	install -m 0644 src/crates/drivers/net/mlx5/LICENSE $(IMAGE_STAGE)/lib/licenses/MLX5
	install -m 0644 src/crates/drivers/net/mlx5/NOTICE $(IMAGE_STAGE)/lib/licenses/MLX5-NOTICE
	$(OBJCOPY) --strip-debug $(KERNEL) $(IMAGE_STAGE)/boot/kernel64.elf
	python3 scripts/bootstamp.py $(IMAGE_STAGE)/boot/kernel64.elf $(MODULE_ABI)
	chmod 0644 $(IMAGE_STAGE)/boot/kernel64.elf
	install -m 0644 $(MODULE_KO) $(IMAGE_STAGE)/lib/modules/
	install -m 0644 $(HVBOOT) $(IMAGE_STAGE)/lib/hvboot
	install -m 0644 build/image/CLOUDHV.fd $(IMAGE_STAGE)/lib/CLOUDHV.fd
	install -m 0644 build/image/nos.cfg $(IMAGE_STAGE)/boot/grub/nos.cfg
	install -m 0644 build/image/choose.cfg $(IMAGE_STAGE)/boot/grub/choose.cfg
	install -m 0644 build/image/rc $(IMAGE_STAGE)/etc/rc
	mkdir -p $(IMAGE_STAGE)/etc/setup $(IMAGE_STAGE)/lib/setup
	install -m 0644 build/image/setup/* $(IMAGE_STAGE)/lib/setup/
	install -m 0755 scripts/nos-install $(IMAGE_STAGE)/nos-install
	install -m 0755 scripts/installer/nos-setup $(IMAGE_STAGE)/nos-setup
	@if [ -n '$(PANEL_BUNDLE)' ] || [ -n '$(PANEL_BUNDLE_URL)' ]; then \
	    [ -f '$(PANEL_BUNDLE)' ] && [ -n '$(PANEL_BUNDLE_URL)' ] || \
	        { echo "$@: PANEL_BUNDLE (a file) and PANEL_BUNDLE_URL go together" >&2; exit 1; }; \
	    mkdir -p $(IMAGE_STAGE)/lib/panel; \
	    printf 'url=%s\nsha256=%s\n' '$(PANEL_BUNDLE_URL)' \
	        "$$(sha256sum '$(PANEL_BUNDLE)' | cut -d' ' -f1)" > $(IMAGE_STAGE)/lib/panel/bundle; \
	    chmod 0644 $(IMAGE_STAGE)/lib/panel/bundle; \
	fi
	printf 'version=%s\nrevision=%s\narch=%s\nmodule_abi=%s\nraid_boot=1\nraid_bitmap=1\nbootctl=1\n' '$(VERSION)' \
	    "$$(sed -n 's/^#define KERNEL_GIT_REV "\(.*\)"$$/\1/p' $(OUT)/version_gen.h)" \
	    '$(ARCH)' '$(MODULE_ABI)' > $(IMAGE_STAGE)/VERSION
	@grep -q '^revision=.' $(IMAGE_STAGE)/VERSION || { echo "$@: no revision in $(OUT)/version_gen.h"; exit 1; }
	chmod 0644 $(IMAGE_STAGE)/VERSION
	python3 scripts/system-manifest.py $(IMAGE_STAGE)
	@if [ -n '$(RELEASE_FILES)' ]; then cp -r '$(RELEASE_FILES)' $(IMAGE_STAGE)/release; fi
	find $(IMAGE_STAGE) -type d -exec chmod 0755 {} +
	mksquashfs $(IMAGE_STAGE) $@.tmp -noappend -comp gzip -all-root -no-xattrs \
	    -mkfs-time 0 -all-time 0 -quiet -no-progress
	mv $@.tmp $@

smoke:
	./tests/smoke-test.sh

# The link is three-pass. Pass 1 is what the module export table is made
# from. Pass 2 is the final link without the symbol table -- the export table
# in it, whose references pull members out of the Rust staticlib in an order
# of their own: made from pass 1, which has no export table, the symbol table
# named code that the final link had laid out elsewhere (8498 functions of the
# x86 image moved, most by 0x6670 bytes), and a frame in it after a function
# it is not in. The symbol table is made from pass 2, and the final link adds
# it last, after the staticlib: data only, it moves no code. That the final
# image's functions are where its table says is checked after the link,
# which fails the build if they are not.
$(OUT)/pass1.elf: $(LDSCRIPT) $(OBJS) $(OUT)/modtest_blob.o $(RUST_LIB) $(OUT)/ffi_keep.rsp
	$(LD) $(LDFLAGS) -T $< -o $@ @$(OUT)/ffi_keep.rsp $(OBJS) $(OUT)/modtest_blob.o $(RUST_LIB)

$(OUT)/pass2.elf: $(LDSCRIPT) $(OBJS) $(OUT)/modtest_blob.o $(OUT)/module_exports.o $(RUST_LIB) $(FLAVOR_STAMP) $(OUT)/ffi_keep.rsp
	$(LD) $(LDFLAGS) -T $< -o $@ @$(OUT)/ffi_keep.rsp $(OBJS) $(OUT)/modtest_blob.o $(OUT)/module_exports.o $(RUST_LIB)

# The symbol table stack traces name frames by (kernel/symtab.cpp): every
# function of an ELF's text, in address order, its Rust names that nm left
# mangled demangled by $(CXXFILT). $(call symtab,elf,cpp)
define symtab
@printf '#include "kernel/symtab.h"\nnamespace kernel {\nconst SymEntry SymbolTable::SYMBOLS[] = {\n' > $(2)
@$(NM) -Cn $(1) | awk '/^[0-9a-fA-F]+ [TtWw] / { name=""; for(i=3;i<=NF;i++){name=name (i>3?" ":"") $$i}; if (name ~ /^_R/) sub(/\.llvm\.[0-9]+$$/, "", name); print $$1, name }' | \
    $(CXXFILT) | awk '{ addr=$$1; name=""; for(i=2;i<=NF;i++){name=name (i>2?" ":"") $$i}; sub(/\(.*/, "", name); sub(/ +$$/, "", name); gsub(/"/, "\\\"", name); printf "    { 0x%s, \"%s\" },\n", addr, name }' >> $(2)
@printf '};\nconst size_t SymbolTable::SYMBOL_COUNT = sizeof(SYMBOLS)/sizeof(SYMBOLS[0]);\n}\n' >> $(2)
endef

$(OUT)/symtab_data.cpp: $(OUT)/pass2.elf
	@echo "Generating symbol table..."
	$(call symtab,$<,$@)

$(OUT)/symtab_data.o: $(OUT)/symtab_data.cpp src/base/kernel/symtab.h
	$(CXX) $(CPPFLAGS) $(CXXFLAGS) -c $< -o $@

$(KERNEL): $(LDSCRIPT) $(OBJS) $(OUT)/modtest_blob.o $(OUT)/symtab_data.o $(OUT)/module_exports.o $(RUST_LIB) $(FLAVOR_STAMP) $(OUT)/ffi_keep.rsp scripts/bootstamp.py
	$(LD) $(LDFLAGS) -T $< -o $@ @$(OUT)/ffi_keep.rsp $(OBJS) $(OUT)/modtest_blob.o $(OUT)/module_exports.o $(RUST_LIB) $(OUT)/symtab_data.o
	$(call symtab,$@,$(OUT)/symtab_final.cpp)
	@cmp -s $(OUT)/symtab_final.cpp $(OUT)/symtab_data.cpp || { \
	    echo "$@: its functions are not where its symbol table says, and every backtrace would name the wrong ones:"; \
	    diff $(OUT)/symtab_data.cpp $(OUT)/symtab_final.cpp | head -5; \
	    rm -f $@; exit 1; }
	@$(SIMD_CHECK) $@ || { rm -f $@; exit 1; }
ifeq ($(ARCH),x86_64)
	python3 scripts/bootstamp.py $@ $(MODULE_ABI) || { rm -f $@; exit 1; }
endif

clean:
	rm -rf out kernel64.elf kernel-arm64.elf nos-arm64.img *.bin *.iso iso nos-*.squashfs
	cd src/crates && cargo clean 2>/dev/null || true
