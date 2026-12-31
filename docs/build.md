# Build

The build is parameterized by `ARCH` (default `x86_64`, or `aarch64`); objects go to `out/$(ARCH)/`.

## Native

Requires clang, nasm, ld, grub-mkrescue with `xorriso` + `mtools`, and a **nightly**
rustup toolchain with the `rust-src` component — the Rust staticlib uses `-Z build-std`
to rebuild `core`/`alloc` with `-Ccode-model=large`, and `#![feature(alloc_error_handler)]`
for its out-of-memory hook; `src/crates/rust-toolchain.toml` pins the exact nightly:

```sh
make
```

`make` runs `cppcheck` static analysis first (`make check`) and fails on any
finding; `make nocheck` skips it. `make check` also holds the Rust
workspace to its layout (`scripts/check-crates.py`): every crate in an
area's directory under `src/crates/` -- `base/`, `layers/`, `drivers/`,
`hypervisor/`, `modules/`, `common/`, `kernel/` the one crate at the top --
and a member of the workspace; and every crate under `common/` with no
kernel in it -- no path dependency outside `common/` -- and
`#![forbid(unsafe_code)]` in its `lib.rs`. And it holds every link into the
tree to naming something there (`scripts/check-links.py`): the site's links
to the source on GitHub's master, which a move or a rename would leave a 404
nobody is told of, and the relative links of `docs/`, `plans/` and the
top's documents; and every path to a gate, a tool or a fuzzer the tree
names anywhere -- a CI step, the Makefile, a usage line, a document's
command, a comment, and a script's `os.path.join` of its own directory --
which no link check reads and a gate run by hand reaches for only the day
it is next run. And it holds every function that crosses a language or a
crate to one signature wherever it is spelled (`scripts/check-ffi.py`): its
declaration in the `ffi` crate, its `#[no_mangle]` definition in Rust or its
definition in C++, the C++ declarations of a Rust export and the fuzzers'
stand-ins -- by width and sign for an integer, as a pointer for any pointer
or reference, by its own parameters for a function pointer. No compiler
compares those, and the ABI digest a module carries hashes the declarations
alone: a definition that drifted built, linked and loaded. The same check
holds the Makefile's reading of the `ffi` crate's extern blocks as text --
which names the functions a module may import -- to a parse of every block:
one the reading does not see (indented, another ABI, on one line) exports
nothing, a comment in one that names a function exports a name with no
declaration, and a `static` in one is never exported, each a failure; and
the structs both halves lay out (a task or a module listed, the memory's
counters, a PCI function, a terminal, a random draw, a module's header)
field by field, by name and width, where a size assert passed two fields of
one width swapped. `make smoke`
builds in Docker and runs the headless boot smoke test
(`tests/smoke-test.sh`).

## Four things the Makefile will not tell you

**Source lists are explicit, not globbed.** The Makefile has two
hand-written lists, `CXX_SRC_x86_64` and `CXX_SRC_aarch64` (plus `ASM_SRC_*`
for NASM and `ASM_S_SRC_*` for GNU-as). A new `.cpp` that is in neither is
silently not compiled, and portable code has to be added to **both**. Common
driver code that names an x86-only entry point gets an unreachable link stub
in `src/base/arch/arm64/x86_driver_stubs.cpp` rather than an `#ifdef`.

**Dependency files go stale.** After moving, renaming or deleting a header,
run a clean build, or delete the `.d` files in `out/` that still name the
old path. Make reports one as `No rule to make target`, not as an error in
any source file -- which is one more reason to gate on the exit code of a
build and not on what it printed.

**The link is three-pass.** Stack traces resolve symbols from a table baked
into the kernel. The build links `out/$(ARCH)/pass1.elf`, and makes from it
the table of functions a loadable module may call
([Loadable modules](modules.md#what-a-module-may-call)); links
`out/$(ARCH)/pass2.elf`, the final link without the symbol table; runs `nm`
over that to generate `out/$(ARCH)/symtab_data.cpp`; and links the final ELF
with the table last, after the Rust staticlib (the `pass2` and `symtab`
rules in the `Makefile`). The symbol table used to come from pass 1, which
has no export table -- and the export table's references pull members out of
the staticlib in an order of their own, so the final image laid out a good
part of the Rust code elsewhere than the table said (8498 functions on x86,
most by 0x6670 bytes) and backtraces named frames after functions they were
not in. The table is data only and moves no code, so the final image's
functions are where pass 2 had them; the link checks that it is so -- the
table made again from the final ELF must be the one in it -- and fails the
build if not. Passes 1 and 2 link against empty weak stand-ins for the
tables they lack, in `kernel/pass1_tables.cpp`, a file that indexes neither.
Anything that touches the link or symbol resolution has to keep all three
working, and the check green.

The names in the table are demangled, Rust's v0 ones too, and so are those
of a module's `.nos_syms`. `nm -C` alone left some four hundred of Rust's
functions mangled on x86 -- those LLVM gave a suffix of its own,
`.llvm.<n>`, which GNU nm's demangler does not take -- and arm64's
`llvm-nm` writes the suffix after the name as ` (.llvm.<n>)`: the tables cut
the suffix either way and demangle what is left with `llvm-cxxfilt`, so that
`alloc`'s `finish_grow` is a name in a backtrace, a profile and memsites
on either architecture. The rule does not depend on the `Makefile`: after
changing it, delete `out/$(ARCH)/symtab_data.cpp` for a table made anew.

The kernel's Rust is built with its line tables
(`CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`), and its C++ with `-g3`:
`bin/kernel64.elf` and `kernel-arm64.elf` name an address to a file and a
line for GDB, `llvm-symbolizer` and `scripts/memsites.py`. None of it is
loaded -- GRUB loads the segments, `nos-arm64.img` is the segments alone --
and the kernel `nos.iso`, `nos-test.iso` and the system image carry is
copied without it (`llvm-objcopy --strip-debug`).

All three links take in every function the `ffi` crate declares that the
Rust staticlib defines, by `-u` (`out/$(ARCH)/ffi_keep.rsp`, made from the
staticlib's `nm`). A function only modules call -- the device queue's
`kernel_blockq_*`, which hv.ko alone does -- sits in a member of the
staticlib nothing in the image refers to, which the linker leaves out as it
would any other; the export table, made from what pass 1 took in, then had
no entry for it. Which members nothing refers to moves with how rustc cuts
each crate into codegen units: the blockq functions went from both images
with commits that never touched them, and on x86-64 hv.ko was refused by
`insmod` while every build passed, found by api-test's panel VM. The build
now also holds every module it makes to the kernel it makes
(`out/$(ARCH)/modules.bound`, a prerequisite of `all` and `nocheck`): each
function a `.ko` imports must be in the export table, or the build fails
naming the module and the functions; and none may define a function the
`ffi` crate declares -- a module whose crates reach a layer, `events` or
`random` links a copy of their exports of its own, binds its calls to it,
and keeps state in a table the kernel never sees. The digest itself is held
to being one: a source of it that is missing, or a digest that is not 64
hex digits (no `sha256sum`), stops the Makefile before it builds.

**The C++ is built at -O2** -- until 2026-10 it had no -O at all, so clang's
-O0 (`CXX_OPT` in the `Makefile`). What a stack walk needs is kept whatever
the optimiser does: a frame pointer in every function, a leaf included
(`-mno-omit-leaf-frame-pointer`, so the function the profiler interrupts
has its caller in the sample), and no sibling calls
(`-fno-optimize-sibling-calls`, so a tail call does not take its caller out
of a backtrace) -- `bt`, the panic handler and `profile` see every frame but
an inlined function's, which is its caller's. `-fno-strict-aliasing` and
`-fno-delete-null-pointer-checks` as Linux has them: the heap and the page
tables read raw memory through whatever struct it is at the time. What -O2
asks of the code that -O0 never did:

- a wait on memory another CPU, an interrupt or a device writes goes through
  `Atomic`, an asm with a `"memory"` clobber, or a volatile access; a call
  the compiler cannot see into is enough only while it stays that way
- a publish to another CPU is release/acquire (`__atomic_store_n`/
  `__atomic_load_n`) or `hal::smp_wmb`/`smp_rmb`: plain stores may be
  reordered by the compiler now, not only by an arm64 CPU
- a function called after its caller moved the stack pointer is
  `noinline` (`main2`, `ap_main2`, after `ALLOC_CPU_STACK`)
- an endless loop has a side effect in it (`Pause()`): an empty one is one
  the compiler may assume ends, and take out

**The link refuses a static constructor.** This kernel runs no
`.init_array`: a global whose type has a non-`constexpr` constructor or a
non-trivial destructor would be left as zeroes, and was -- `Pci`'s config lock
and the arm64 console's were never registered with the watchdog their
constructors would have registered them with. Both linker scripts gather
`.init_array`, `.ctors` and their destructor counterparts into a section
nothing loads and fail the build if it is not empty, with `a static
constructor or destructor: this kernel runs none`. The way out is a
`constexpr` constructor and a trivial destructor, every member initialised,
or a function-local static, constructed on first use.

## No network during a build

The Rust dependencies (rustls and what it brings, see [HTTPS](tls.md)) are
vendored in `src/crates/vendor` and cargo is run with `--offline`, so a build
never reaches crates.io — a machine with no internet, or a CI runner with none,
builds the same as any other.

After adding, removing or bumping a dependency in `src/crates`, refresh that
directory and commit it together with `Cargo.lock`:

```sh
scripts/vendor.sh      # this step, and only this step, needs the network
```

A build that suddenly wants the network is a dependency that was never
vendored; `--offline` makes it say so instead of quietly fetching.

The dated toolchain pin is what holds this together. `-Z build-std` resolves
the compiler's own `library/` workspace alongside ours, so the vendored set
covers *std's* dependencies as well — and those move from one nightly to the
next. On a floating `nightly` the offline build eventually fails in resolution,
naming a crate the kernel does not compile and never will: `hermit-abi`, which
only std wants and only on `cfg(target_os = "hermit")`, going 0.5.2 → 0.5.3 is
enough to stop the build. `src/crates/rust-toolchain.toml` is where the version
lives; the Dockerfile and both CI workflows install whatever it names. Bumping
it and re-running `scripts/vendor.sh` is one commit, not two.

## Docker

Works on macOS / Apple Silicon, and packages the whole toolchain:

```sh
./scripts/build-iso-docker.sh
```

This produces `nos.iso` and `bin/kernel64.elf` (for GDB symbols).

## arm64

Requires `ld.lld`, `llvm-nm` and the same nightly Rust toolchain; on macOS build in Docker:

```sh
make nocheck ARCH=aarch64
```

This produces `kernel-arm64.elf` and `nos-arm64.img` (Linux `Image` format, bootable with QEMU `-kernel`).

## UBSan

`make nocheck UBSAN=1` (either `ARCH`) builds the kernel's C++ with clang's
undefined-behaviour sanitizer: a check in front of every operation the
language leaves undefined -- a shift past the width, signed overflow, an index
past a bound the compiler knows, a null or misaligned access, a `bool` or an
`enum` holding no valid value, falling off the end of a function -- which calls
the handlers in `kernel/ubsan.cpp` when it fails. The Rust and the assembly
are not instrumented. The images keep their names, and the build is a flavour
of its own: its objects are in `out/$(ARCH)-ubsan/`, and a switch of flavour
relinks the final images (a stamp in `out/` records which they are), so a
plain build never leaves an instrumented kernel behind, or the other way
round. `version` says `+ubsan`.

The first report is a panic, with the site:

    PANIC:Report():ubsan.cpp,267: UBSAN: shift exponent 64 is too large for 64-bit type 'unsigned long' at src/base/...

which makes every gate a UB check over the code it drives: build with
`UBSAN=1`, and run the gate on the images as they are (`--skip-build` where it
builds). A gate that loads a module takes it from the flavour the stamp names
(`module_path` in `tests/parttest.py`): a module from `out/$(ARCH)/` loads
into the instrumented kernel just as well, and a gate run that way would pass
without the module's own checks. CI boots it on both architectures, after
everything else. To collect
every report of a boot instead, boot with `ubsan=warn`: each site reports
once, with a backtrace, and the kernel goes on. A report goes out through the
writers the panic path uses -- the serial port, polled, and the disk log --
and not through the kernel log or the netconsole, which take locks: a check
can fail inside an NMI, or on a CPU that holds one of them.

What its first boots found, all in code that had passed every gate:

- `CONTAINING_RECORD` and `OFFSET_OF` were `&((type*)0)->field`, a member
  access through a null pointer. They are `__builtin_offsetof` now.
- On x86 `hal::run_on_stack` entered the boot and idle bodies with RSP 8 off the
  ABI's 16-byte boundary, and chasing that found the same in every exception
  stub under an error code, `#GP` and `#PF` among them. Nothing had faulted
  because the kernel's own code uses no SSE (the crypto crate's assembly,
  which does, aligns its own stack). The stubs pad now, and NASM refuses to
  assemble them if the frame sizes stop adding up.
- The empty weak tables pass 1 links against were defined in the files that
  index them, which made every index out of bounds of a `T[0]`.
- On arm64 the BSP's boot stack ran off its end into the identity tables below
  it, which every AP walks as it turns its MMU on: each AP took a translation
  fault with no vector to go to, and was only ever "still not running". The
  plain build had 248 bytes of its 16 KiB to spare. It has 32 KiB now, as on
  x86, and a guard page between it and the tables, which `CpuTable::start_all`
  checks before it starts an AP.

## Rust UB checks

`make nocheck [ARCH=aarch64] RUSTUB=1` is the other half of the same idea,
for the half of the kernel UBSan cannot reach: rustc has no undefined-
behaviour sanitizer (`-Zsanitizer=` has no `undefined`), but `core` checks
the preconditions of its own unsafe operations when `-Zub-checks` is on --
an unaligned or null pointer in `ptr::read`/`write`, an overlapping
`copy_nonoverlapping`, a `slice::from_raw_parts` whose pointer or length is
wrong, `get_unchecked` past the end, `NonNull::new_unchecked(null)`,
`unreachable_unchecked` -- and `-Coverflow-checks` catches arithmetic that
wraps where it was not meant to. The flag turns both on by building the
`release` profile with `debug-assertions` (which `-Zub-checks` follows) and
`overflow-checks`, through cargo's `--config`; it must go through the
profile and not `RUSTFLAGS`, which would replace the per-target rustflags in
`src/crates/.cargo/config.toml` and drop `-Ccode-model=large`, the frame
pointers and the crates' software-backend cfgs. `-Z build-std` puts the
checks inside `core` as well as this tree's crates: the staticlib grows from
about 12 MB to about 16 MB.

A failed check is a panic through the kernel's `#[panic_handler]`, naming
the precondition and the line:

    RUST PANIC: panicked at kernel/src/lib.rs:122:25:
    unsafe precondition(s) violated: slice::get_unchecked requires that the
    index is within the slice

which makes every gate a check over the Rust it drives, exactly as `UBSAN=1`
does over the C++; the two are independent and can be set together.
`version` says `+rustub`. What it is not: an analysis of *your* `unsafe`.
A raw pointer dereferenced past its object, two `&mut` to the same place,
a read of uninitialised memory, a data race -- none of those are checked
here. Miri is what checks them, and it cannot run a kernel: for the crates
with no kernel in them (`netwire`, `ssh`) it can run over their host tests.

The flavour is recorded like UBSan's, in `out/flavor-$(ARCH)`, and both the
Rust staticlib and every `.ko` depend on that stamp: unlike the C++ objects
they have one place to live, so a switch of either flag rebuilds them and
relinks the image rather than leaving yesterday's instrumented `libkernel.a`
in place.

The first full run over the network gates (2026-09-20, both architectures)
reported nothing: no precondition and no overflow in the block layer, the
network layer, the drivers or the modules. What it did find was in the
kernel's own C++: the panic it raised printed no reason, because a log line
longer than its buffer was dropped whole rather than truncated
([Debug](debug.md)).

## Disk image

Build one x86-64 QCOW2 disk for both legacy BIOS and UEFI with Secure Boot off.

```sh
./scripts/build-disk.sh                      # nos.qcow2, 1 GiB
SIZE_MB=4096 ROOTFS=my-root ./scripts/build-disk.sh   # bigger, with my-root/ copied in (e.g. lib/modules)
```

The builder creates `nos.qcow2` in Docker using regular files, without
loop devices or `--privileged`. The GPT has three partitions.

| Partition | Size | Contents |
|---|---|---|
| BIOS boot | 1 MiB | GRUB core image for legacy BIOS |
| EFI System | 64 MiB | FAT32 with `/EFI/BOOT/BOOTX64.EFI` |
| Linux filesystem | Remaining space | ext4 labelled `nos`, including `/boot/kernel64.elf`, the shared GRUB configuration and the modules |

Both GRUB loaders find the ext4 filesystem by UUID. The kernel mounts it
read-write as [its root](filesystems.md) with `root=UUID=…`. See
[Release disks](run.md#release-disks) for both QEMU commands and
[Google Cloud](run.md#google-cloud) for deployment.

For a local ARM64 disk, run `bash scripts/vm-disk.sh aarch64` in the
Linux builder after `make ARCH=aarch64 nocheck`. The output is
`nos-arm64.qcow2`. See [Release disks](run.md#release-disks) for the
U-Boot firmware and virtio-mmio settings.

## System image

The release artifact a server is set up from ([Install](install.md)):

```sh
make image                     # nos-x86_64.squashfs, on Linux with the toolchain
./scripts/build-image.sh       # the same in Docker; --clean builds from nothing
```

A read-only squashfs of the kernel, every module built with it, hvboot
(`/lib/hvboot`) and CloudHv (`/lib/CLOUDHV.fd`, below), the GRUB entries that boot it
(`build/image/nos.cfg`), the default `/etc/rc` (`build/image/rc`),
`scripts/nos-install` and a `VERSION` naming the build.
Owners, times and modes are fixed (`mksquashfs -all-root -all-time 0
-mkfs-time 0 -no-xattrs`), so the same kernel and modules make the same
bytes. The revision in `VERSION` is read from the header the kernel was
compiled with, so the two cannot disagree; `VERSION=` is the make variable,
as the kernel's is, so give `make image` the one the kernel was built with
(the release workflow builds both in one builder image with one value).
x86-64 only: what boots it is a server's own GRUB, over Multiboot2. Needs
`mksquashfs` (squashfs-tools, in the Docker image).

## Release packaging

After building both architectures, `scripts/release-images.sh` builds
the ARM64 disk and a system image containing the [release files](install.md#release-files).
The tag, path to the panel tarball and final URL of the SquashFS are
`VERSION`, `PANEL_BUNDLE` and `PANEL_BUNDLE_URL`. The installer ISO
takes that same SquashFS. GRUB generates the initramfs entries for the
system image and its checksum at boot. The site fetches the installer
from the chosen Git tag. `scripts/stage-release.sh dist` prepares four
images plus their manifest in a fresh directory. Before publication,
run `python3 tests/release-images-test.py dist`.

The [nosctl client](nosctl.md) is a separate host workspace. The
[client workflow](../.github/workflows/nosctl.yml) pins Rust 1.91.1.
Install the matching rustup targets once. From a checkout run

```sh
(cd tools/nosctl && cargo test --offline --locked)
scripts/nosctl version --client
scripts/build-nosctl.sh linux   # x86_64-unknown-linux-musl and aarch64-unknown-linux-musl
scripts/build-nosctl.sh macos   # on macOS with Apple tools and both Darwin targets
python3 tests/nosctl-release-test.py
```

The developer launcher builds in `out/nosctl`. The two release jobs
supply `VERSION` and `GITHUB_SHA`. Each transfers its binaries with a
separate digest file. The publisher runs the equivalent of
`scripts/stage-release.sh --final publish dist out/nosctl-linux out/nosctl-macos`.
It verifies the input manifests, platform headers and exact file sets,
restores executable modes, and checks all seven final payloads against
one manifest. The installer continues to fetch its image by name.

## hvboot

`make` on x86-64 also builds `out/x86_64/hvboot` (`make hvboot` alone):
the loader a guest of the hypervisor is started in, by PVH, to boot the
kernel on its own disk ([A guest's own
kernel](hypervisor.md#a-guests-own-kernel-pvh-and-hvboot)). It is a
program of the guest's, not the kernel's, so it is built as a module is --
its own target directory (`src/crates/target/hvboot`) and flags of its own:
static, the small code model, compiler-builtins' `memcpy` and friends --
and then linked by `ld.lld` with `src/crates/hypervisor/hvboot/hvboot.ld`, at 1 MiB,
into an ELF with the `Xen` note PVH names its entry by. Offline, as
everything is: it has no dependencies but `core` and `alloc`.

## CloudHv guest firmware

`build/image/CLOUDHV.fd` is OVMF's CloudHv firmware, another PVH ELF and a
program of the guest's, for the UEFI path in [`plans/windows.md`](../plans/windows.md).
It is checked in so an ordinary image build stays offline. Refresh it, and
make the DEBUG build used for firmware bring-up, with:

```sh
./scripts/build-cloudhv.sh
./scripts/build-cloudhv.sh --check   # rebuild and compare the checked-in RELEASE
```

The script builds `edk2-stable202608` at commit
`2970e5699ba6267f3384ffab20f96647578aebc8` in the `nos-cloudhv-builder`
Docker image, with iSCSI, SMM, TPM and Secure Boot off and the UEFI shell
on. Network is needed to fetch that source and to make the builder image.
The DEBUG firmware is `out/cloudhv/CLOUDHV-debug.fd`; its log goes to port
`0x402`. The system image installs the RELEASE as `/lib/CLOUDHV.fd` and its
EDK2, Xen and LZMA notices as `/lib/licenses/CLOUDHV`; `nos-install` replaces
and rolls back the firmware with the kernel and modules.

## Firmware: BIOS and UEFI

Both firmware flavours are supported by the same `nos.iso`: `grub-mkrescue`
writes a hybrid image whose El Torito catalog carries an `i386-pc` boot image
*and* an EFI system partition (`/efi/boot/bootx64.efi`), and the kernel then
adapts to whichever firmware it woke up under.

| | Legacy BIOS | UEFI |
|---|---|---|
| GRUB platform | `i386-pc` El Torito image + MBR boot code | ESP with `bootx64.efi` |
| Console | EGA text at `0xB8000` (`drivers/vga.cpp`) | GOP pixel framebuffer, 8x16 font (`drivers/fb_console.cpp`) |
| Keyboard | 8042 PS/2 | USB HID over xHCI (`src/crates/drivers/usb`); real UEFI laptops often have no 8042 at all |

The multiboot2 header asks GRUB for a framebuffer but marks both the console and
framebuffer tags optional, so BIOS boots keep legacy text mode while UEFI boots
get a linear framebuffer; `drivers/screen.cpp` picks the console at runtime from
what actually arrived, and `insmod all_video` in `build/grub.cfg` is what lets
GRUB set the mode at all.

Two limits worth knowing:

- The UEFI half of the ISO only exists if `grub-mkrescue` finds the
  `x86_64-efi` modules (`grub-efi-amd64-bin`) plus `mtools` — the FAT ESP is
  built with them — on the build host. The Docker builder image and the CI
  runner both install them, so `scripts/build-iso-docker.sh`, a native `make`
  and the release artifacts all produce the hybrid ISO; a bare host missing
  those two packages silently gets a BIOS-only ISO instead.
- The [QCOW2 disk](#disk-image) includes both GRUB targets. The build
  checks the GPT, FAT32, ext4 and QCOW2 structures before publishing the file.

Booting the ISO under OVMF to exercise the UEFI path is described in
[Run](run.md#uefi-boot-ovmf).
