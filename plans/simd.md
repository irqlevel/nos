# SIMD state for host tasks and guests

**Proposed.** The first milestone (SIMD-1 through SIMD-3) lets a worker
run a long vector calculation across timer preemption, sleep and migration.
When both tasks are ordinary, the switch checks two pointers and moves
no vector state. Keep the existing guest CPU model through this milestone.

Start with AVX2 on x86-64 and NEON on arm64. The two
[Y4N hosts](../docs/real-hardware.md#yandex-y4n-with-two-epyc-7713-processors)
can exercise the AVX2 path today. AVX-512 and AMX each get a separate host
and guest milestone on hardware that supports them. A small matrix kernel
is enough to demonstrate preemptible inference work. Model loading, an
inference engine, user processes and arm64 guest support are separate work.

| Deliverable | Steps | Rough effort for one developer |
|---|---|---|
| Preemptible host workers and isolation tests | SIMD-1 → SIMD-2 → SIMD-3 | 9–15 working days |
| AVX-512 workers and guests | SIMD-4 → SIMD-5 | 8–15 working days |
| AMX workers and guests | SIMD-6 → SIMD-7 | 13–27 working days |

These are planning estimates assuming access to the test hardware.
SIMD-6 can start once SIMD-4 provides the common layout. SIMD-7 also
needs the guest profile and snapshot changes in SIMD-5.

## Who owns the registers

Today [short sections](../docs/tls.md) lend a CPU's registers to crypto
with preemption disabled. [GuestFp](../src/crates/hypervisor/hvarch/src/x86/fp.rs)
saves on return from guest execution. It can skip a restore when the same
CPU still holds that vCPU's registers. The [scheduler](../docs/scheduler.md)
switches integer context only.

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

- [ ] In [kernel/simd.cpp](../src/base/kernel/simd.cpp), track the CPU's
  state and preserve the unique guest ID used to skip a reload. Only the
  guest cache needs cross-CPU invalidation. A guest moving A → B → A must
  reload on A. A remote invalidation can clear only the matching guest ID.
- [ ] Centralize the transitions used by sections, task switches and
  `hv on` / `hv off`. Keep local updates under interrupt exclusion and
  prevent migration during the transition. Bound that exclusion to the
  transition itself. Keep NMI paths scalar. Reject conflicting use before
  changing the live registers, control state or guest cache.
- [ ] Extend `test_simd_section` to cover refusal, nesting and guest cache
  invalidation. Record the baseline switch cost, guest reload count and
  crypto throughput before adding task contexts.

## SIMD-2. Let a task opt in

- [ ] Add a nullable context to [Task](../src/base/kernel/task.h). Add
  `spawn_with_simd` alongside [kcore's existing spawn calls](../src/crates/base/kcore/src/task.rs)
  through the task FFI and `rust_ffi.cpp`. Leave existing callers unchanged.
  Return a distinct error for an unsupported profile, unusable CPU set or
  allocation failure. Never silently run vector code with a weaker profile.
- [ ] Select an immutable profile before publishing the task. Intersect
  the requested affinity with CPUs supporting every required instruction
  and the same state layout. Enforce eligibility on first placement,
  balancing, explicit affinity changes and CPU removal. Reject a change
  that would strand a task. Keep the common feature mask for short sections.
- [ ] Allocate the aligned buffer outside scheduler locks, initialize it
  to clean architectural state and unwind every failed start. Scrub and
  release it on final task destruction after the last switch out. A handle
  can detach while the worker is still running. No allocation, waiting or
  fallible setup in the switch.
- [ ] In [TaskQueue::switch_to](../src/base/kernel/sched.cpp), before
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

- [ ] On [x86-64](../src/base/arch/x86_64/simd_x86.cpp) use standard
  XSAVE/XRSTOR with a 64-byte aligned area. Validate CPUID leaf 0xD
  offsets and lengths with checked arithmetic before enabling a profile.
  Start with x87, SSE including MXCSR, and AVX including YMM upper halves.
  Check AVX2 and FMA instruction support separately. A guest can leave a
  different XCR0 on the CPU. Set the required host mask before restoring
  a task and keep PKRU on the hypervisor's existing separate path. Retain
  the legacy FXSAVE/FXRSTOR path on machines without XSAVE.
- [ ] On [arm64](../src/base/arch/arm64/simd_arm64.cpp) save and restore
  Q0–Q31, FPCR and FPSR. Keep SVE and SME outside the first profile.
- [ ] Keep ordinary kernel and module code scalar. Pass a task-bound
  capability to the worker and require it in safe wrappers around
  reviewed assembly. Bind the capability to the entry call and make it
  neither `Send` nor `Sync`. Pass buffers and integer arguments across the ABI.
  Update the task FFI declarations and rebuild modules for the new export.
  Extend [check-simd.py](../scripts/check-simd.py) only for switch helpers
  and approved routines. Include a negative build test for an instruction
  outside those routines. Update the SIMD rule in CLAUDE.md and the
  scheduler, Rust and TLS guides when the new path lands.

## SIMD-3. Prove the first milestone

- [ ] Run two workers with distinct register patterns on one CPU. Force a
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
- [ ] Count task saves, restores, section refusals and guest reloads per
  CPU. Trace changes of ownership alongside [scheduler events](../docs/tracing.md)
  without logging register contents. An ordinary-only run must record
  zero task saves and restores.
  Measure actual switch cost separately from scheduler decisions. Compare
  interleaved before/after boots for throughput, wake latency including
  p99, TLS and guest entry cost. Publish CPU, build, affinity, sample
  counts and spread. Investigate regressions outside run-to-run variation.

## SIMD-4. AVX-512 on the host

- [ ] Generalize the x86 layout used in SIMD-2. Keep the CPU's supported
  components, the task's requested profile and the VM's advertised model
  separate. Share the checked layout and dependency rules across host and
  hypervisor. Use the XSAVE rules in the [Intel architecture manuals](https://www.intel.com/content/www/us/en/developer/articles/technical/intel-sdm.html).
  Check the actual instruction subsets each routine uses,
  including BW, VL, VNNI or BF16 where needed.
- [ ] Enable XCR0 bits 5, 6 and 7 together with SSE and AVX. Preserve
  K0–K7, the upper parts of ZMM0–15 and all of ZMM16–31. Restore a clean
  initial image for components the incoming owner lacks before narrowing
  XCR0. `vzeroall` alone leaves ZMM16–31 and mask registers untouched.
- [ ] Alternate AVX2, AVX-512, section and guest use, including a guest
  that leaves AVX disabled. Verify clean first use, migration between
  eligible CPUs, rejection on an incompatible CPU and no stale lanes when
  the wider profile resumes. Compare throughput with the same AVX2 work.

## SIMD-5. AVX-512 in x86-64 VMs

- [ ] Freeze a VM's profile across all its eligible host CPUs at creation.
  Keep the existing guest model as the default. Replace the first CPU's
  global `fp::offered()` answer for profile selection. Use the same profile
  for [CPUID](../src/crates/hypervisor/hv/src/policy.rs), [XSETBV](../src/crates/hypervisor/hv/src/cr.rs),
  state import and both VT-x and AMD-V entry paths. Report the profile
  and incompatible features in `hv info` and placement errors.
- [ ] Replace GuestFp's fixed 832-byte area with a bounded, aligned
  allocation. Derive leaf 0xD's enabled, maximum and compacted sizes for
  the formats offered. Match leaf 7 to the switched state. Reject illegal
  guest XCR0 combinations architecturally. Preserve disabled components
  across a guest narrowing and later widening XCR0, including an intervening
  host worker or a different vCPU. Keep PKRU separate.
- [ ] Update [vmstate](../src/crates/common/vm/vmstate/src/cpu.rs) and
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

- [ ] Add an explicit AMX worker profile. Reserve tile configuration
  and data at spawn only for workers that request them. Validate XCR0
  bits 17 and 18 together, tile palette and instruction support. Account
  for the CPU's extended feature disable (XFD) mask when switching in and
  out. Keep the ordinary path free of tile allocation and XFD writes.
- [ ] Teach the link check about TMM operands and tile state instructions
  with implicit operands. Test preemption with live tiles, control state,
  migration, reset on exit and refusal on a CPU without AMX. Verify an
  INT8 matrix result against a scalar calculation on real hardware.

## SIMD-7. AMX in x86-64 VMs

- [ ] Extend the basic CPUID range (currently through 0x16) for the AMX
  profile. Describe tile palettes and TMUL in leaves 0x1D and 0x1E.
  Include their subleaves in the CPU model. Virtualize IA32_XFD,
  IA32_XFD_ERR and the associated #NM delivery per vCPU. Restore host
  controls on every return path, including failed entry. Keep AMX hidden
  until the control state, tile contents and migration all work.
- [ ] Raise the 4096-byte `XSAVE_MAX` with a checked upper bound. Tile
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
