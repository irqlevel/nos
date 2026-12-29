# SIMD state for host tasks and guests

**Implemented with hardware gates.** The first milestone (SIMD-1 through SIMD-3) lets a worker
run a long vector calculation across timer preemption, sleep and migration.
When both tasks are ordinary, the switch checks two pointers and moves
no vector state. Ordinary VMs retain the existing guest CPU model.

## Implementation and qualification

Ordinary builds admit AVX2 on x86-64 and NEON on arm64. The scheduler
runs two pinned register probes at boot for every admitted profile.
The boot module checks the Rust worker capability, empty placement,
profile refusal, blocking until exit, module unload and matrix results.
`hv run avx` alternates two vCPUs on one CPU, seals data before entry
and checks the same result via the scalar fallback inside an AVX2 worker.

AVX-512 and AMX are experimental. The checked implementation items below
describe the code paths. Hardware acceptance remains open. Use the same
builder and module installation procedure as for an ordinary image.
Change the build flavor and select a profile on the VM independently.

| Qualification build | Host workers on capable CPUs | Extra VM choices |
|---|---|---|
| `make nocheck` | AVX2 or NEON | None |
| `make nocheck SIMD_WIDE=avx512` | AVX2 and AVX-512 | `avx512=on` |
| `make nocheck SIMD_WIDE=amx` | AVX2, AVX-512 and AMX | `avx512=on` and `amx=on` |

Use `hv info` to check the build and `hv models model=host amx=on` for
admission. The [guest CPU model](../docs/hypervisor.md#guest-cpu-models)
defaults to `host` with the legacy register layout. Use `avx512 = true`
or `amx = true` in `vm.toml`. The wider guest must
fit every online CPU. The current scheduler has no CPU removal operation.
Host workers can use a narrower affinity. The AVX-512 dot product needs
AVX512F and AVX2. It uses no FMA, BW, VL, VNNI or BF16 instructions.
AMX requires palette 1, INT8, BF16, TILE and XFD for tile data.
For guests, the [Linux XFD dependencies](https://github.com/torvalds/linux/blob/v6.18/arch/x86/kernel/cpu/cpuid-deps.c#L81-L86)
also require XSAVES and XGETBV(1). VT-x must allow the XSAVES/XRSTORS
secondary control on every eligible CPU. The guest has no supervisor
components and IA32_XSS is fixed at zero.
The ordinary kernel and module targets stay scalar in every build.

Build the Linux probe in the NOS builder, then include it as executable
`/simd-guest` in the test initramfs. Run the following in a setup with
the selected CPU extensions. Use the matching kernel and initramfs paths.

```sh
clang --target=x86_64-linux-gnu -nostdlib -static -fuse-ld=lld tests/simd-guest.S -o out/simd-guest
python3 tests/hv-linux-test.py --save --cpus 2 --simd amx --bzimage bzImage --initrd initrd.cpio.gz --root-mib 512
make nos-test.iso SIMD_WIDE=amx TEST_ISO_ARGS=udpshell=9100
python3 tests/vm-migration-test.py --simd amx --bzimage bzImage --initrd initrd.cpio.gz
```

The probe checks a per-vCPU YMM or ZMM pattern across CPUID exits.
Wide runs check K7 and both low and high ZMM registers. On CPU 0 the
AMX run requests Linux tile permission, loads two signed INT8 tiles,
executes TDPBSSD and checks all 256 output words every iteration.
CPU 1 retains a different vector pattern without tile permission.
The harness checks progress on both sides of each save or move.
A missing probe, illegal instruction, mismatched pattern or stalled
process fails the test. For a live move on physical machines, use the
same guest on two compatible hosts and repeat with a narrower receiver.

## Local results

The development host was an Apple M4 Pro running QEMU 10.2.0. The x86
tests used TCG with `-cpu max` and emulated AMD-V. The arm64 smokes and
SSH used HVF. The arm64 trace test used TCG. The reference tree was
`4fb1d37c`. Both kernel targets and their modules built. Ordinary and
`UBSAN=1 RUSTUB=1` smokes passed, including an x86 qualification build
with `SIMD_WIDE=amx` on a virtual CPU that refused the wider profiles.
The ordinary x86 SSE2 boot also passed. Boot probes checked zero worker
saves before opt-in and balanced saves and restores after the workers.

- Host fuzz gates passed for `eevdf`, `tracewin`, AEAD, TLS, SSH,
  tunnel, vnetwire, policy, platform, config, vmstate, migwire, handover
  and dirtylog. The policy model checks synthetic wide leaves and XCR0.
  State tests cover versions 1–6, invalid and truncated images, corrupt
  tile metadata, reserved bits and a wrapped component offset.
- `hv-test.py` passed AVX and PKRU. Linux 6.18.71-0-virt with two vCPUs
  retained its YMM patterns and counter through four save/restore cycles.
  A separate three-node run with VirtIO, NBS and vnet passed two live
  moves and one cold move with the probe on its one vCPU.
- Three interleaved pairs of two-vCPU TCG boots ran `tlsbench.py`
  with 16 MiB of ChaCha20-Poly1305. For 16 KiB records, seal throughput
  ranged from 128.3 to 128.6 MB/s before and 128.2 to 128.9 after.
  Open ranged from 127.9 to 129.2 before and 126.5 to 127.9 after.
  These are emulator observations with three samples per build.
- Three interleaved pairs of two-vCPU TCG boots ran `sched probe` with
  one spinner on CPU 1 for two seconds. All 1,282 signals before and
  1,286 after were answered. Each p50 was under 64 µs and each p99
  under 512 µs. Temporary builds timed only the interval from the
  SIMD branch site to the start of `switch_complete` for the first
  1,024 switches on that CPU in each probe. Both sets of 3,072 ordinary
  switches had a median below the clock resolution and p99 of 1 µs.
  These numbers cannot resolve the cost of the two pointer checks.
- The same boots ran `hv bench cpu=1 exits=20000 profile`. Time per
  CPUID exit ranged from 27.96 to 29.94 µs before (median 28.08) and
  28.79 to 29.89 µs after (median 29.39). Admission and the cache lookup
  now share one call. Together with register entry, those checks took
  1.53–1.56 µs after and 1.03–1.10 µs before. The AVX test reported
  215–219 reloads per vCPU before and 215–221 after. Repeat on hardware
  before drawing throughput conclusions. TCG included concurrent tests.
- Two consecutive arm64 trace runs checked 53 switch/block pairs each.
  Using each event's actual counter stamp removed host scheduling gaps
  between clock samples. The test tolerance stayed at 50 µs.
- The C++ review covered bit shifts, bounded component sizes, aligned
  storage, publication through the running CPU mask, ownership at the
  switch, teardown after exit and the lifetime of the two test workers.
  A negative link test caught uppercase ARM control register names and
  now exercises both architectures.

A disposable x86 build forced the save-buffer and context allocations
to fail separately. Both starts returned `NoMemory` before publication
and left a null context. The next two workers passed. The normal image
contains no fault-injection hook. An ordinary image refused both wider
VM profiles and an unknown profile name. An incremental build switching
from AMX to AVX-512 and back to the default rebuilt the CPU probe on
both changes.

The follow-up review exercised encoding with a host allocator that
counts reallocations and can deny the output allocation. All 20
combinations of 1, 2, 4, 16 or 64 vCPUs and 832, 2688, 11008 or 16384
bytes per save area round-tripped without a reallocation. On denial
each returned `None`. The two-vCPU 11008-byte case needed 24500 bytes,
the 64-vCPU case 770360 bytes. The negative link test also checks the
legacy and VEX encodings of loading and storing MXCSR.

Open checks include live AVX-512 and AMX
register isolation and throughput, guest XFD first-use faults and wide
migration on real silicon, VT-x, and the KVM-only idle wait test. The
software checks do not qualify either wide profile for a default build.
Model loading, an inference engine, user processes and arm64 guest
support remain separate work.

## Who owns the registers

[Short sections](../docs/tls.md) lend a CPU's registers to crypto
with preemption disabled. [GuestFp](../src/crates/hypervisor/hvarch/src/x86/fp.rs)
saves on return from guest execution. It can skip a restore when the same
CPU still holds that vCPU's registers. The [scheduler](../docs/scheduler.md)
also switches vector state for explicitly registered workers.

Keep the two existing uses and add one explicit choice at task creation.
An ordinary task has a null context pointer. A SIMD task owns a private
save area for its lifetime. A section is a temporary loan on one CPU.
A vCPU runs on an ordinary host task and keeps its one guest save area.

| CPU state | Where the current values live | May a short section start? |
|---|---|---|
| Free | No live owner | Yes |
| Cached guest | GuestFp has a complete saved copy | Yes, invalidate the cached guest first |
| Host SIMD task | Live in registers until the task switches out | No, use the integer fallback |
| Short section | Live until the section closes | No, including in an interrupt |

During guest entry, execution and exit, keep the existing exclusion until
the guest save completes. No interrupt or NMI may borrow registers during
an ownership transition. A host SIMD worker cannot itself enter a guest.

## SIMD-1. Make ownership explicit

- [x] In [kernel/simd.cpp](../src/base/kernel/simd.cpp), track the CPU's
  state and preserve the unique guest ID used to skip a reload. Only the
  guest cache needs cross-CPU invalidation. A guest moving A → B → A must
  reload on A. A remote invalidation can clear only the matching guest ID.
- [x] Centralize the transitions used by sections, task switches and
  `hv on` / `hv off`. Keep local updates under interrupt exclusion and
  prevent migration during the transition. Bound that exclusion to the
  transition itself. Keep NMI paths scalar. Reject conflicting use before
  changing the live registers, control state or guest cache.
- [x] Extend `test_simd_section` to cover refusal, nesting and guest cache
  invalidation. Record the baseline switch cost, guest reload count and
  crypto throughput before adding task contexts.

## SIMD-2. Let a task opt in

- [x] Add a nullable context to [Task](../src/base/kernel/task.h). Add
  `spawn_with_simd` alongside [kcore's existing spawn calls](../src/crates/base/kcore/src/task.rs)
  through the task FFI and `rust_ffi.cpp`. Leave existing callers unchanged.
  Return a distinct error for an unsupported profile, unusable CPU set or
  allocation failure. Never silently run vector code with a weaker profile.
- [x] Select an immutable profile before publishing the task. Intersect
  the requested affinity with CPUs supporting every required instruction
  and the same state layout. Enforce eligibility on first placement,
  balancing, explicit affinity changes and CPU removal. Reject a change
  that would strand a task. Keep the common feature mask for short sections.
- [x] Allocate the aligned buffer outside scheduler locks, initialize it
  to clean architectural state and unwind every failed start. Scrub and
  release it on final task destruction after the last switch out. A handle
  can detach while the worker is still running. No allocation, waiting or
  fallible setup in the switch.
- [x] In [TaskQueue::switch_to](../src/base/kernel/sched.cpp), before
  `switch_context` and while interrupts are masked, branch only if either
  task has a context. Finish the outgoing save before the old task can
  become runnable elsewhere. Cover a new task's first dispatch too.

| Outgoing → incoming | Register work on a real switch |
|---|---|
| Ordinary → ordinary | None. Preserve any cached guest |
| Ordinary → SIMD | Invalidate cached guest, install host controls, restore incoming state |
| SIMD → ordinary | Save outgoing state, reset borrowed components and release ownership |
| SIMD → SIMD | Save outgoing state, restore incoming state and initialize any surplus components |

If the current task keeps the CPU, do nothing. Save eagerly on actual
switches. A task may block between calls or be preempted inside the
assembly. An interrupt handler running over a SIMD task gets `None` from
`Section::begin`, which [crypto](../src/crates/base/crypto/src/lib.rs)
already handles. Never wait for the interrupted task to release registers.

### Architecture and build boundaries

- [x] On [x86-64](../src/base/arch/x86_64/simd_x86.cpp) use standard
  XSAVE/XRSTOR with a 64-byte aligned area. Validate CPUID leaf 0xD
  offsets and lengths with checked arithmetic before enabling a profile.
  Start with x87, SSE including MXCSR, and AVX including YMM upper halves.
  Check AVX2 and FMA instruction support separately. A guest can leave a
  different XCR0 on the CPU. Set the required host mask before restoring
  a task and keep PKRU on the hypervisor's existing separate path. Retain
  the legacy FXSAVE/FXRSTOR path on machines without XSAVE.
- [x] On [arm64](../src/base/arch/arm64/simd_arm64.cpp) save and restore
  Q0–Q31, FPCR and FPSR. Keep SVE and SME outside the first profile.
- [x] Keep ordinary kernel and module code scalar. Pass a task-bound
  capability to the worker and require it in safe wrappers around
  reviewed assembly. Bind the capability to the entry call and make it
  neither `Send` nor `Sync`. Pass buffers and integer arguments across the ABI.
  Update the task FFI declarations and rebuild modules for the new export.
  Extend [check-simd.py](../scripts/check-simd.py) only for switch helpers
  and approved routines. Include a negative build test for an instruction
  outside those routines. Update the SIMD rule in CLAUDE.md and the
  scheduler, Rust and TLS guides when the new path lands.

## SIMD-3. Prove the first milestone

- [x] Run two workers with distinct register patterns on one CPU. Force a
  timer switch inside a vector loop, then sleep, wake and move A → B → A.
  Check every register and FP control flag in assembly across preemption.
  Respect the call ABI across voluntary waits. Compare the matrix result
  with a scalar reference. Check a fresh task starts clean after reuse.
- [ ] Exercise the four transitions, a decision to keep running, denied
  profiles, allocation failure, stop and unload. Interrupt a worker with
  crypto traffic and verify the integer fallback, then verify short
  sections work again. Alternate two guests with distinct YMM patterns,
  a host worker and a section on the same CPU. Verify a return through
  ordinary scalar code skips the guest reload and host SIMD use forces it.
- [x] Count task saves, restores, section refusals and guest reloads per
  CPU. Trace changes of ownership alongside [scheduler events](../docs/tracing.md)
  without logging register contents. An ordinary-only run must record
  zero task saves and restores.
  Measure actual switch cost separately from scheduler decisions. Compare
  interleaved before/after boots for throughput, wake latency including
  p99, TLS and guest entry cost. Publish CPU, build, affinity, sample
  counts and spread. Investigate regressions outside run-to-run variation.

## SIMD-4. AVX-512 on the host

- [x] Generalize the x86 layout used in SIMD-2. Keep the CPU's supported
  components, the task's requested profile and the VM's advertised model
  separate. Share the checked layout and dependency rules across host and
  hypervisor. Use the XSAVE rules in the [Intel architecture manuals](https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html).
  Check the actual instruction subsets each routine uses,
  including BW, VL, VNNI or BF16 where needed.
- [x] Enable XCR0 bits 5, 6 and 7 together with SSE and AVX. Preserve
  K0–K7, the upper parts of ZMM0–15 and all of ZMM16–31. Restore a clean
  initial image for components the incoming owner lacks before narrowing
  XCR0. `vzeroall` alone leaves ZMM16–31 and mask registers untouched.
- [ ] Alternate AVX2, AVX-512, section and guest use, including a guest
  that leaves AVX disabled. Verify clean first use, migration between
  eligible CPUs, rejection on an incompatible CPU and no stale lanes when
  the wider profile resumes. Compare throughput with the same AVX2 work.

## SIMD-5. AVX-512 in x86-64 VMs

- [x] Freeze a VM's profile across all its eligible host CPUs at creation.
  Keep the existing guest model as the default. Replace the first CPU's
  global `fp::offered()` answer for profile selection. Use the same profile
  for [CPUID](../src/crates/hypervisor/hv/src/policy.rs), [XSETBV](../src/crates/hypervisor/hv/src/cr.rs),
  state import and both VT-x and AMD-V entry paths. Report the profile
  and incompatible features in `hv info` and placement errors.
- [x] Replace GuestFp's fixed 832-byte area with a bounded, aligned
  allocation. Derive leaf 0xD's enabled, maximum and compacted sizes for
  the formats offered. Match leaf 7 to the switched state. Reject illegal
  guest XCR0 combinations architecturally. Preserve disabled components
  across a guest narrowing and later widening XCR0, including an intervening
  host worker or a different vCPU. Keep PKRU separate.
- [x] Update [vmstate](../src/crates/common/vm/vmstate/src/cpu.rs) and
  [migration](vm-migration.md) before exposing the profile. Retain the
  legacy profile and model comparison for old images. Test reading versions
  1–5 with their original 832-byte register images where present. Version
  new fields and initialize absent components. Include all exposed
  subleaves in the new model comparison, including leaf 7 subleaf 2.
  Refuse an incompatible destination before handover, even if the guest
  has temporarily disabled the feature.
- [ ] Validate size, layout, XSTATE_BV, reserved fields, MXCSR and profile
  before hardware restore. Reject partial or inconsistent state. Clear
  padding and unused bytes before export. Test ZMM and opmask patterns
  across exits, local save/restore and a live move. Test disallowed XSETBV,
  truncated images and a receiver with a narrower profile.

## SIMD-6. AMX on the host

- [x] Add an explicit AMX worker profile. Reserve tile configuration
  and data at spawn only for workers that request them. Validate XCR0
  bits 17 and 18 together, tile palette and instruction support. Account
  for the CPU's extended feature disable (XFD) mask when switching in and
  out. Keep the ordinary path free of tile allocation and XFD writes.
- [ ] Teach the link check about TMM operands and tile state instructions
  with implicit operands. Test preemption with live tiles, control state,
  migration, reset on exit and refusal on a CPU without AMX. Verify an
  INT8 matrix result against a scalar calculation on real hardware.

## SIMD-7. AMX in x86-64 VMs

- [x] Extend the basic CPUID range (currently through 0x16) for the AMX
  profile. Describe tile palettes and TMUL in leaves 0x1D and 0x1E.
  Include their subleaves in the CPU model. Virtualize IA32_XFD,
  IA32_XFD_ERR and the associated #NM delivery per vCPU. Restore host
  controls on every return path, including failed entry. Keep AMX hidden
  until the control state, tile contents and migration all work.
- [x] Raise the 4096-byte `XSAVE_MAX` with a checked upper bound. Tile
  data alone can take 8192 bytes. Check the total for all vCPUs and
  devices against [migwire](../src/crates/common/vm/migwire/src/lib.rs)
  limits. Version the additional MSR state, check imported tile configuration
  and test malformed state before allowing any restore.
- [ ] In a Linux guest exercise [AMX permission and first use](https://docs.kernel.org/arch/x86/xstate.html),
  #NM delivery, a tile calculation and a second vCPU with different XFD
  state. Repeat through save/restore and migration with live tiles. Confirm
  an older destination refuses the profile and the source keeps running.

## Verification and rollout

Use the applicable [project gates](../CLAUDE.md) and [test recipes](../docs/testing.md)
at each step. Record machine, CPU features, backend and any missing hardware
coverage with the results. A skipped instruction test leaves that profile
unverified. Start other hosts and old VMs with their existing profiles.

| Change | Checks to run |
|---|---|
| Task switching and sections | `make check`, both smoke boots including `UBSAN=1 RUSTUB=1`, x86-64 `SMOKE_CPU=max`, `test_simd_section`, crypto self-tests, scheduler probes, [tracing](../tests/trace-test.py) and [idle waits](../tests/idle-wait-test.py) |
| Section users | `net-fuzz.py` AEAD, TLS and SSH, `hv-fuzz.py` tunnel and vnetwire, arm64 `sshd-test.py`, interleaved `tlsbench.py` runs |
| Guest registers | [hv-test.py](../tests/hv-test.py) avx and pkru plus new register tests, `hv-fuzz.py` policy and platform, Linux guests on VT-x and AMD-V as supported |
| Snapshots and migration | `hv-fuzz.py` vmstate, migwire and handover, `hv-linux-test.py --save --cpus 2` and [live and cold migration](../tests/vm-migration-test.py) |

Keep the milestones independently reviewable. Ship the opt-in task path
after SIMD-3. Enable each wider profile separately only after its own
register, isolation and performance checks. The host can run workers
while guests retain the previous CPU model.
