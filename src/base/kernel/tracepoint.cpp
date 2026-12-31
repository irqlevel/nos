#include "tracepoint.h"
#include "trace_ring.h"
#include "trace_window.h"

#include "cmd.h"
#include "cpu.h"
#include "klog.h"
#include "mutex.h"
#include "panic.h"
#include "preempt.h"
#include "task.h"
#include "time.h"
#include <hal/barrier.h>
#include <hal/cpu.h>
#include <hal/irqchip.h>
#include <mm/new.h>

static const u32 FILE_OPEN_WRITE = 1;
static const u32 FILE_OPEN_CREATE = 2;
static const u32 FILE_OPEN_EXCLUSIVE = 8;

extern "C" {
ulong kernel_file_open_flags(ulong owner, const char* path, ulong path_len, u32 flags);
long kernel_file_pwrite_grow(ulong file, u64 offset, const void* data, ulong len);
int kernel_file_fsync(ulong file);
void kernel_file_close(ulong file);
int kernel_file_remove(const char* path, ulong path_len);
int kernel_dir_create(const char* path, ulong path_len);
}

namespace kernel
{
namespace tp
{

u8 enabled[COUNT] = {};

/* `trace freeze wakeup>N`: a wakeup that waited longer than N ns freezes the
   rings where they are. 0 while none is armed; the scheduler reads it on
   every wakeup through wakeup_trigger_armed(), so it is tp's and not the
   file's. */
u64 wakeup_trigger_ns = 0;

namespace
{

const ulong TAG = 'Trce';
const ulong USECS_IN_SEC = consts::NANO_SECS_IN_SEC / consts::NANO_SECS_IN_USEC;

/* ---- the events ---- */

static_assert(sizeof(Test) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");

const Field TEST_FIELDS[] = {
    { "seq", __builtin_offsetof(Test, seq), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "value", __builtin_offsetof(Test, value), sizeof(u64), Kind::Hex, nullptr, 0 },
};

/* ---- the scheduler's events ----
   A payload is 40 bytes: a task said by its pid and up to 12 bytes of its
   name is 16, so a switch -- two of them, a CPU's id and two flags -- is
   38, padded to the slot's 40; a CPU or a slice is one word of 4. A name is
   written once, when the task is made, and never moved: what a record holds
   of one is what it was called. */

static_assert(sizeof(SchedSwitch) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(SchedWakeup) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(SchedBlock) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(SchedMigrate) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(SchedNew) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(SchedExit) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(SchedIpi) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(SchedPreemptDeferred) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(Idle) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(SchedSlice) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");

const char* const SCHED_REASONS[] = { "voluntary", "yield", "preempt" };
const char* const SWITCH_STATES[] = { "runnable", "blocked", "sleeping", "exited" };

const Field SCHED_SWITCH_FIELDS[] = {
    { "prev_pid", __builtin_offsetof(SchedSwitch, prev_pid), sizeof(u32), Kind::Pid, nullptr, 0 },
    { "prev_comm", __builtin_offsetof(SchedSwitch, prev_comm), COMM_BYTES, Kind::Comm, nullptr, 0 },
    { "next_pid", __builtin_offsetof(SchedSwitch, next_pid), sizeof(u32), Kind::Pid, nullptr, 0 },
    { "next_comm", __builtin_offsetof(SchedSwitch, next_comm), COMM_BYTES, Kind::Comm, nullptr, 0 },
    { "next_cpu", __builtin_offsetof(SchedSwitch, next_cpu), sizeof(u32), Kind::Cpu, nullptr, 0 },
    { "prev_state", __builtin_offsetof(SchedSwitch, prev_state), sizeof(u8), Kind::Enum,
      SWITCH_STATES, sizeof(SWITCH_STATES) / sizeof(SWITCH_STATES[0]) },
    { "reason", __builtin_offsetof(SchedSwitch, reason), sizeof(u8), Kind::Enum,
      SCHED_REASONS, sizeof(SCHED_REASONS) / sizeof(SCHED_REASONS[0]) },
};

const Field SCHED_WAKEUP_FIELDS[] = {
    { "pid", __builtin_offsetof(SchedWakeup, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
    { "comm", __builtin_offsetof(SchedWakeup, comm), COMM_BYTES, Kind::Comm, nullptr, 0 },
    { "cpu", __builtin_offsetof(SchedWakeup, cpu), sizeof(u32), Kind::Cpu, nullptr, 0 },
    /* 1: its deadline came; 0: someone's unblock() */
    { "deadline", __builtin_offsetof(SchedWakeup, deadline), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    /* Who woke it: the task the waker ran on -- the one an interrupt landed
       on, for a wakeup from an interrupt's context */
    { "waker_pid", __builtin_offsetof(SchedWakeup, waker_pid), sizeof(u32), Kind::Pid, nullptr, 0 },
    /* A deadline's: how late the sleep list was walked past it -- the wait
       is counted from the deadline */
    { "late_ns", __builtin_offsetof(SchedWakeup, late_ns), sizeof(u32), Kind::Ns, nullptr, 0 },
};

const Field SCHED_BLOCK_FIELDS[] = {
    { "pid", __builtin_offsetof(SchedBlock, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
    { "comm", __builtin_offsetof(SchedBlock, comm), COMM_BYTES, Kind::Comm, nullptr, 0 },
    { "cpu", __builtin_offsetof(SchedBlock, cpu), sizeof(u32), Kind::Cpu, nullptr, 0 },
    /* 1: asleep until a deadline (sleep, Event::wait_for); 0: waiting on
       someone else's wakeup */
    { "deadline", __builtin_offsetof(SchedBlock, deadline), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    /* How long it was on a CPU this time */
    { "ran_ns", __builtin_offsetof(SchedBlock, ran_ns), sizeof(u32), Kind::Ns, nullptr, 0 },
};

const Field SCHED_MIGRATE_FIELDS[] = {
    { "pid", __builtin_offsetof(SchedMigrate, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
    { "comm", __builtin_offsetof(SchedMigrate, comm), COMM_BYTES, Kind::Comm, nullptr, 0 },
    { "from", __builtin_offsetof(SchedMigrate, from), sizeof(u32), Kind::Cpu, nullptr, 0 },
    { "to", __builtin_offsetof(SchedMigrate, to), sizeof(u32), Kind::Cpu, nullptr, 0 },
};

const Field SCHED_NEW_FIELDS[] = {
    { "pid", __builtin_offsetof(SchedNew, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
    { "comm", __builtin_offsetof(SchedNew, comm), COMM_BYTES, Kind::Comm, nullptr, 0 },
    { "cpu", __builtin_offsetof(SchedNew, cpu), sizeof(u32), Kind::Cpu, nullptr, 0 },
};

const Field SCHED_EXIT_FIELDS[] = {
    { "pid", __builtin_offsetof(SchedExit, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
    { "comm", __builtin_offsetof(SchedExit, comm), COMM_BYTES, Kind::Comm, nullptr, 0 },
    { "cpu", __builtin_offsetof(SchedExit, cpu), sizeof(u32), Kind::Cpu, nullptr, 0 },
};

const Field SCHED_IPI_FIELDS[] = {
    { "cpu", __builtin_offsetof(SchedIpi, cpu), sizeof(u32), Kind::Cpu, nullptr, 0 },
    /* What queued work the interrupt found to run (process_ipi_tasks) */
    { "tasks", __builtin_offsetof(SchedIpi, tasks), sizeof(u32), Kind::Unsigned, nullptr, 0 },
};

const Field SCHED_PREEMPT_DEFERRED_FIELDS[] = {
    { "pid", __builtin_offsetof(SchedPreemptDeferred, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
    { "comm", __builtin_offsetof(SchedPreemptDeferred, comm), COMM_BYTES, Kind::Comm, nullptr, 0 },
    { "cpu", __builtin_offsetof(SchedPreemptDeferred, cpu), sizeof(u32), Kind::Cpu, nullptr, 0 },
    /* Its preempt_disable_counter_ as the reschedule found it: a lock, most
       likely, whose holder was still in it */
    { "count", __builtin_offsetof(SchedPreemptDeferred, count), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "idle", __builtin_offsetof(SchedPreemptDeferred, idle), sizeof(u8), Kind::Unsigned, nullptr, 0 },
};

const Field IDLE_FIELDS[] = {
    { "cpu", __builtin_offsetof(Idle, cpu), sizeof(u32), Kind::Cpu, nullptr, 0 },
    { "pid", __builtin_offsetof(Idle, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field SCHED_SLICE_FIELDS[] = {
    { "cpu", __builtin_offsetof(SchedSlice, cpu), sizeof(u32), Kind::Cpu, nullptr, 0 },
    { "pid", __builtin_offsetof(SchedSlice, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
    /* How long from now the current one's slice ends */
    { "slice_ns", __builtin_offsetof(SchedSlice, slice_ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    /* The tasks the queue had that could run */
    { "runnable", __builtin_offsetof(SchedSlice, runnable), sizeof(u32), Kind::Unsigned, nullptr, 0 },
};

/* ---- the hypervisor's events ----
   Their sites are the hv module's Rust, whose payloads (base/kcore/src/trace/
   events.rs) every boot holds to these, an enumeration's names included:
   a name changed here alone, or there alone, is a failed boot. Each field's
   order here is the order it prints in; its offset is the payload's own. A
   time of 4.29 s or more is held at that, the most a u32 of ns has. */

static_assert(sizeof(HvExit) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(HvInject) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(HvHalt) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(HvWake) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(HvTimer) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(HvRing) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");

/* hv's `Exit`, a value a kind (src/crates/hypervisor/hv/src/svm.rs) */
const char* const HV_EXIT_REASONS[] = { "host", "kicked", "io", "hlt", "cpuid", "msr", "hypercall", "irq_window",
    "nmi_window", "npf", "exception", "machine_check", "shutdown", "invalid", "cr8", "cr0", "cr4", "dr", "eoi",
    "pause", "undefined", "other" };
const char* const HV_INJECT_KINDS[] = { "exception", "nmi", "pic", "apic", "window" };
const char* const HV_HALT_UNTIL[] = { "timer", "pit", "device", "deadline", "nothing" };
const char* const HV_WAKE_HOW[] = { "polled", "rung", "timed", "advanced" };
/* The run loop's `Step` before the round that found the edge: what made the
   interrupt late, when it was */
const char* const HV_TIMER_HOW[] = { "nothing", "woke_late", "woke_on_time", "not_slept_for", "spun", "off_cpu",
    "host", "exit", "other" };
const char* const HV_RING_HOW[] = { "rung", "polling", "notified", "signalled" };

const Field HV_EXIT_FIELDS[] = {
    /* The guest's CPU, by its number in its guest */
    { "vcpu", __builtin_offsetof(HvExit, vcpu), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    /* Its task, which tells one VM's CPU 0 from another's */
    { "pid", __builtin_offsetof(HvExit, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
    { "reason", __builtin_offsetof(HvExit, reason), sizeof(u8), Kind::Enum,
      HV_EXIT_REASONS, sizeof(HV_EXIT_REASONS) / sizeof(HV_EXIT_REASONS[0]) },
    /* What it was about, by its reason: io a port, msr an MSR, npf a guest
       physical address, exception and eoi a vector, cpuid a leaf,
       hypercall RAX, cr0 the value, cr4 and cr8 the general-purpose
       register's number (0xFF where the instruction is decoded for it), dr
       the debug register's; host the host's vector that took it out --
       VT-x's, 0 under AMD-V, which does not say; other AMD-V's exit code
       for an instruction both extensions stop a guest at, and the CPU's own
       exit code for the rest -- VT-x's basic reason where info is 1 */
    { "detail", __builtin_offsetof(HvExit, detail), sizeof(u64), Kind::Hex, nullptr, 0 },
    /* And more, by its reason: io its size, 0x100 an IN, 0x200 a string,
       0x400 REP; msr, cr0, cr4, cr8 and dr 1 for a write; cpuid the
       subleaf; npf and exception the error code; other 1 for VT-x's own
       exit reason */
    { "info", __builtin_offsetof(HvExit, info), sizeof(u32), Kind::Hex, nullptr, 0 },
    /* In the guest: from its entry -- vmrun, vmlaunch, vmresume -- to its
       exit, as the cycle counter has them; 0 for one kicked, never entered */
    { "guest_ns", __builtin_offsetof(HvExit, guest_ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    /* Out of the guest before that entry: from the exit before it -- the
       host's handling of it, the loop's look, a halt's sleep; 0 when that
       one was not timed, the event having been off */
    { "out_ns", __builtin_offsetof(HvExit, out_ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    /* From the exit to this record: the host's interrupt it was for, taken
       first, and anything that ran in its wake. Held as the counter's low
       half at the exit (0: not timed) and read back as the nanoseconds from
       it to the record's stamp (Kind::Since), so that the exit's site reads
       no counter for it */
    { "since_ns", __builtin_offsetof(HvExit, since_ns), sizeof(u32), Kind::Since, nullptr, 0 },
    { "rip", __builtin_offsetof(HvExit, rip), sizeof(u64), Kind::Hex, nullptr, 0 },
};

const Field HV_INJECT_FIELDS[] = {
    { "vcpu", __builtin_offsetof(HvInject, vcpu), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "pid", __builtin_offsetof(HvInject, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
    /* exception one of its own given back, nmi, pic the 8259's through
       LINT0, apic its local APIC's; window none can go in, and the CPU is
       to exit when one can */
    { "kind", __builtin_offsetof(HvInject, kind), sizeof(u8), Kind::Enum,
      HV_INJECT_KINDS, sizeof(HV_INJECT_KINDS) / sizeof(HV_INJECT_KINDS[0]) },
    { "vector", __builtin_offsetof(HvInject, vector), sizeof(u8), Kind::Hex, nullptr, 0 },
};

const Field HV_HALT_FIELDS[] = {
    { "vcpu", __builtin_offsetof(HvHalt, vcpu), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "pid", __builtin_offsetof(HvHalt, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
    /* What its sleep ends at: its APIC timer's edge, the PIT's, the
       devices' next round, the end of its run, or nothing armed -- the
       longest it waits without a look */
    { "until", __builtin_offsetof(HvHalt, until), sizeof(u8), Kind::Enum,
      HV_HALT_UNTIL, sizeof(HV_HALT_UNTIL) / sizeof(HV_HALT_UNTIL[0]) },
    { "wait_ns", __builtin_offsetof(HvHalt, wait_ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    /* The spin for a ring it tries first: 0 for none */
    { "poll_ns", __builtin_offsetof(HvHalt, poll_ns), sizeof(u32), Kind::Ns, nullptr, 0 },
};

const Field HV_WAKE_FIELDS[] = {
    { "vcpu", __builtin_offsetof(HvWake, vcpu), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "pid", __builtin_offsetof(HvWake, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
    /* polled: rung within the spin; rung: while asleep; timed: its time
       came; advanced: woke short of its timer's edge and spun the rest */
    { "how", __builtin_offsetof(HvWake, how), sizeof(u8), Kind::Enum,
      HV_WAKE_HOW, sizeof(HV_WAKE_HOW) / sizeof(HV_WAKE_HOW[0]) },
    /* The halt, from its look to now: the spin, the sleep and the wake */
    { "halted_ns", __builtin_offsetof(HvWake, halted_ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    /* How long past the time it slept to it woke: the host's wake of it */
    { "late_ns", __builtin_offsetof(HvWake, late_ns), sizeof(u32), Kind::Ns, nullptr, 0 },
};

const Field HV_TIMER_FIELDS[] = {
    { "vcpu", __builtin_offsetof(HvTimer, vcpu), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "pid", __builtin_offsetof(HvTimer, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
    /* What its task did before the round that found the edge */
    { "how", __builtin_offsetof(HvTimer, how), sizeof(u8), Kind::Enum,
      HV_TIMER_HOW, sizeof(HV_TIMER_HOW) / sizeof(HV_TIMER_HOW[0]) },
    /* How long past its edge its interrupt was asked for */
    { "late_ns", __builtin_offsetof(HvTimer, late_ns), sizeof(u32), Kind::Ns, nullptr, 0 },
};

/* ---- a guest disk's events ----
   Its request from the guest's virtio disk to the device and back: taken
   by the device (blk_submit), picked up by the disk's task (disk_start),
   served -- by the image's commands (bio_submit, bio_done), or then and
   there (image_sync), with what written over unwritten extents noted
   (image_note) and the journal committed (ext4_commit) -- done in the task
   (disk_done) and given back to the guest (blk_complete). */

static_assert(sizeof(BlkSubmit) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(BlkComplete) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(DiskStart) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(DiskDone) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(ImageSync) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(ImageNote) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(BioSubmit) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(BioDone) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(Ext4Commit) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");

/* hv's `Op`, a request's (src/crates/hypervisor/hv/src/devices/blk.rs) */
const char* const BLK_OPS[] = { "read", "write", "flush", "discard", "write_zeroes" };
/* How the disk's task served a request: with the device and reaped, done
   by the image's start then and there, or a command served on its own */
const char* const DISK_HOW[] = { "async", "at_once", "command" };
/* Why ext4 committed its group (kcore's `CommitWhy`): a sync, its age, the
   next transaction's room, an allocation wanting what it freed, no task to
   commit it later, the unmount */
const char* const EXT4_COMMIT_WHY[] = { "sync", "age", "full", "room", "alone", "unmount" };

const Field BLK_SUBMIT_FIELDS[] = {
    /* Its disk, vda 0, and its slot: a request is said by the two */
    { "disk", __builtin_offsetof(BlkSubmit, disk), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "slot", __builtin_offsetof(BlkSubmit, slot), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "op", __builtin_offsetof(BlkSubmit, op), sizeof(u8), Kind::Enum, BLK_OPS, sizeof(BLK_OPS) / sizeof(BLK_OPS[0]) },
    /* Where on the disk, and how many bytes: a read's or a write's; a
       discard's or a write of zeros' len the bytes of its table of ranges,
       16 a range, at offset 0; a flush's both 0 */
    { "offset", __builtin_offsetof(BlkSubmit, offset), sizeof(u64), Kind::Hex, nullptr, 0 },
    { "len", __builtin_offsetof(BlkSubmit, len), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    /* The task that took it off the ring: a vCPU's, its notify's or the
       first CPU's round */
    { "pid", __builtin_offsetof(BlkSubmit, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field BLK_COMPLETE_FIELDS[] = {
    { "disk", __builtin_offsetof(BlkComplete, disk), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "slot", __builtin_offsetof(BlkComplete, slot), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "op", __builtin_offsetof(BlkComplete, op), sizeof(u8), Kind::Enum, BLK_OPS,
      sizeof(BLK_OPS) / sizeof(BLK_OPS[0]) },
    { "ok", __builtin_offsetof(BlkComplete, ok), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "offset", __builtin_offsetof(BlkComplete, offset), sizeof(u64), Kind::Hex, nullptr, 0 },
    { "len", __builtin_offsetof(BlkComplete, len), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    /* The task that gave it back: the first CPU's, whose round does the
       devices' work */
    { "pid", __builtin_offsetof(BlkComplete, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field DISK_START_FIELDS[] = {
    { "disk", __builtin_offsetof(DiskStart, disk), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "slot", __builtin_offsetof(DiskStart, slot), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "op", __builtin_offsetof(DiskStart, op), sizeof(u8), Kind::Enum, BLK_OPS, sizeof(BLK_OPS) / sizeof(BLK_OPS[0]) },
    { "offset", __builtin_offsetof(DiskStart, offset), sizeof(u64), Kind::Hex, nullptr, 0 },
    { "len", __builtin_offsetof(DiskStart, len), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    /* The disk's task, hv/<vm>/vd<letter> */
    { "pid", __builtin_offsetof(DiskStart, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field DISK_DONE_FIELDS[] = {
    { "disk", __builtin_offsetof(DiskDone, disk), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "slot", __builtin_offsetof(DiskDone, slot), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "op", __builtin_offsetof(DiskDone, op), sizeof(u8), Kind::Enum, BLK_OPS, sizeof(BLK_OPS) / sizeof(BLK_OPS[0]) },
    { "how", __builtin_offsetof(DiskDone, how), sizeof(u8), Kind::Enum, DISK_HOW,
      sizeof(DISK_HOW) / sizeof(DISK_HOW[0]) },
    { "ok", __builtin_offsetof(DiskDone, ok), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "pid", __builtin_offsetof(DiskDone, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field IMAGE_SYNC_FIELDS[] = {
    /* A request the image served then and there, through its filesystem,
       after everything it had in flight: a write into a hole, one its
       blocks do not line up for, an image without a device of its own */
    { "write", __builtin_offsetof(ImageSync, write), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "offset", __builtin_offsetof(ImageSync, offset), sizeof(u64), Kind::Hex, nullptr, 0 },
    { "len", __builtin_offsetof(ImageSync, len), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "ok", __builtin_offsetof(ImageSync, ok), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    /* How long it took, the drain of what was in flight first included */
    { "ns", __builtin_offsetof(ImageSync, ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    { "pid", __builtin_offsetof(ImageSync, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field IMAGE_NOTE_FIELDS[] = {
    /* The image's blocks written over unwritten extents, kept until now --
       a batch of runs, `from` the first's first, `blocks` how many in all
       -- made written in its filesystem: a transaction of its, whose commit
       flushes the device first */
    { "from", __builtin_offsetof(ImageNote, from), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "blocks", __builtin_offsetof(ImageNote, blocks), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "ok", __builtin_offsetof(ImageNote, ok), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "ns", __builtin_offsetof(ImageNote, ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    { "pid", __builtin_offsetof(ImageNote, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field BIO_SUBMIT_FIELDS[] = {
    /* The queue's entry, and the buffer the command moves to or from */
    { "entry", __builtin_offsetof(BioSubmit, entry), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "buffer", __builtin_offsetof(BioSubmit, buffer), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "write", __builtin_offsetof(BioSubmit, write), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "sector", __builtin_offsetof(BioSubmit, sector), sizeof(u64), Kind::Hex, nullptr, 0 },
    { "count", __builtin_offsetof(BioSubmit, count), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    /* The queue's commands with the device, this one included */
    { "in_flight", __builtin_offsetof(BioSubmit, in_flight), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "pid", __builtin_offsetof(BioSubmit, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field BIO_DONE_FIELDS[] = {
    { "entry", __builtin_offsetof(BioDone, entry), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "buffer", __builtin_offsetof(BioDone, buffer), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "ok", __builtin_offsetof(BioDone, ok), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    /* 1: the device's driver would not take it, and it never went out --
       the record of the submit it ends was written before the handing */
    { "refused", __builtin_offsetof(BioDone, refused), sizeof(u8), Kind::Unsigned, nullptr, 0 },
};

const Field EXT4_COMMIT_FIELDS[] = {
    /* The transaction's sequence number, and the journal's blocks it took */
    { "seq", __builtin_offsetof(Ext4Commit, seq), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "blocks", __builtin_offsetof(Ext4Commit, blocks), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "ok", __builtin_offsetof(Ext4Commit, ok), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    /* Why the group went into the log now, and how many transactions were
       staged in it */
    { "why", __builtin_offsetof(Ext4Commit, why), sizeof(u8), Kind::Enum, EXT4_COMMIT_WHY,
      sizeof(EXT4_COMMIT_WHY) / sizeof(EXT4_COMMIT_WHY[0]) },
    { "txns", __builtin_offsetof(Ext4Commit, txns), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    /* How long it took, a checkpoint the journal needed for room first
       included, and that part alone */
    { "ns", __builtin_offsetof(Ext4Commit, ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    { "checkpoint_ns", __builtin_offsetof(Ext4Commit, checkpoint_ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    { "pid", __builtin_offsetof(Ext4Commit, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field HV_RING_FIELDS[] = {
    /* The guest CPU rung */
    { "vcpu", __builtin_offsetof(HvRing, vcpu), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    /* The task that rang it: another of its guest's CPUs', a device's, or
       the one an interrupt landed on */
    { "pid", __builtin_offsetof(HvRing, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
    /* rung: its event signalled and its kick sent; polling: found spinning
       for one, the word and the kick alone; notified: a posted interrupt,
       the CPU notified to take it in the guest; signalled: its event alone,
       for what waits for its next exit */
    { "how", __builtin_offsetof(HvRing, how), sizeof(u8), Kind::Enum,
      HV_RING_HOW, sizeof(HV_RING_HOW) / sizeof(HV_RING_HOW[0]) },
};

/* ---- TCP's events ----
   A connection's segments out and in, what its sender made of a loss, its
   round trips and its program's waits (layers/net/src/tcp.rs). A connection is said
   by its slot -- the same in every event -- and its two ports. */

static_assert(sizeof(TcpSend) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(TcpAck) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(TcpRecv) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(TcpLoss) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(TcpRtt) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(TcpWait) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(TcpOpen) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(TcpListen) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");

/* What sent a segment: new data, a recovery's copy, a loss probe, the
   timeout's, the handshake, the close, a reset, the persist timer's probe */
const char* const TCP_WHY[] = { "new", "again", "probe", "timeout", "handshake", "close", "reset", "persist" };
/* The sender's recovery as the segment went */
const char* const TCP_RECOVERY[] = { "none", "fast", "timeout" };
/* What became of a segment taken in: taken as the state machine has it; a
   copy of what had come already, answered with a D-SACK; outside the window
   (RFC 9293); an acknowledgement of nothing sent or of what is too old (RFC
   5961 5.2); a SYN on a synchronized connection; a reset taken; a reset not
   at RCV.NXT, answered */
const char* const TCP_VERDICT[] = { "taken", "copy", "outside", "bad_ack", "syn", "reset", "reset_refused" };
/* What the sender made of a loss: RACK found one and a recovery began, a
   recovery ended, a timeout, one found spurious, a recovery undone by
   D-SACKs, a loss probe that repaired a loss, a peer that reneged */
const char* const TCP_LOSS[] = { "recovery", "end", "timeout", "spurious", "undo", "probe_repair", "reneged" };
/* What a program's call waited for: room in the send buffer, the peer's
   window, the congestion window, what was lost going again first, room in
   the table of what is in flight, or data */
const char* const TCP_WAIT_FOR[] = { "buffer", "window", "cwnd", "lost", "table", "data" };
const char* const TCP_OPEN_WHAT[] = { "start", "arp", "slot", "ready", "timeout", "nic_error", "arp_error",
                                      "ephemeral_error", "slot_error" };
const char* const TCP_LISTEN_WHAT[] = { "listen", "accept", "timeout" };

const Field TCP_SEND_FIELDS[] = {
    { "slot", __builtin_offsetof(TcpSend, slot), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "lport", __builtin_offsetof(TcpSend, lport), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "rport", __builtin_offsetof(TcpSend, rport), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "why", __builtin_offsetof(TcpSend, why), sizeof(u8), Kind::Enum, TCP_WHY, sizeof(TCP_WHY) / sizeof(TCP_WHY[0]) },
    { "flags", __builtin_offsetof(TcpSend, flags), sizeof(u8), Kind::Hex, nullptr, 0 },
    { "seq", __builtin_offsetof(TcpSend, seq), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "len", __builtin_offsetof(TcpSend, len), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "ack", __builtin_offsetof(TcpSend, ack), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    /* The window field it offered, in units of two to this end's shift */
    { "wnd", __builtin_offsetof(TcpSend, wnd), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    /* The congestion window, and what was in flight against it as it went */
    { "cwnd", __builtin_offsetof(TcpSend, cwnd), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "pipe", __builtin_offsetof(TcpSend, pipe), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "recovery", __builtin_offsetof(TcpSend, recovery), sizeof(u8), Kind::Enum, TCP_RECOVERY,
      sizeof(TCP_RECOVERY) / sizeof(TCP_RECOVERY[0]) },
    /* Whose: a program's task, the timer's, or none -- the receive path's */
    { "pid", __builtin_offsetof(TcpSend, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field TCP_ACK_FIELDS[] = {
    { "slot", __builtin_offsetof(TcpAck, slot), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "lport", __builtin_offsetof(TcpAck, lport), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "rport", __builtin_offsetof(TcpAck, rport), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "ack", __builtin_offsetof(TcpAck, ack), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "wnd", __builtin_offsetof(TcpAck, wnd), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    /* The right edge of the window offered -- never short of an edge offered
       before -- and the room the receive buffer has: a promise past the room
       is data turned away */
    { "edge", __builtin_offsetof(TcpAck, edge), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "free", __builtin_offsetof(TcpAck, free), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    /* Its SACK blocks, a D-SACK among them first or not, and the stretches
       kept past a hole they are from */
    { "blocks", __builtin_offsetof(TcpAck, blocks), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "dsack", __builtin_offsetof(TcpAck, dsack), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "ooo", __builtin_offsetof(TcpAck, ooo), sizeof(u8), Kind::Unsigned, nullptr, 0 },
};

const Field TCP_RECV_FIELDS[] = {
    { "slot", __builtin_offsetof(TcpRecv, slot), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "lport", __builtin_offsetof(TcpRecv, lport), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "rport", __builtin_offsetof(TcpRecv, rport), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "verdict", __builtin_offsetof(TcpRecv, verdict), sizeof(u8), Kind::Enum, TCP_VERDICT,
      sizeof(TCP_VERDICT) / sizeof(TCP_VERDICT[0]) },
    { "flags", __builtin_offsetof(TcpRecv, flags), sizeof(u8), Kind::Hex, nullptr, 0 },
    { "seq", __builtin_offsetof(TcpRecv, seq), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "len", __builtin_offsetof(TcpRecv, len), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "ack", __builtin_offsetof(TcpRecv, ack), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "wnd", __builtin_offsetof(TcpRecv, wnd), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "sacks", __builtin_offsetof(TcpRecv, sacks), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    /* The receiver as the segment found it: RCV.NXT, the room in its buffer,
       and how far past RCV.NXT the window it last offered still reaches */
    { "rcv_nxt", __builtin_offsetof(TcpRecv, rcv_nxt), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "free", __builtin_offsetof(TcpRecv, free), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "owed", __builtin_offsetof(TcpRecv, owed), sizeof(u32), Kind::Unsigned, nullptr, 0 },
};

const Field TCP_LOSS_FIELDS[] = {
    { "slot", __builtin_offsetof(TcpLoss, slot), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "lport", __builtin_offsetof(TcpLoss, lport), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "rport", __builtin_offsetof(TcpLoss, rport), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "what", __builtin_offsetof(TcpLoss, what), sizeof(u8), Kind::Enum, TCP_LOSS,
      sizeof(TCP_LOSS) / sizeof(TCP_LOSS[0]) },
    /* The windows after it, and what is in flight: all of it, the part the
       peer holds past a hole, the part lost and not sent again */
    { "cwnd", __builtin_offsetof(TcpLoss, cwnd), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "ssthresh", __builtin_offsetof(TcpLoss, ssthresh), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "pipe", __builtin_offsetof(TcpLoss, pipe), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "sacked", __builtin_offsetof(TcpLoss, sacked), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "lost", __builtin_offsetof(TcpLoss, lost), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "una", __builtin_offsetof(TcpLoss, una), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "nxt", __builtin_offsetof(TcpLoss, nxt), sizeof(u32), Kind::Unsigned, nullptr, 0 },
};

const Field TCP_RTT_FIELDS[] = {
    { "slot", __builtin_offsetof(TcpRtt, slot), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "lport", __builtin_offsetof(TcpRtt, lport), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "rport", __builtin_offsetof(TcpRtt, rport), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    /* The round trip measured, and the estimate after it (RFC 6298) */
    { "sample_us", __builtin_offsetof(TcpRtt, sample_us), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "srtt_us", __builtin_offsetof(TcpRtt, srtt_us), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "rttvar_us", __builtin_offsetof(TcpRtt, rttvar_us), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "rto_ms", __builtin_offsetof(TcpRtt, rto_ms), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    /* RACK's least round trip, what its reordering window is counted in */
    { "min_rtt_us", __builtin_offsetof(TcpRtt, min_rtt_us), sizeof(u32), Kind::Unsigned, nullptr, 0 },
};

const Field TCP_WAIT_FIELDS[] = {
    { "slot", __builtin_offsetof(TcpWait, slot), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "lport", __builtin_offsetof(TcpWait, lport), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "rport", __builtin_offsetof(TcpWait, rport), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "what", __builtin_offsetof(TcpWait, what), sizeof(u8), Kind::Enum, TCP_WAIT_FOR,
      sizeof(TCP_WAIT_FOR) / sizeof(TCP_WAIT_FOR[0]) },
    /* How long the wait was, to the wake or the look that ended it */
    { "ns", __builtin_offsetof(TcpWait, ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    { "pid", __builtin_offsetof(TcpWait, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field TCP_OPEN_FIELDS[] = {
    { "ip", __builtin_offsetof(TcpOpen, ip), sizeof(u32), Kind::Ipv4, nullptr, 0 },
    { "lport", __builtin_offsetof(TcpOpen, lport), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "rport", __builtin_offsetof(TcpOpen, rport), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "slot", __builtin_offsetof(TcpOpen, slot), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "what", __builtin_offsetof(TcpOpen, what), sizeof(u8), Kind::Enum, TCP_OPEN_WHAT,
      sizeof(TCP_OPEN_WHAT) / sizeof(TCP_OPEN_WHAT[0]) },
    { "state", __builtin_offsetof(TcpOpen, state), sizeof(u8), Kind::Unsigned, nullptr, 0 },
};

const Field TCP_LISTEN_FIELDS[] = {
    { "port", __builtin_offsetof(TcpListen, port), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "slot", __builtin_offsetof(TcpListen, slot), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "what", __builtin_offsetof(TcpListen, what), sizeof(u8), Kind::Enum, TCP_LISTEN_WHAT,
      sizeof(TCP_LISTEN_WHAT) / sizeof(TCP_LISTEN_WHAT[0]) },
    { "backlog", __builtin_offsetof(TcpListen, backlog), sizeof(u8), Kind::Unsigned, nullptr, 0 },
};

/* A packet's way between a guest and another host (vnetio). */
static_assert(sizeof(VnetIo) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
const char* const VNET_IO_STAGE[] = { "tx_notify", "tx_pass", "tx_chain", "switch_tx", "tunnel_tx", "seal",
                                      "nic_tx", "nic_rx", "tunnel_rx", "open", "switch_rx", "guest_rx",
                                      "platform_io", "platform_poll" };
const Field VNET_IO_FIELDS[] = {
    { "id", __builtin_offsetof(VnetIo, id), sizeof(u64), Kind::Hex, nullptr, 0 },
    { "ns", __builtin_offsetof(VnetIo, ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    { "bytes", __builtin_offsetof(VnetIo, bytes), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "frames", __builtin_offsetof(VnetIo, frames), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "pair", __builtin_offsetof(VnetIo, pair), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "stage", __builtin_offsetof(VnetIo, stage), sizeof(u8), Kind::Enum, VNET_IO_STAGE,
      sizeof(VNET_IO_STAGE) / sizeof(VNET_IO_STAGE[0]) },
    { "port", __builtin_offsetof(VnetIo, port), sizeof(u8), Kind::Unsigned, nullptr, 0 },
};

/* ---- the firewalls' events ----
   A packet to or from a VM its firewall kept out, in the hv module's switch
   (modules/hypervisor/hv/src/net.rs), and a client the forward's relay held
   to it (Switch::lets_in). */

static_assert(sizeof(FwDeny) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");

/* Which way it went: to the VM, or from it */
const char* const FW_DIR[] = { "in", "out" };
/* What kept it out: a rule of its firewall's; the policy of its direction;
   an address not the VM's -- to it for another, or from it as another; an
   IPv4 fragment, which carries no ports; IPv4 that does not hold together;
   IPv6 its firewall does not let through; a port with no table or no
   firewall to judge it by */
const char* const FW_WHY[] = { "rule", "policy", "stray", "fragment", "broken", "ipv6", "unready" };

const Field FW_DENY_FIELDS[] = {
    /* The switch's port the VM is on, and its firewall's place there */
    { "port", __builtin_offsetof(FwDeny, port), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "place", __builtin_offsetof(FwDeny, place), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "dir", __builtin_offsetof(FwDeny, dir), sizeof(u8), Kind::Enum, FW_DIR, sizeof(FW_DIR) / sizeof(FW_DIR[0]) },
    { "why", __builtin_offsetof(FwDeny, why), sizeof(u8), Kind::Enum, FW_WHY, sizeof(FW_WHY) / sizeof(FW_WHY[0]) },
    /* The rule that kept it out, from 1; 0 where none did */
    { "rule", __builtin_offsetof(FwDeny, rule), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "proto", __builtin_offsetof(FwDeny, proto), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    /* The other end, and the VM's port and its: 0 where the packet has none */
    { "peer", __builtin_offsetof(FwDeny, peer), sizeof(u32), Kind::Ipv4, nullptr, 0 },
    { "lport", __builtin_offsetof(FwDeny, lport), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "rport", __builtin_offsetof(FwDeny, rport), sizeof(u16), Kind::Unsigned, nullptr, 0 },
};

/* ---- the tunnel's events ----
   vnet's tunnel between hosts, in the hv module
   (modules/hypervisor/hv/src/tunnel.rs): what it would not take or send,
   and its keys. */

static_assert(sizeof(TunnelDrop) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(TunnelKey) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");

/* What a datagram carried, by vnetwire's numbers -- none, for one that
   never had a header -- a port's packet to a port, to a gateway, from one,
   an echo, its answer */
const char* const TUNNEL_KIND[] = { "none", "port", "to_gateway", "from_gateway", "echo", "echo_answer" };
/* Why: from no host of the cluster's; under no key known, or with none to
   send by; a counter its window has seen; a tag that does not hold; what
   the table does not let through; no header; no room on the uplink or in
   the pool; no next hop known */
const char* const TUNNEL_WHY[] = { "unknown", "no_key", "replayed", "forged", "stale", "malformed", "no_room",
                                   "no_hop" };
/* A key given the host, one taken from it, its keys dropped -- a new
   instance of its hv's, or its going -- one asked of it, a host whose echoes
   stopped, a way that does not carry the networks' MTU */
const char* const TUNNEL_KEY[] = { "given", "taken", "dropped", "asked", "silent", "narrow" };

const Field TUNNEL_DROP_FIELDS[] = {
    { "peer", __builtin_offsetof(TunnelDrop, peer), sizeof(u32), Kind::Ipv4, nullptr, 0 },
    { "network", __builtin_offsetof(TunnelDrop, network), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "key", __builtin_offsetof(TunnelDrop, key), sizeof(u32), Kind::Hex, nullptr, 0 },
    { "counter", __builtin_offsetof(TunnelDrop, counter), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "peer_port", __builtin_offsetof(TunnelDrop, peer_port), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "kind", __builtin_offsetof(TunnelDrop, kind), sizeof(u8), Kind::Enum, TUNNEL_KIND,
      sizeof(TUNNEL_KIND) / sizeof(TUNNEL_KIND[0]) },
    { "why", __builtin_offsetof(TunnelDrop, why), sizeof(u8), Kind::Enum, TUNNEL_WHY,
      sizeof(TUNNEL_WHY) / sizeof(TUNNEL_WHY[0]) },
};

const Field TUNNEL_KEY_FIELDS[] = {
    { "peer", __builtin_offsetof(TunnelKey, peer), sizeof(u32), Kind::Ipv4, nullptr, 0 },
    { "number", __builtin_offsetof(TunnelKey, number), sizeof(u32), Kind::Hex, nullptr, 0 },
    { "peer_port", __builtin_offsetof(TunnelKey, peer_port), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "what", __builtin_offsetof(TunnelKey, what), sizeof(u8), Kind::Enum, TUNNEL_KEY,
      sizeof(TUNNEL_KEY) / sizeof(TUNNEL_KEY[0]) },
};

/* ---- a migration's events ----
   A VM moved between hosts' hv (modules/hypervisor/hv/src/migrate.rs): the
   old host's rounds, both sides' takes and ends, the new host's messages;
   and the run loop's TLB waits (hypervisor/hv/src/run.rs). */

static_assert(sizeof(MigRound) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(MigTake) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(MigEnd) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(MigRecv) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(MigSync) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");

/* Which side of a migration: the host it leaves, the one it comes to */
const char* const MIG_SIDE[] = { "old", "new" };
/* What NBS answered a take of a volume */
const char* const MIG_TOOK[] = { "took", "refused", "unknown" };
/* How a side's migration ended: the VM runs on the new host; runs on the
   old one; runs on neither, its volume's writer one that cannot run it;
   was refused before anything was paused; was given up before its Done */
const char* const MIG_HOW[] = { "there", "here", "stopped", "refused", "cancelled" };
/* A message the new host takes */
const char* const MIG_KIND[] = { "offer", "file", "pages", "state", "done", "cancel", "flows" };
/* What narrowed the table: the log begun, a round, the log over */
const char* const MIG_SYNC[] = { "start", "round", "stop" };

const Field MIG_ROUND_FIELDS[] = {
    { "id", __builtin_offsetof(MigRound, id), sizeof(u64), Kind::Hex, nullptr, 0 },
    { "round", __builtin_offsetof(MigRound, round), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "pages", __builtin_offsetof(MigRound, pages), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "zeros", __builtin_offsetof(MigRound, zeros), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "ms", __builtin_offsetof(MigRound, ms), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "marked", __builtin_offsetof(MigRound, marked), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "throttle", __builtin_offsetof(MigRound, throttle), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "last", __builtin_offsetof(MigRound, last), sizeof(u8), Kind::Unsigned, nullptr, 0 },
};

const Field MIG_TAKE_FIELDS[] = {
    { "id", __builtin_offsetof(MigTake, id), sizeof(u64), Kind::Hex, nullptr, 0 },
    { "generation", __builtin_offsetof(MigTake, generation), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "ms", __builtin_offsetof(MigTake, ms), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "side", __builtin_offsetof(MigTake, side), sizeof(u8), Kind::Enum, MIG_SIDE,
      sizeof(MIG_SIDE) / sizeof(MIG_SIDE[0]) },
    { "took", __builtin_offsetof(MigTake, took), sizeof(u8), Kind::Enum, MIG_TOOK,
      sizeof(MIG_TOOK) / sizeof(MIG_TOOK[0]) },
    { "disk", __builtin_offsetof(MigTake, disk), sizeof(u8), Kind::Unsigned, nullptr, 0 },
};

const Field MIG_END_FIELDS[] = {
    { "id", __builtin_offsetof(MigEnd, id), sizeof(u64), Kind::Hex, nullptr, 0 },
    { "paused_ms", __builtin_offsetof(MigEnd, paused_ms), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "rounds", __builtin_offsetof(MigEnd, rounds), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "mib", __builtin_offsetof(MigEnd, mib), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "side", __builtin_offsetof(MigEnd, side), sizeof(u8), Kind::Enum, MIG_SIDE,
      sizeof(MIG_SIDE) / sizeof(MIG_SIDE[0]) },
    { "how", __builtin_offsetof(MigEnd, how), sizeof(u8), Kind::Enum, MIG_HOW, sizeof(MIG_HOW) / sizeof(MIG_HOW[0]) },
};

const Field MIG_RECV_FIELDS[] = {
    { "id", __builtin_offsetof(MigRecv, id), sizeof(u64), Kind::Hex, nullptr, 0 },
    { "seq", __builtin_offsetof(MigRecv, seq), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "bytes", __builtin_offsetof(MigRecv, bytes), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "ns", __builtin_offsetof(MigRecv, ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    { "kind", __builtin_offsetof(MigRecv, kind), sizeof(u8), Kind::Enum, MIG_KIND,
      sizeof(MIG_KIND) / sizeof(MIG_KIND[0]) },
};

const Field MIG_SYNC_FIELDS[] = {
    { "table", __builtin_offsetof(MigSync, table), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "narrow_ns", __builtin_offsetof(MigSync, narrow_ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    { "wait_ns", __builtin_offsetof(MigSync, wait_ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    { "pages", __builtin_offsetof(MigSync, pages), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "cpus", __builtin_offsetof(MigSync, cpus), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "what", __builtin_offsetof(MigSync, what), sizeof(u8), Kind::Enum, MIG_SYNC,
      sizeof(MIG_SYNC) / sizeof(MIG_SYNC[0]) },
};

/* ---- the memory's events ---- */

static_assert(sizeof(MmZero) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");

/* What ended a zeroing task's batch (MmZeroEnd) */
const char* const MM_ZERO_END[] = { "full", "none", "busy", "stop" };

const Field MM_ZERO_FIELDS[] = {
    { "cpu", __builtin_offsetof(MmZero, cpu), sizeof(u32), Kind::Cpu, nullptr, 0 },
    /* 4 KiB pages off the other free list onto the zeroed one */
    { "pages", __builtin_offsetof(MmZero, pages), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    /* Pages of the huge pool's free blocks */
    { "huge_pages", __builtin_offsetof(MmZero, huge_pages), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "ns", __builtin_offsetof(MmZero, ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    { "end", __builtin_offsetof(MmZero, end), sizeof(u8), Kind::Enum, MM_ZERO_END,
      sizeof(MM_ZERO_END) / sizeof(MM_ZERO_END[0]) },
};

/* ---- the hardware interrupts' and the soft IRQs' events ----
   An interrupt is two records, where its CPU's dispatch took it and as its
   handler is done (tp::Irq); a soft IRQ three, its raise, and its handler's
   run on its CPU's softirq task begun and done. Each says enough alone: the
   exit what the handler took and from which task, the entry how long the
   work waited for it. */

static_assert(sizeof(IrqEntry) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(IrqExit) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(SoftirqRaise) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(SoftirqEntry) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(SoftirqExit) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");

/* IrqKind's, value by value: none a number's shape, which a field filter
   would take for a number (`trace show irq_exit kind=msi`) */
const char* const IRQ_KINDS[] = { "timer", "ipi", "msi", "line", "shared", "pit", "hpet", "kbd", "serial", "posted",
    "stray", "spurious" };
static_assert(sizeof(IRQ_KINDS) / sizeof(IRQ_KINDS[0]) == (ulong)IrqKind::Spurious + 1, "every kind has its name");

/* SoftIrq's types, by their numbers (SoftIrq::TYPE_*): one past them prints
   as its number */
const char* const SOFTIRQ_TYPES[] = { "net_rx", "blk_io", "net_tx", "net_rx_1", "net_rx_2", "net_rx_3" };
/* What a raise did (SoftirqHow) */
const char* const SOFTIRQ_HOW[] = { "pending", "running", "kicked", "none" };
static_assert(sizeof(SOFTIRQ_HOW) / sizeof(SOFTIRQ_HOW[0]) == SoftirqNone + 1, "every raise's outcome named");

const Field IRQ_ENTRY_FIELDS[] = {
    /* The vector on x86, the INTID on arm64 */
    { "vector", __builtin_offsetof(IrqEntry, vector), sizeof(u32), Kind::Hex, nullptr, 0 },
    { "kind", __builtin_offsetof(IrqEntry, kind), sizeof(u8), Kind::Enum, IRQ_KINDS,
      sizeof(IRQ_KINDS) / sizeof(IRQ_KINDS[0]) },
    /* The task it landed on, whose time it takes */
    { "pid", __builtin_offsetof(IrqEntry, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field IRQ_EXIT_FIELDS[] = {
    { "vector", __builtin_offsetof(IrqExit, vector), sizeof(u32), Kind::Hex, nullptr, 0 },
    { "kind", __builtin_offsetof(IrqExit, kind), sizeof(u8), Kind::Enum, IRQ_KINDS,
      sizeof(IRQ_KINDS) / sizeof(IRQ_KINDS[0]) },
    { "pid", __builtin_offsetof(IrqExit, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
    /* The handler's time, from the entry to this record: the entry's stamp's
       low half, read back as the nanoseconds to this record's (Kind::Since),
       so that the exit reads no counter for it -- right under 2^32 cycles,
       a second at least */
    { "ns", __builtin_offsetof(IrqExit, ns), sizeof(u32), Kind::Since, nullptr, 0 },
    /* The local timer's: how far past the deadline it was armed for */
    { "late_ns", __builtin_offsetof(IrqExit, late_ns), sizeof(u32), Kind::Ns, nullptr, 0 },
};

const Field SOFTIRQ_RAISE_FIELDS[] = {
    { "type", __builtin_offsetof(SoftirqRaise, type), sizeof(u8), Kind::Enum, SOFTIRQ_TYPES,
      sizeof(SOFTIRQ_TYPES) / sizeof(SOFTIRQ_TYPES[0]) },
    /* pending: joined the run already owed; running: left to the softirq
       task this raise ran on; kicked: the task woken and its CPU kicked;
       none: no softirq task, before they are made or once stopped */
    { "how", __builtin_offsetof(SoftirqRaise, how), sizeof(u8), Kind::Enum, SOFTIRQ_HOW,
      sizeof(SOFTIRQ_HOW) / sizeof(SOFTIRQ_HOW[0]) },
};

const Field SOFTIRQ_ENTRY_FIELDS[] = {
    { "type", __builtin_offsetof(SoftirqEntry, type), sizeof(u8), Kind::Enum, SOFTIRQ_TYPES,
      sizeof(SOFTIRQ_TYPES) / sizeof(SOFTIRQ_TYPES[0]) },
    /* From the raise that made it pending to this run: 0 when not timed */
    { "wait_ns", __builtin_offsetof(SoftirqEntry, wait_ns), sizeof(u32), Kind::Ns, nullptr, 0 },
};

const Field SOFTIRQ_EXIT_FIELDS[] = {
    { "type", __builtin_offsetof(SoftirqExit, type), sizeof(u8), Kind::Enum, SOFTIRQ_TYPES,
      sizeof(SOFTIRQ_TYPES) / sizeof(SOFTIRQ_TYPES[0]) },
    { "ns", __builtin_offsetof(SoftirqExit, ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    /* 1: raised again while it ran, so run again */
    { "again", __builtin_offsetof(SoftirqExit, again), sizeof(u8), Kind::Unsigned, nullptr, 0 },
};

/* ---- NBS's events ----
   A volume's request, by its session's id: sent by the client (nbs_req) --
   or bounced back to it (nbs_bounce) -- taken by a chunk server
   (nbs_cs_req), answered there (nbs_cs_done) and back at the client
   (nbs_ans). What a chunk server's device does for it is the block layer's
   (bio_submit, bio_done), what the channel does with its message ipcnet's
   (ipcnet_queue, its reference the request's id). */

static_assert(sizeof(NbsReq) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(NbsAns) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(NbsBounce) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(NbsCsReq) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(NbsCsDone) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");

/* What a request asks: nbswire's `Op`, in its order */
const char* const NBS_OPS[] = { "fence", "write", "read", "flush", "close", "held", "ping", "holdings", "pull",
                                "sums", "scrub", "copy_up" };
/* What an answer says: done, or nbswire's `Refusal`, in its order */
const char* const NBS_STATUS[] = { "ok", "fenced", "not_fenced", "stale_chunk", "epoch", "no_room", "bad",
                                   "failed", "io", "too_many_fences", "not_the_map", "not_here", "not_attached",
                                   "behind", "no_mds", "not_ready", "not_held", "not_the_joiner" };
/* Why a message came back: ipc's `Bounce` -- its mailbox full, its owner
   gone, never sent by the channel */
const char* const BOUNCE_WHY[] = { "full", "gone", "unsent" };

const Field NBS_REQ_FIELDS[] = {
    { "id", __builtin_offsetof(NbsReq, id), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "op", __builtin_offsetof(NbsReq, op), sizeof(u8), Kind::Enum, NBS_OPS, sizeof(NBS_OPS) / sizeof(NBS_OPS[0]) },
    { "volume", __builtin_offsetof(NbsReq, volume), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "chunk", __builtin_offsetof(NbsReq, chunk), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "offset", __builtin_offsetof(NbsReq, offset), sizeof(u32), Kind::Hex, nullptr, 0 },
    { "len", __builtin_offsetof(NbsReq, len), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "cs", __builtin_offsetof(NbsReq, cs), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "pid", __builtin_offsetof(NbsReq, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field NBS_ANS_FIELDS[] = {
    { "id", __builtin_offsetof(NbsAns, id), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "status", __builtin_offsetof(NbsAns, status), sizeof(u8), Kind::Enum, NBS_STATUS,
      sizeof(NBS_STATUS) / sizeof(NBS_STATUS[0]) },
    /* The host it came from, by its number in the channel; 0 this one */
    { "from", __builtin_offsetof(NbsAns, from), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "bytes", __builtin_offsetof(NbsAns, bytes), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "pid", __builtin_offsetof(NbsAns, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field NBS_BOUNCE_FIELDS[] = {
    { "id", __builtin_offsetof(NbsBounce, id), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "why", __builtin_offsetof(NbsBounce, why), sizeof(u8), Kind::Enum, BOUNCE_WHY,
      sizeof(BOUNCE_WHY) / sizeof(BOUNCE_WHY[0]) },
    { "pid", __builtin_offsetof(NbsBounce, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field NBS_CS_REQ_FIELDS[] = {
    { "id", __builtin_offsetof(NbsCsReq, id), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "op", __builtin_offsetof(NbsCsReq, op), sizeof(u8), Kind::Enum, NBS_OPS,
      sizeof(NBS_OPS) / sizeof(NBS_OPS[0]) },
    { "from", __builtin_offsetof(NbsCsReq, from), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "volume", __builtin_offsetof(NbsCsReq, volume), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "chunk", __builtin_offsetof(NbsCsReq, chunk), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "offset", __builtin_offsetof(NbsCsReq, offset), sizeof(u32), Kind::Hex, nullptr, 0 },
    { "len", __builtin_offsetof(NbsCsReq, len), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "pid", __builtin_offsetof(NbsCsReq, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field NBS_CS_DONE_FIELDS[] = {
    { "id", __builtin_offsetof(NbsCsDone, id), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "op", __builtin_offsetof(NbsCsDone, op), sizeof(u8), Kind::Enum, NBS_OPS,
      sizeof(NBS_OPS) / sizeof(NBS_OPS[0]) },
    { "from", __builtin_offsetof(NbsCsDone, from), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "status", __builtin_offsetof(NbsCsDone, status), sizeof(u8), Kind::Enum, NBS_STATUS,
      sizeof(NBS_STATUS) / sizeof(NBS_STATUS[0]) },
    /* From its taking to its answer: the engine's, its device's, its mds's */
    { "ns", __builtin_offsetof(NbsCsDone, ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    { "pid", __builtin_offsetof(NbsCsDone, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

static_assert(sizeof(NbsCsStep) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(NbsTurn) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");

const char* const NBS_CS_STEP_STAGES[] = { "zero_start", "zero_done", "put_start", "put_done", "write_start",
                                           "write_done", "flush_start", "flush_done", "commit_start", "commit_done",
                                           "hash_start", "hash_done", "client_queued", "client_overlap", "client_window",
                                           "client_map", "client_mds", "client_cs", "client_copy", "client_answer", "client_piece", "cancel",
                                           "copy_work", "copy_check_start", "copy_check_done", "copy_close_start",
                                           "copy_close_done", "copy_source", "copy_refresh", "copy_fail", "copy_done",
                                           "mds_start", "mds_done" };
const char* const NBS_TURN_STAGES[] = { "wait", "acquire", "release" };

const Field NBS_CS_STEP_FIELDS[] = {
    { "stage", __builtin_offsetof(NbsCsStep, stage), sizeof(u8), Kind::Enum, NBS_CS_STEP_STAGES,
      sizeof(NBS_CS_STEP_STAGES) / sizeof(NBS_CS_STEP_STAGES[0]) },
    { "volume", __builtin_offsetof(NbsCsStep, volume), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "chunk", __builtin_offsetof(NbsCsStep, chunk), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "offset", __builtin_offsetof(NbsCsStep, offset), sizeof(u32), Kind::Hex, nullptr, 0 },
    { "len", __builtin_offsetof(NbsCsStep, len), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "ns", __builtin_offsetof(NbsCsStep, ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    { "pid", __builtin_offsetof(NbsCsStep, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};
const Field NBS_TURN_FIELDS[] = {
    { "id", __builtin_offsetof(NbsTurn, id), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "stage", __builtin_offsetof(NbsTurn, stage), sizeof(u8), Kind::Enum, NBS_TURN_STAGES,
      sizeof(NBS_TURN_STAGES) / sizeof(NBS_TURN_STAGES[0]) },
    { "key", __builtin_offsetof(NbsTurn, key), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "alone", __builtin_offsetof(NbsTurn, alone), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "ns", __builtin_offsetof(NbsTurn, ns), sizeof(u32), Kind::Ns, nullptr, 0 },
    { "pid", __builtin_offsetof(NbsTurn, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

/* ---- raft's events ---- */

static_assert(sizeof(RaftRole) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(RaftSend) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(RaftRecv) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(RaftCommit) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");

/* Which raft a member is of: the cluster's registry, NBS's metadata */
const char* const RAFT_OF[] = { "registry", "nbs", "vnet", "rdb" };
const char* const RAFT_ROLES[] = { "follower", "pre_candidate", "candidate", "leader" };
/* A message's kind: raft's `Body`, a vote's and its answer's pre-vote apart */
const char* const RAFT_KINDS[] = { "vote", "pre_vote", "vote_resp", "pre_vote_resp", "append", "append_resp",
                                   "heartbeat", "heartbeat_resp", "snapshot", "snapshot_resp", "timeout_now",
                                   "read_index", "read_index_resp" };

const Field RAFT_ROLE_FIELDS[] = {
    { "of", __builtin_offsetof(RaftRole, of), sizeof(u8), Kind::Enum, RAFT_OF, sizeof(RAFT_OF) / sizeof(RAFT_OF[0]) },
    { "role", __builtin_offsetof(RaftRole, role), sizeof(u8), Kind::Enum, RAFT_ROLES,
      sizeof(RAFT_ROLES) / sizeof(RAFT_ROLES[0]) },
    { "term", __builtin_offsetof(RaftRole, term), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    /* Its member's node id; 0 none */
    { "leader", __builtin_offsetof(RaftRole, leader), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "pid", __builtin_offsetof(RaftRole, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field RAFT_SEND_FIELDS[] = {
    { "of", __builtin_offsetof(RaftSend, of), sizeof(u8), Kind::Enum, RAFT_OF, sizeof(RAFT_OF) / sizeof(RAFT_OF[0]) },
    { "kind", __builtin_offsetof(RaftSend, kind), sizeof(u8), Kind::Enum, RAFT_KINDS,
      sizeof(RAFT_KINDS) / sizeof(RAFT_KINDS[0]) },
    { "peer", __builtin_offsetof(RaftSend, peer), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "term", __builtin_offsetof(RaftSend, term), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "index", __builtin_offsetof(RaftSend, index), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "count", __builtin_offsetof(RaftSend, count), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    /* A response's: granted, or taken; 1 for any other message */
    { "ok", __builtin_offsetof(RaftSend, ok), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "pid", __builtin_offsetof(RaftSend, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field RAFT_RECV_FIELDS[] = {
    { "of", __builtin_offsetof(RaftRecv, of), sizeof(u8), Kind::Enum, RAFT_OF, sizeof(RAFT_OF) / sizeof(RAFT_OF[0]) },
    { "kind", __builtin_offsetof(RaftRecv, kind), sizeof(u8), Kind::Enum, RAFT_KINDS,
      sizeof(RAFT_KINDS) / sizeof(RAFT_KINDS[0]) },
    { "peer", __builtin_offsetof(RaftRecv, peer), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "term", __builtin_offsetof(RaftRecv, term), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "index", __builtin_offsetof(RaftRecv, index), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "count", __builtin_offsetof(RaftRecv, count), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "ok", __builtin_offsetof(RaftRecv, ok), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "pid", __builtin_offsetof(RaftRecv, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field RAFT_COMMIT_FIELDS[] = {
    { "of", __builtin_offsetof(RaftCommit, of), sizeof(u8), Kind::Enum, RAFT_OF,
      sizeof(RAFT_OF) / sizeof(RAFT_OF[0]) },
    { "committed", __builtin_offsetof(RaftCommit, committed), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "applied", __builtin_offsetof(RaftCommit, applied), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "pid", __builtin_offsetof(RaftCommit, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

/* ---- ipcnet's events ---- */

static_assert(sizeof(IpcnetLink) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(IpcnetQueue) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
static_assert(sizeof(IpcnetBounce) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");

/* Why ipcnet bounced a message: its class's queue full, the peer not up --
   or another session of it -- or its session lost before it went */
const char* const IPCNET_WHY[] = { "full", "down", "lost" };

const Field IPCNET_LINK_FIELDS[] = {
    /* The peer's host number in the channel: given at its session's up */
    { "peer", __builtin_offsetof(IpcnetLink, peer), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    /* 1 up, 0 lost */
    { "up", __builtin_offsetof(IpcnetLink, up), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "ups", __builtin_offsetof(IpcnetLink, ups), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "losses", __builtin_offsetof(IpcnetLink, losses), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "pid", __builtin_offsetof(IpcnetLink, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field IPCNET_QUEUE_FIELDS[] = {
    { "peer", __builtin_offsetof(IpcnetQueue, peer), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "bulk", __builtin_offsetof(IpcnetQueue, bulk), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    /* The message's reference: an NBS request's id */
    { "reference", __builtin_offsetof(IpcnetQueue, reference), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "bytes", __builtin_offsetof(IpcnetQueue, bytes), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "queued", __builtin_offsetof(IpcnetQueue, queued), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "pid", __builtin_offsetof(IpcnetQueue, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field IPCNET_BOUNCE_FIELDS[] = {
    { "peer", __builtin_offsetof(IpcnetBounce, peer), sizeof(u16), Kind::Unsigned, nullptr, 0 },
    { "bulk", __builtin_offsetof(IpcnetBounce, bulk), sizeof(u8), Kind::Unsigned, nullptr, 0 },
    { "why", __builtin_offsetof(IpcnetBounce, why), sizeof(u8), Kind::Enum, IPCNET_WHY,
      sizeof(IPCNET_WHY) / sizeof(IPCNET_WHY[0]) },
    { "reference", __builtin_offsetof(IpcnetBounce, reference), sizeof(u64), Kind::Unsigned, nullptr, 0 },
    { "bytes", __builtin_offsetof(IpcnetBounce, bytes), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "queued", __builtin_offsetof(IpcnetBounce, queued), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "pid", __builtin_offsetof(IpcnetBounce, pid), sizeof(u32), Kind::Pid, nullptr, 0 },
};

const Field SIMD_OWNER_FIELDS[] = {
    { "cpu", __builtin_offsetof(SimdOwner, cpu), sizeof(u32), Kind::Cpu, nullptr, 0 },
    { "from", __builtin_offsetof(SimdOwner, from), sizeof(u32), Kind::Unsigned, nullptr, 0 },
    { "to", __builtin_offsetof(SimdOwner, to), sizeof(u32), Kind::Unsigned, nullptr, 0 },
};

/* Sized by its lines, not by COUNT: an event added to tp::Id without its line
   here would be a description of zeroes -- a null name printed -- where now it
   is a build that fails. */
const Event EVENTS[] = {
    { "test", "test", "what `trace test` records: a sequence number and a value",
      sizeof(Test), sizeof(TEST_FIELDS) / sizeof(TEST_FIELDS[0]), TEST_FIELDS },
    { "sched_switch", "sched", "a CPU's next task, and the one it left behind: the decision's outcome, its reason and "
      "the state the one before went with",
      sizeof(SchedSwitch), sizeof(SCHED_SWITCH_FIELDS) / sizeof(SCHED_SWITCH_FIELDS[0]), SCHED_SWITCH_FIELDS },
    { "sched_wakeup", "sched", "a task asleep handed back to its queue by an unblock() or by its deadline",
      sizeof(SchedWakeup), sizeof(SCHED_WAKEUP_FIELDS) / sizeof(SCHED_WAKEUP_FIELDS[0]), SCHED_WAKEUP_FIELDS },
    { "sched_block", "sched", "a task that left its CPU because it cannot run: asleep until a deadline, or waiting "
      "on someone else's wakeup",
      sizeof(SchedBlock), sizeof(SCHED_BLOCK_FIELDS) / sizeof(SCHED_BLOCK_FIELDS[0]), SCHED_BLOCK_FIELDS },
    { "sched_migrate", "sched", "a task that could still run, moved by the load balancer from one CPU's queue to "
      "another's",
      sizeof(SchedMigrate), sizeof(SCHED_MIGRATE_FIELDS) / sizeof(SCHED_MIGRATE_FIELDS[0]), SCHED_MIGRATE_FIELDS },
    { "sched_new", "sched", "a task put on a CPU's queue for the first time it runs",
      sizeof(SchedNew), sizeof(SCHED_NEW_FIELDS) / sizeof(SCHED_NEW_FIELDS[0]), SCHED_NEW_FIELDS },
    { "sched_exit", "sched", "a task that has exited, as it gives its pid back: before any later task can be "
      "given that pid",
      sizeof(SchedExit), sizeof(SCHED_EXIT_FIELDS) / sizeof(SCHED_EXIT_FIELDS[0]), SCHED_EXIT_FIELDS },
    { "sched_ipi", "sched", "an interrupt another CPU sent, and the queued work it found: a wakeup's reschedule, a "
      "TLB shootdown",
      sizeof(SchedIpi), sizeof(SCHED_IPI_FIELDS) / sizeof(SCHED_IPI_FIELDS[0]), SCHED_IPI_FIELDS },
    { "sched_preempt_deferred", "sched", "a reschedule that found the task it landed on with preemption disabled, "
      "and put it off until the count was back to zero",
      sizeof(SchedPreemptDeferred), sizeof(SCHED_PREEMPT_DEFERRED_FIELDS) / sizeof(SCHED_PREEMPT_DEFERRED_FIELDS[0]),
      SCHED_PREEMPT_DEFERRED_FIELDS },
    { "idle_enter", "idle", "a CPU with nothing to run, about to halt",
      sizeof(Idle), sizeof(IDLE_FIELDS) / sizeof(IDLE_FIELDS[0]), IDLE_FIELDS },
    { "idle_exit", "idle", "that CPU's idle over: the halt returned, or a decision took the CPU from the idle "
      "task first",
      sizeof(Idle), sizeof(IDLE_FIELDS) / sizeof(IDLE_FIELDS[0]), IDLE_FIELDS },
    { "sched_slice", "debug", "the slice the current task was given, from the decision that armed this CPU's timer "
      "for its deadline",
      sizeof(SchedSlice), sizeof(SCHED_SLICE_FIELDS) / sizeof(SCHED_SLICE_FIELDS[0]), SCHED_SLICE_FIELDS },
    { "hv_exit", "hv", "a guest CPU out of its guest, or turned back on its way in: why, what about, how long it ran "
      "in the guest and was out before",
      sizeof(HvExit), sizeof(HV_EXIT_FIELDS) / sizeof(HV_EXIT_FIELDS[0]), HV_EXIT_FIELDS },
    { "hv_inject", "hv", "what goes into a guest CPU at its entry: an exception given back, an NMI, an interrupt "
      "-- or none it can take yet",
      sizeof(HvInject), sizeof(HV_INJECT_FIELDS) / sizeof(HV_INJECT_FIELDS[0]), HV_INJECT_FIELDS },
    { "hv_halt", "hv", "a guest CPU halted with nothing to take, its task about to spin and sleep until what it "
      "waits for",
      sizeof(HvHalt), sizeof(HV_HALT_FIELDS) / sizeof(HV_HALT_FIELDS[0]), HV_HALT_FIELDS },
    { "hv_wake", "hv", "that halt over: rung, or its time come, and how late past it",
      sizeof(HvWake), sizeof(HV_WAKE_FIELDS) / sizeof(HV_WAKE_FIELDS[0]), HV_WAKE_FIELDS },
    { "hv_timer", "hv", "a guest CPU's APIC timer interrupt asked for, and how late past its edge",
      sizeof(HvTimer), sizeof(HV_TIMER_FIELDS) / sizeof(HV_TIMER_FIELDS[0]), HV_TIMER_FIELDS },
    { "hv_ring", "hv", "a guest CPU rung, or notified, by whoever has something for it: another CPU's IPI, a "
      "device, a stop",
      sizeof(HvRing), sizeof(HV_RING_FIELDS) / sizeof(HV_RING_FIELDS[0]), HV_RING_FIELDS },
    { "blk_submit", "blk", "a guest's request taken off its virtio disk's ring and handed to the disk's backend",
      sizeof(BlkSubmit), sizeof(BLK_SUBMIT_FIELDS) / sizeof(BLK_SUBMIT_FIELDS[0]), BLK_SUBMIT_FIELDS },
    { "blk_complete", "blk", "that request back from the backend, about to be given back to the guest",
      sizeof(BlkComplete), sizeof(BLK_COMPLETE_FIELDS) / sizeof(BLK_COMPLETE_FIELDS[0]), BLK_COMPLETE_FIELDS },
    { "disk_start", "disk", "a guest disk's request picked up by the disk's task, about to go to its image",
      sizeof(DiskStart), sizeof(DISK_START_FIELDS) / sizeof(DISK_START_FIELDS[0]), DISK_START_FIELDS },
    { "disk_done", "disk", "that request done in the disk's task, and how it was served",
      sizeof(DiskDone), sizeof(DISK_DONE_FIELDS) / sizeof(DISK_DONE_FIELDS[0]), DISK_DONE_FIELDS },
    { "image_sync", "disk", "a disk image's request served then and there through its filesystem, and how long "
      "it took",
      sizeof(ImageSync), sizeof(IMAGE_SYNC_FIELDS) / sizeof(IMAGE_SYNC_FIELDS[0]), IMAGE_SYNC_FIELDS },
    { "image_note", "disk", "a disk image's blocks written over unwritten extents, made written in its "
      "filesystem at last",
      sizeof(ImageNote), sizeof(IMAGE_NOTE_FIELDS) / sizeof(IMAGE_NOTE_FIELDS[0]), IMAGE_NOTE_FIELDS },
    { "bio_submit", "disk", "a command handed to a disk's device through the block layer's asynchronous queue",
      sizeof(BioSubmit), sizeof(BIO_SUBMIT_FIELDS) / sizeof(BIO_SUBMIT_FIELDS[0]), BIO_SUBMIT_FIELDS },
    { "bio_done", "disk", "that command's completion, from the device's interrupt -- or its refusal",
      sizeof(BioDone), sizeof(BIO_DONE_FIELDS) / sizeof(BIO_DONE_FIELDS[0]), BIO_DONE_FIELDS },
    { "ext4_commit", "fs", "ext4's group of transactions committed to its journal: why then, how many, and how long "
      "that took",
      sizeof(Ext4Commit), sizeof(EXT4_COMMIT_FIELDS) / sizeof(EXT4_COMMIT_FIELDS[0]), EXT4_COMMIT_FIELDS },
    { "tcp_send", "tcp", "a segment a connection sent -- data, a SYN, a FIN, a reset, a probe; a pure "
      "acknowledgement apart -- and what sent it",
      sizeof(TcpSend), sizeof(TCP_SEND_FIELDS) / sizeof(TCP_SEND_FIELDS[0]), TCP_SEND_FIELDS },
    { "tcp_ack", "tcp", "a pure acknowledgement a connection sent: the window it offered, the room behind it, "
      "and its SACK blocks",
      sizeof(TcpAck), sizeof(TCP_ACK_FIELDS) / sizeof(TCP_ACK_FIELDS[0]), TCP_ACK_FIELDS },
    { "tcp_recv", "tcp", "a segment a connection took in, what was made of it, and the receiver as it found it",
      sizeof(TcpRecv), sizeof(TCP_RECV_FIELDS) / sizeof(TCP_RECV_FIELDS[0]), TCP_RECV_FIELDS },
    { "tcp_loss", "tcp", "what a connection's sender made of a loss: a recovery begun or ended, a timeout, an "
      "undo, a peer that reneged",
      sizeof(TcpLoss), sizeof(TCP_LOSS_FIELDS) / sizeof(TCP_LOSS_FIELDS[0]), TCP_LOSS_FIELDS },
    { "tcp_rtt", "tcp", "a round trip a connection measured, and the estimate and timeout after it",
      sizeof(TcpRtt), sizeof(TCP_RTT_FIELDS) / sizeof(TCP_RTT_FIELDS[0]), TCP_RTT_FIELDS },
    { "tcp_wait", "tcp", "a program's send or receive that waited, what for and how long",
      sizeof(TcpWait), sizeof(TCP_WAIT_FIELDS) / sizeof(TCP_WAIT_FIELDS[0]), TCP_WAIT_FIELDS },
    { "mm_zero", "mm", "a batch of the free pages' zeroing: the 4 KiB pages and the huge pool's it zeroed, how "
      "long it took and what ended it",
      sizeof(MmZero), sizeof(MM_ZERO_FIELDS) / sizeof(MM_ZERO_FIELDS[0]), MM_ZERO_FIELDS },
    { "irq_entry", "irq", "a hardware interrupt, where its CPU's dispatch took it: its vector and kind, and the task "
      "it landed on",
      sizeof(IrqEntry), sizeof(IRQ_ENTRY_FIELDS) / sizeof(IRQ_ENTRY_FIELDS[0]), IRQ_ENTRY_FIELDS },
    { "irq_exit", "irq", "that interrupt's handler done, before the reschedule it may end in: how long it took, and "
      "for the local timer how late it came",
      sizeof(IrqExit), sizeof(IRQ_EXIT_FIELDS) / sizeof(IRQ_EXIT_FIELDS[0]), IRQ_EXIT_FIELDS },
    { "softirq_raise", "softirq", "a soft IRQ raised for its CPU's softirq task, and what the raise did: joined a run "
      "already owed, left to the task running, or woke it",
      sizeof(SoftirqRaise), sizeof(SOFTIRQ_RAISE_FIELDS) / sizeof(SOFTIRQ_RAISE_FIELDS[0]), SOFTIRQ_RAISE_FIELDS },
    { "softirq_entry", "softirq", "a soft IRQ's handler about to run on its CPU's softirq task, and how long the "
      "work waited for it",
      sizeof(SoftirqEntry), sizeof(SOFTIRQ_ENTRY_FIELDS) / sizeof(SOFTIRQ_ENTRY_FIELDS[0]), SOFTIRQ_ENTRY_FIELDS },
    { "softirq_exit", "softirq", "that handler done: how long it ran, and whether it was raised again meanwhile",
      sizeof(SoftirqExit), sizeof(SOFTIRQ_EXIT_FIELDS) / sizeof(SOFTIRQ_EXIT_FIELDS[0]), SOFTIRQ_EXIT_FIELDS },
    { "nbs_req", "nbs", "a request a volume's client sent a chunk server: what it asks, of which chunk, how many "
      "bytes",
      sizeof(NbsReq), sizeof(NBS_REQ_FIELDS) / sizeof(NBS_REQ_FIELDS[0]), NBS_REQ_FIELDS },
    { "nbs_ans", "nbs", "a chunk server's answer to it, back at the client: done, or why refused",
      sizeof(NbsAns), sizeof(NBS_ANS_FIELDS) / sizeof(NBS_ANS_FIELDS[0]), NBS_ANS_FIELDS },
    { "nbs_bounce", "nbs", "a request that never reached its chunk server, back at the client, and why",
      sizeof(NbsBounce), sizeof(NBS_BOUNCE_FIELDS) / sizeof(NBS_BOUNCE_FIELDS[0]), NBS_BOUNCE_FIELDS },
    { "nbs_cs_req", "nbs", "a request a chunk server took, and the host it came from",
      sizeof(NbsCsReq), sizeof(NBS_CS_REQ_FIELDS) / sizeof(NBS_CS_REQ_FIELDS[0]), NBS_CS_REQ_FIELDS },
    { "nbs_cs_done", "nbs", "the chunk server's answer to it, and how long it took from its taking",
      sizeof(NbsCsDone), sizeof(NBS_CS_DONE_FIELDS) / sizeof(NBS_CS_DONE_FIELDS[0]), NBS_CS_DONE_FIELDS },
    { "raft_role", "raft", "a raft member's role, term or leader changed: the registry's or NBS's",
      sizeof(RaftRole), sizeof(RAFT_ROLE_FIELDS) / sizeof(RAFT_ROLE_FIELDS[0]), RAFT_ROLE_FIELDS },
    { "raft_send", "raft", "a raft message a member sent: its kind, the index it is about, the entries it carries",
      sizeof(RaftSend), sizeof(RAFT_SEND_FIELDS) / sizeof(RAFT_SEND_FIELDS[0]), RAFT_SEND_FIELDS },
    { "raft_recv", "raft", "a raft message a member took in, from the node its host is",
      sizeof(RaftRecv), sizeof(RAFT_RECV_FIELDS) / sizeof(RAFT_RECV_FIELDS[0]), RAFT_RECV_FIELDS },
    { "raft_commit", "raft", "what a raft member has committed and applied, as either moved on",
      sizeof(RaftCommit), sizeof(RAFT_COMMIT_FIELDS) / sizeof(RAFT_COMMIT_FIELDS[0]), RAFT_COMMIT_FIELDS },
    { "ipcnet_link", "ipcnet", "a peer's session up, or lost: its sessions up and lost so far",
      sizeof(IpcnetLink), sizeof(IPCNET_LINK_FIELDS) / sizeof(IPCNET_LINK_FIELDS[0]), IPCNET_LINK_FIELDS },
    { "ipcnet_queue", "ipcnet", "a message queued for a peer, and the bytes of its class's queue with it",
      sizeof(IpcnetQueue), sizeof(IPCNET_QUEUE_FIELDS) / sizeof(IPCNET_QUEUE_FIELDS[0]), IPCNET_QUEUE_FIELDS },
    { "ipcnet_bounce", "ipcnet", "a message for a peer bounced back to its sender: its queue full, the peer not up, "
      "its session lost",
      sizeof(IpcnetBounce), sizeof(IPCNET_BOUNCE_FIELDS) / sizeof(IPCNET_BOUNCE_FIELDS[0]), IPCNET_BOUNCE_FIELDS },
    { "fw_deny", "fw", "a packet to or from a VM its firewall kept out: which way, what kept it out, and what it was",
      sizeof(FwDeny), sizeof(FW_DENY_FIELDS) / sizeof(FW_DENY_FIELDS[0]), FW_DENY_FIELDS },
    { "tunnel_drop", "tunnel", "a datagram of vnet's tunnel not taken, or a packet not sent into it: which host, "
      "what it was, and why", sizeof(TunnelDrop), sizeof(TUNNEL_DROP_FIELDS) / sizeof(TUNNEL_DROP_FIELDS[0]),
      TUNNEL_DROP_FIELDS },
    { "tunnel_key", "tunnel", "the tunnel's keys with another host: given, taken, dropped, asked for -- a host "
      "silent, a way narrower than the networks' MTU", sizeof(TunnelKey),
      sizeof(TUNNEL_KEY_FIELDS) / sizeof(TUNNEL_KEY_FIELDS[0]), TUNNEL_KEY_FIELDS },
    { "mig_round", "migrate", "a round of a migration's pages sent by the old host: its pages, zeros, time, what "
      "its guest wrote meanwhile, how slowed it was", sizeof(MigRound),
      sizeof(MIG_ROUND_FIELDS) / sizeof(MIG_ROUND_FIELDS[0]), MIG_ROUND_FIELDS },
    { "mig_take", "migrate", "a side's take of a volume in a migration's handover, from the writer of a generation: "
      "how long NBS took, and what it answered", sizeof(MigTake),
      sizeof(MIG_TAKE_FIELDS) / sizeof(MIG_TAKE_FIELDS[0]), MIG_TAKE_FIELDS },
    { "mig_end", "migrate", "a side's end of a migration: where the VM runs, how long it was paused, the rounds and "
      "the MiB of memory", sizeof(MigEnd), sizeof(MIG_END_FIELDS) / sizeof(MIG_END_FIELDS[0]), MIG_END_FIELDS },
    { "mig_recv", "migrate", "a message of a migration taken by the new host: its kind, bytes, and how long it took",
      sizeof(MigRecv), sizeof(MIG_RECV_FIELDS) / sizeof(MIG_RECV_FIELDS[0]), MIG_RECV_FIELDS },
    { "mig_sync", "migrate", "a guest's nested table narrowed by a migration's dirty log, and the wait for its CPUs "
      "to drop what their TLBs kept of it", sizeof(MigSync),
      sizeof(MIG_SYNC_FIELDS) / sizeof(MIG_SYNC_FIELDS[0]), MIG_SYNC_FIELDS },
    { "nbs_cs_step", "nbs", "a chunk server's storage stage, and how long it took",
      sizeof(NbsCsStep), sizeof(NBS_CS_STEP_FIELDS) / sizeof(NBS_CS_STEP_FIELDS[0]), NBS_CS_STEP_FIELDS },
    { "nbs_turn", "nbs", "a turn ticket's wait, acquisition and release",
      sizeof(NbsTurn), sizeof(NBS_TURN_FIELDS) / sizeof(NBS_TURN_FIELDS[0]), NBS_TURN_FIELDS },
    { "tcp_open", "tcp", "an active open's stage: address resolution, a slot and local port, the handshake's end, "
      "or the error that ended it", sizeof(TcpOpen), sizeof(TCP_OPEN_FIELDS) / sizeof(TCP_OPEN_FIELDS[0]),
      TCP_OPEN_FIELDS },
    { "tcp_listen", "tcp", "a listener bound, a connection accepted, or an accept's timeout",
      sizeof(TcpListen), sizeof(TCP_LISTEN_FIELDS) / sizeof(TCP_LISTEN_FIELDS[0]), TCP_LISTEN_FIELDS },
    { "vnet_io", "vnetio", "a stage of a packet's way between a guest and another host",
      sizeof(VnetIo), sizeof(VNET_IO_FIELDS) / sizeof(VNET_IO_FIELDS[0]), VNET_IO_FIELDS },
    { "simd_owner", "simd", "register ownership (0 free, 1 guest, 2 worker, 3 section)",
      sizeof(SimdOwner), sizeof(SIMD_OWNER_FIELDS) / sizeof(SIMD_OWNER_FIELDS[0]), SIMD_OWNER_FIELDS },
};
static_assert(sizeof(EVENTS) / sizeof(EVENTS[0]) == COUNT, "every event has its description, in tp::Id's order");


/* ---- the rings ---- */

/* Each running CPU's ring, made by the first `trace on` and swapped for new
   ones by `trace size` (null by `trace free`): read with acquire by emit(),
   which writes into whichever it finds. One swapped out is freed only once
   every other CPU has taken an interrupt since (CpuTable::synchronize):
   emit() writes with interrupts off, so none is still inside it then. */
TraceRing* rings[MAX_CPUS] = {};

/* Where the rings are: every CPU's in a cache line of its own (TraceRing is
   alignas(64)), together in one block from the heap's page path -- a page,
   page-aligned -- so that what a CPU writes at every record shares its line
   with no other ring's and no other allocation's. Rings never made -- a CPU
   not running -- are left as constructed. */
struct RingSet
{
    TraceRing ring[MAX_CPUS];
};

static_assert(sizeof(RingSet) >= consts::PAGE_SIZE / 2, "the rings' block from the heap's page path, page-aligned");

/* The set rings[] points into: swapped with them, under control(). */
RingSet* ring_set = nullptr;

/* Set by `trace freeze`: every emit() takes nothing, so that what is in the
   rings stays as it was for reading. */
u8 frozen = 0;

/* The one the trigger fired on, and what it was: a seqlock, as a ring's slot
   is -- written once, by the CPU that claimed it (`claim`), read by
   `trace stat`, which may race it. frozen follows the whole record, so that
   whoever finds the rings frozen can read what froze them. A wakeup that
   claimed the trigger a moment before it was re-armed can still freeze the
   new arming; `trace stat` says which wait it was. */
struct WakeupTrigger
{
    /* Odd while the record is being written, and 0 before any firing */
    u32 seq;
    /* The claim: the first CPU to exchange this to 1 writes the record */
    u32 claim;
    u64 waited_ns;
    u64 at_ns;
    /* The task's pid in the high half, the cpu it waited on in the low */
    u64 pid_cpu;
    /* COMM_BYTES of the task's name, zero-padded, as two words */
    u64 comm[2];
};

WakeupTrigger trigger = {};

/* The trigger off, and every firing of what was armed before done with:
   note_wakeup runs with interrupts off (TaskQueue::note_run, inside the
   decision), so a CPU that has taken an interrupt since the threshold went
   to 0 is out of any note_wakeup that read the old one -- its record
   written, its freeze and its threshold of 0 stored -- and none can land
   after what the caller does next. With `forget`, what it fired on is
   forgotten as well. Under control(); task context. */
void disarm_trigger(bool forget)
{
    __atomic_store_n(&wakeup_trigger_ns, 0, __ATOMIC_RELEASE);
    hal::smp_mb();
    CpuTable::get_instance().synchronize("trace trigger");
    if (forget)
    {
        __atomic_store_n(&trigger.claim, 0, __ATOMIC_RELAXED);
        __atomic_store_n(&trigger.seq, 0, __ATOMIC_RELEASE);
    }
}

/* Armed at `over_ns`, recording: whatever it fired on before forgotten,
   and the rings thawed -- a frozen ring has nothing for it to keep. Under
   control(). */
void arm_trigger(u64 over_ns)
{
    disarm_trigger(true);
    __atomic_store_n(&frozen, 0, __ATOMIC_RELEASE);
    __atomic_store_n(&wakeup_trigger_ns, over_ns, __ATOMIC_RELEASE);
}

/* What the trigger fired on, if it has: a seqlock read of the record, as a
   ring slot's is. False before any firing; false and `busy` when it was
   being written at every look -- a writer has interrupts off for a few
   stores, so that is a report, not a wait. */
bool triggered(WakeupTrigger& out, bool& busy)
{
    const ulong LOOKS = 1000;
    busy = false;
    for (ulong look = 0; look < LOOKS; look++)
    {
        u32 seq = __atomic_load_n(&trigger.seq, __ATOMIC_ACQUIRE);
        if (seq == 0)
            return false;
        if ((seq & 1) != 0)
        {
            cpu_relax();
            continue;
        }
        out.seq = seq;
        out.claim = 1;
        out.waited_ns = __atomic_load_n(&trigger.waited_ns, __ATOMIC_RELAXED);
        out.at_ns = __atomic_load_n(&trigger.at_ns, __ATOMIC_RELAXED);
        out.pid_cpu = __atomic_load_n(&trigger.pid_cpu, __ATOMIC_RELAXED);
        out.comm[0] = __atomic_load_n(&trigger.comm[0], __ATOMIC_RELAXED);
        out.comm[1] = __atomic_load_n(&trigger.comm[1], __ATOMIC_RELAXED);
        hal::smp_rmb();
        if (__atomic_load_n(&trigger.seq, __ATOMIC_ACQUIRE) == seq)
            return true;
    }
    busy = true;
    return false;
}

/* Back to recording, with no trigger and nothing it fired on: what
   `trace thaw` does, and `trace free` and `trace size`, whose rings are
   new. Under control(). */
void thaw()
{
    disarm_trigger(true);
    __atomic_store_n(&frozen, 0, __ATOMIC_RELEASE);
}

/* The size `trace on` makes each CPU's ring at, in KiB: a chunk's (64 KiB)
   times a power of two. 1 MiB: 16384 records a CPU. */
const ulong DEFAULT_RING_KIB = 1024;
const ulong MIN_RING_KIB = TraceRing::CHUNK_BYTES / consts::KB;
const ulong MAX_RING_KIB = TraceRing::MAX_CHUNKS * MIN_RING_KIB;
/* Read and written as an atomic: ring_size_kib() reads it without the lock. */
ulong ring_kib = DEFAULT_RING_KIB;

/* Per ring, the index `trace show` reads from: what `trace clear` left
   behind it. Reset to 0 when its ring is new. */
u64 cleared_at[MAX_CPUS] = {};

/* What `trace show` prints at most, and by default. */
const ulong SHOW_MAX = 4096;
const ulong SHOW_DEFAULT = 50;
const ulong TRACE_PATH_MAX = 256;

/* Every command's: making and freeing rings, reading them, clearing. Task
   context only; emit() never takes it. A function's static: the link refuses
   one with a constructor at namespace scope. */
Mutex& control()
{
    static Mutex m;
    return m;
}

/* One paged dump: fixed ring heads, and the next raw index of each CPU. The
   selection and clock are kept with it, so later pages cannot change either. */
struct DumpCursor
{
    u64 id;
    u64 epoch;
    ulong only;
    ulong page_len;
    Select select;
    u64 next[MAX_CPUS];
    u64 end[MAX_CPUS];
    u64 complete[MAX_CPUS];
    u64 now_cycles;
    ulong now_ns;
};

DumpCursor paged_dump = {};
bool paged_dump_active = false;
bool paged_dump_busy = false;
u64 dump_serial = 0;
u64 rings_epoch = 0;

/* Under control(). */
void forget_paged_dump()
{
    paged_dump_active = false;
    paged_dump_busy = false;
}

bool valid_ring_kib(ulong kib)
{
    if (kib < MIN_RING_KIB || kib > MAX_RING_KIB || kib % MIN_RING_KIB != 0)
        return false;
    ulong chunks = kib / MIN_RING_KIB;
    return (chunks & (chunks - 1)) == 0;
}

/* A set's rings given back, and the set: only once nothing can be writing
   into them or reading them. */
void free_set(RingSet* set)
{
    if (set == nullptr)
        return;
    for (ulong i = 0; i < MAX_CPUS; i++)
        set->ring[i].release();
    set->~RingSet();
    mm::free(set);
}

/* Every ring swapped for `fresh[i]` (null for none), in `set`, the old ones
   freed once no CPU can still be writing into them. Under control(). */
void swap_rings(TraceRing* fresh[MAX_CPUS], RingSet* set)
{
    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        __atomic_store_n(&rings[i], fresh[i], __ATOMIC_RELEASE);
        cleared_at[i] = 0;
    }
    RingSet* old = ring_set;
    rings_epoch++;
    forget_paged_dump();
    ring_set = set;
    /* The new pointers seen by every CPU before the interrupt that tells
       this one it is out of any write into an old ring. */
    hal::smp_mb();
    CpuTable::get_instance().synchronize("tracepoint rings");

    free_set(old);
}

/* A ring of ring_kib for every running CPU, in place of what there was.
   Under control(). False, with the rings as they were, for want of memory. */
bool make_rings(stdlib::Printer& con)
{
    ulong chunks = ring_size_kib() / MIN_RING_KIB;
    CpuSet running = CpuTable::get_instance().get_running_cpus();

    void* memory = mm::alloc(sizeof(RingSet), TAG);
    if (memory == nullptr)
    {
        con.printf("trace: no memory for the rings\n");
        return false;
    }
    if (BUG_ON(((ulong)memory & (alignof(RingSet) - 1)) != 0))
    {
        mm::free(memory);
        return false;
    }
    RingSet* set = new (memory) RingSet;

    TraceRing* fresh[MAX_CPUS] = {};
    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (!running.contains(i))
            continue;
        if (!set->ring[i].init(chunks, TAG))
        {
            con.printf("trace: no memory for a ring of %lu KiB for cpu %lu\n", ring_size_kib(), i);
            /* Nothing kept of a part */
            free_set(set);
            return false;
        }
        fresh[i] = &set->ring[i];
    }

    swap_rings(fresh, set);
    return true;
}

bool have_rings()
{
    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (__atomic_load_n(&rings[i], __ATOMIC_ACQUIRE) != nullptr)
            return true;
    }
    return false;
}

/* ---- reading ---- */

/* Nanoseconds since boot of a record taken at `cycles`, given the counter
   and the clock read together at `now_cycles` and `now_ns`. */
ulong record_ns(u64 cycles, u64 now_cycles, ulong now_ns)
{
    if (cycles <= now_cycles)
    {
        ulong back = cycle_counter_delta_to_ns(now_cycles - cycles);
        return (back < now_ns) ? now_ns - back : 0;
    }
    return now_ns + cycle_counter_delta_to_ns(cycles - now_cycles);
}

/* A field's value out of a record's payload: its bytes, widened -- a signed
   one with its sign. */
u64 field_value(const TraceRing::Record& r, const Field& f)
{
    u64 v = 0;
    if (f.size == 0 || f.size > sizeof(v) || f.offset + f.size > sizeof(r.payload))
        return 0;
    stdlib::mem_cpy(&v, reinterpret_cast<const u8*>(r.payload) + f.offset, f.size);
    if (f.kind == Kind::Signed && f.size < sizeof(v) && (v >> (8 * f.size - 1)) & 1)
        v |= ~0ULL << (8 * f.size);
    /* A stamp's low half: the nanoseconds from it to the record's, the
       distance taken modulo 2^32 as both halves are -- unsigned, so a wrap
       between the two is no matter -- and 0 for none */
    if (f.kind == Kind::Since)
    {
        if (f.size != sizeof(u32) || v == 0)
            return 0;
        u32 cycles = (u32)r.cycles - (u32)v;
        return cycle_counter_delta_to_ns(cycles);
    }
    return v;
}

/* An IPv4 address's octets as a field holds one (Kind::Ipv4): the first in
   its most significant byte, as the network layer keeps an address. */
static const ulong IPV4_OCTETS = 4;
static const ulong OCTET_BITS = 8;
static const ulong OCTET_MASK = 0xFF;

static ulong octet(u64 v, ulong i)
{
    return (ulong)((v >> (OCTET_BITS * (IPV4_OCTETS - 1 - i))) & OCTET_MASK);
}

/* A Comm field's bytes, up to its first zero, as far as the field holds and
   `len` allows, terminated: what a record holds of a name. A record is
   copied out of the ring whole, so whatever follows the zero in the payload
   is never read for one. */
void read_comm(const TraceRing::Record& r, const Field& f, char* to, ulong len)
{
    if (len == 0)
        return;
    ulong room = (f.size < COMM_BYTES) ? f.size : COMM_BYTES;
    if (room > len - 1)
        room = len - 1;
    if (f.offset + room > sizeof(r.payload))
        room = 0;
    stdlib::mem_set(to, 0, len);
    if (room != 0)
        stdlib::mem_cpy(to, reinterpret_cast<const u8*>(r.payload) + f.offset, room);
    to[room] = '\0';
}

void print_record(stdlib::Printer& con, const TraceRing::Record& r, ulong ns)
{
    con.printf("%5lu.%06lu %2u ", ns / consts::NANO_SECS_IN_SEC,
        (ns / consts::NANO_SECS_IN_USEC) % USECS_IN_SEC, r.cpu);
    if (r.id >= COUNT || r.size != EVENTS[r.id].size)
    {
        con.printf("event %u of %u bytes, which this kernel does not know\n", (unsigned)r.id, (unsigned)r.size);
        return;
    }

    const Event& e = EVENTS[r.id];
    con.printf("%s:", e.name);
    for (ulong i = 0; i < e.field_count; i++)
    {
        const Field& f = e.fields[i];
        u64 v = field_value(r, f);
        switch (f.kind)
        {
        case Kind::Signed:
            con.printf(" %s=%ld", f.name, (long)v);
            break;
        case Kind::Hex:
            con.printf(" %s=0x%lX", f.name, (ulong)v);
            break;
        case Kind::Ns:
        case Kind::Since:
            con.printf(" %s=%lu.%03luus", f.name, (ulong)v / consts::NANO_SECS_IN_USEC,
                (ulong)v % consts::NANO_SECS_IN_USEC);
            break;
        case Kind::Enum:
            if (v < f.name_count)
                con.printf(" %s=%s", f.name, f.names[v]);
            else
                con.printf(" %s=%lu", f.name, (ulong)v);
            break;
        case Kind::Comm:
        {
            char name[COMM_BYTES + 1];
            read_comm(r, f, name, sizeof(name));
            con.printf(" %s=%s", f.name, name);
            break;
        }
        case Kind::Ipv4:
            con.printf(" %s=%lu.%lu.%lu.%lu", f.name, octet(v, 0), octet(v, 1), octet(v, 2), octet(v, 3));
            break;
        case Kind::Unsigned:
        case Kind::Cpu:
        case Kind::Pid:
        default:
            con.printf(" %s=%lu", f.name, (ulong)v);
            break;
        }
    }
    con.printf("\n");
}

/* Whether `word` names events -- one's name, a group's, or `all` -- with
   their bits put into `mask`. */
bool name_mask(const char* word, EventMask& mask)
{
    bool found = false;
    for (ulong i = 0; i < COUNT; i++)
    {
        if (stdlib::str_cmp(word, "all") == 0 || stdlib::str_cmp(word, EVENTS[i].name) == 0
            || stdlib::str_cmp(word, EVENTS[i].group) == 0)
        {
            mask |= event_bit(i);
            found = true;
        }
    }
    return found;
}

/* The window show, dump and latency read: the newest `count` records that
   `select` keeps of every ring -- or of cpu `only`'s -- a Window a CPU, each
   oldest first (read_window): how many there are across them. Under
   control(); what it holds is the caller's, given back by release_windows.
   A CPU whose part will not fit in memory is said and left out, its part
   marked COMPLETE_NEVER: no wait is paired across a CPU nobody read. */
ulong collect(Window windows[MAX_CPUS], stdlib::Printer& con, ulong count, ulong only, const Select& select)
{
    ulong total = 0;
    for (ulong cpu = 0; cpu < MAX_CPUS; cpu++)
    {
        windows[cpu] = {};
        TraceRing* ring = __atomic_load_n(&rings[cpu], __ATOMIC_ACQUIRE);
        if (ring == nullptr || (only != MAX_CPUS && cpu != only))
            continue;

        /* Room for `count`, but no more than the ring holds or was written
           since the clear */
        u64 head = ring->head();
        if (head <= cleared_at[cpu])
            continue;
        ulong want = count;
        if (want > ring->capacity())
            want = ring->capacity();
        if (head - cleared_at[cpu] < want)
            want = (ulong)(head - cleared_at[cpu]);
        if (want == 0)
            continue;

        auto records = static_cast<TraceRing::Record*>(mm::alloc(want * sizeof(TraceRing::Record), TAG));
        if (records == nullptr)
        {
            Cmd::set_status(1);
            con.printf("trace: no memory to read cpu %lu's ring: left out\n", cpu);
            windows[cpu].complete_from = COMPLETE_NEVER;
            continue;
        }
        u64 complete;
        ulong kept = read_window(*ring, cleared_at[cpu], want, select, (u32)cpu, records, complete);
        windows[cpu] = { records, kept, 0, complete };
        total += kept;
    }
    return total;
}

/* What collect() took, given back. */
void release_windows(Window windows[MAX_CPUS])
{
    for (ulong cpu = 0; cpu < MAX_CPUS; cpu++)
    {
        if (windows[cpu].records != nullptr)
            mm::free(windows[cpu].records);
        windows[cpu] = {};
    }
}

/* The clock and the counter together, once: every record's time is counted
   back from them. */
void now_point(u64& now_cycles, ulong& now_ns)
{
    ulong flags = hal::irq_save();
    now_cycles = hal::read_cycle_counter();
    now_ns = get_boot_time().get_value();
    hal::irq_restore(flags);
}

/* Why there is nothing to show: no ring, or the rings frozen, or nothing in
   them. */
void nothing_recorded(stdlib::Printer& con)
{
    if (!have_rings())
        con.printf("trace: nothing recorded -- no event has been turned on\n");
    else if (__atomic_load_n(&frozen, __ATOMIC_RELAXED))
        con.printf("trace: nothing recorded -- the rings are frozen: `trace thaw` to record\n");
    else
        con.printf("trace: nothing recorded\n");
}

/* The cycle count of the window's first record past the `skip` oldest: where
   what is shown begins. The windows' places are put back. */
u64 first_shown(Window windows[MAX_CPUS], ulong skip)
{
    const TraceRing::Record* r = nullptr;
    u64 first = 0;
    for (ulong taken = 0; merge_next(windows, MAX_CPUS, r); taken++)
    {
        if (taken == skip)
        {
            first = r->cycles;
            break;
        }
    }
    for (ulong cpu = 0; cpu < MAX_CPUS; cpu++)
        windows[cpu].next = 0;
    return first;
}

/* A CPU's part of what is shown that begins later than the rest -- its older
   records written over, or left out for room -- said, so that its silence
   before then is not read as a CPU that did nothing. */
void say_cut(stdlib::Printer& con, Window windows[MAX_CPUS], ulong skip, u64 now_cycles, ulong now_ns)
{
    u64 first = first_shown(windows, skip);
    for (ulong cpu = 0; cpu < MAX_CPUS; cpu++)
    {
        u64 from = windows[cpu].complete_from;
        if (from == COMPLETE_NEVER)
        {
            Cmd::set_status(1);
            con.printf("trace: cpu %lu: nothing of it could be read\n", cpu);
            continue;
        }
        if (from == 0 || from <= first)
            continue;
        ulong ns = record_ns(from, now_cycles, now_ns);
        con.printf("trace: cpu %lu: nothing before %lu.%06lu -- its older records were written over\n", cpu,
            ns / consts::NANO_SECS_IN_SEC, (ns / consts::NANO_SECS_IN_USEC) % USECS_IN_SEC);
    }
}

/* The newest `count` records of every ring (or of cpu `only`'s), merged by
   their cycle counts, of those `select` keeps. Takes control() to read the
   rings, and prints with it let go. */
void show(stdlib::Printer& con, ulong count, ulong only, const Select& select)
{
    Window windows[MAX_CPUS];
    ulong total;
    {
        stdlib::AutoLock lock(control());
        total = collect(windows, con, count, only, select);
    }
    u64 now_cycles;
    ulong now_ns;
    now_point(now_cycles, now_ns);

    /* Merged oldest first, the oldest past the newest `count` passed over. */
    ulong skip = (total > count) ? total - count : 0;
    if (total != 0)
        say_cut(con, windows, skip, now_cycles, now_ns);
    const TraceRing::Record* r;
    ulong taken = 0;
    while (merge_next(windows, MAX_CPUS, r))
    {
        if (taken++ < skip)
            continue;
        print_record(con, *r, record_ns(r->cycles, now_cycles, now_ns));
    }

    release_windows(windows);
    if (total == 0)
        nothing_recorded(con);
}

/* ---- `trace dump`: the window as JSON lines, a record a line ---- */

/* `s` as a JSON string: what a task's name is written as. */
void json_string(stdlib::Printer& con, const char* s)
{
    con.printf("\"");
    for (const char* p = s; *p != '\0'; p++)
    {
        auto c = (unsigned char)*p;
        if (c == '"' || c == '\\')
            con.printf("\\%c", c);
        else if (c < 0x20 || c >= 0x7F)
            con.printf("\\u%04x", (unsigned)c);
        else
            con.printf("%c", c);
    }
    con.printf("\"");
}

/* One record as an object: its time in ns since boot, the cpu it was
   recorded on, the event, and its fields as the description has them --
   in an object of their own, as some of them are called cpu too. A hex
   field is its number (JSON has no 0x) and an ns one is its ns, so that
   nothing of a record is rounded before a host sees it. */
void dump_record(stdlib::Printer& con, const TraceRing::Record& r, ulong ns)
{
    con.printf("{\"t\":%lu,\"cpu\":%u", ns, r.cpu);
    if (r.id >= COUNT || r.size != EVENTS[r.id].size)
    {
        /* Written by a kernel this one does not know: its number and size,
           and none of a payload it cannot read */
        con.printf(",\"ev\":null,\"id\":%u,\"size\":%u}\n", (unsigned)r.id, (unsigned)r.size);
        return;
    }

    const Event& e = EVENTS[r.id];
    con.printf(",\"ev\":\"%s\",\"f\":{", e.name);
    for (ulong i = 0; i < e.field_count; i++)
    {
        const Field& f = e.fields[i];
        u64 v = field_value(r, f);
        con.printf("%s\"%s\":", (i == 0) ? "" : ",", f.name);
        switch (f.kind)
        {
        case Kind::Signed:
            con.printf("%ld", (long)v);
            break;
        case Kind::Enum:
            if (v < f.name_count)
                json_string(con, f.names[v]);
            else
                con.printf("%lu", (ulong)v);
            break;
        case Kind::Comm:
        {
            char name[COMM_BYTES + 1];
            read_comm(r, f, name, sizeof(name));
            json_string(con, name);
            break;
        }
        case Kind::Ipv4:
            con.printf("\"%lu.%lu.%lu.%lu\"", octet(v, 0), octet(v, 1), octet(v, 2), octet(v, 3));
            break;
        case Kind::Hex:
        case Kind::Ns:
        case Kind::Since:
        case Kind::Unsigned:
        case Kind::Cpu:
        case Kind::Pid:
        default:
            con.printf("%lu", (ulong)v);
            break;
        }
    }
    con.printf("}}\n");
}

class FilePrinter final : public stdlib::Printer
{
public:
    FilePrinter()
        : file_(0)
        , offset_(0)
        , used_(0)
        , failed_(false)
    {
    }

    bool open(const char* path)
    {
        if (file_ != 0)
            return false;
        if (stdlib::str_len(path) >= 6 && stdlib::mem_cmp(path, "/logs/", 6) == 0
            && kernel_dir_create("/logs", 5) != 0)
        {
            failed_ = true;
            return false;
        }
        const u32 flags = FILE_OPEN_WRITE | FILE_OPEN_CREATE | FILE_OPEN_EXCLUSIVE;
        file_ = kernel_file_open_flags(0, path, stdlib::str_len(path), flags);
        failed_ = file_ == 0;
        return !failed_;
    }

    PRINTF_FORMAT(2, 3) void printf(const char* fmt, ...) override
    {
        va_list args;
        va_start(args, fmt);
        v_printf(fmt, args);
        va_end(args);
    }

    PRINTF_FORMAT(2, 0) void v_printf(const char* fmt, va_list args) override
    {
        char text[256];
        const int len = stdlib::vsn_printf(text, sizeof(text), fmt, args);
        if (len < 0)
        {
            failed_ = true;
            return;
        }
        append(text, (ulong)len);
    }

    void print_string(const char* s) override
    {
        append(s, stdlib::str_len(s));
    }

    void write(const char* buf, size_t len) override
    {
        append(buf, len);
    }

    void backspace() override
    {
    }

    bool good() const
    {
        return file_ != 0 && !failed_;
    }

    ulong bytes() const
    {
        return (ulong)offset_;
    }

    bool finish()
    {
        if (file_ == 0)
            return false;
        flush();
        if (!failed_ && kernel_file_fsync(file_) != 0)
            failed_ = true;
        kernel_file_close(file_);
        file_ = 0;
        return !failed_;
    }

private:
    void append(const char* data, ulong len)
    {
        while (len != 0 && !failed_)
        {
            if (used_ == sizeof(buffer_))
                flush();
            if (failed_)
                break;
            const ulong room = sizeof(buffer_) - used_;
            const ulong n = (len < room) ? len : room;
            stdlib::mem_cpy(buffer_ + used_, data, n);
            used_ += n;
            data += n;
            len -= n;
        }
    }

    void flush()
    {
        if (used_ == 0 || failed_)
            return;
        if (offset_ > ~(u64)0 - used_)
        {
            failed_ = true;
            return;
        }
        const long wrote = kernel_file_pwrite_grow(file_, offset_, buffer_, used_);
        if (wrote != (long)used_)
        {
            failed_ = true;
            return;
        }
        offset_ += used_;
        used_ = 0;
    }

    ulong file_;
    u64 offset_;
    ulong used_;
    bool failed_;
    char buffer_[4096];
};

void dump_window(stdlib::Printer& con, ulong records, u64 start, ulong limit_cpu, u64 now_cycles,
    ulong now_ns, bool paging, u64 cursor, bool more)
{
    con.printf("{\"window\":{\"records\":%lu,\"complete_from\":", records);
    if (start == COMPLETE_NEVER)
        con.printf("null,\"cpu\":%lu", limit_cpu);
    else if (start == 0)
        con.printf("0,\"cpu\":null");
    else
        con.printf("%lu,\"cpu\":%lu", record_ns(start, now_cycles, now_ns), limit_cpu);
    if (paging)
    {
        if (more)
            con.printf(",\"cursor\":%lu,\"more\":true", cursor);
        else
            con.printf(",\"cursor\":null,\"more\":false");
    }
    con.printf("}}\n");
}

struct DumpPage
{
    ulong records;
    bool more;
    u64 id;
    u64 now_cycles;
    ulong now_ns;
    bool raw_left[MAX_CPUS];
};

bool snapshot_cursor(DumpCursor& cursor, ulong only, const Select& select, stdlib::Printer& con)
{
    now_point(cursor.now_cycles, cursor.now_ns);
    stdlib::AutoLock lock(control());
    cursor.only = only;
    cursor.select = select;
    cursor.epoch = rings_epoch;
    for (ulong cpu = 0; cpu < MAX_CPUS; cpu++)
    {
        TraceRing* ring = __atomic_load_n(&rings[cpu], __ATOMIC_ACQUIRE);
        if (ring == nullptr || (only != MAX_CPUS && cpu != only))
            continue;
        const u64 head = ring->head();
        const u64 cleared = cleared_at[cpu];
        if (head <= cleared)
            continue;
        const u64 cap = ring->capacity();
        const u64 oldest = (head > cap) ? head - cap : 0;
        const u64 start = (cleared > oldest) ? cleared : oldest;
        cursor.next[cpu] = start;
        cursor.end[cpu] = head;
        if (start == cleared)
            continue;
        TraceRing::Record first;
        if (!ring->read(start, first))
        {
            con.printf("trace: cpu %lu's ring moved while its snapshot was made; try again\n", cpu);
            return false;
        }
        cursor.complete[cpu] = first.cycles;
    }
    return true;
}

DumpCursor* new_cursor(ulong only, const Select& select, ulong page_len, bool external, u64& id,
    stdlib::Printer& con)
{
    id = 0;
    auto fresh = static_cast<DumpCursor*>(mm::alloc(sizeof(DumpCursor), TAG));
    if (fresh == nullptr)
    {
        con.printf("trace: no memory for a dump cursor\n");
        return nullptr;
    }
    *fresh = {};
    fresh->page_len = page_len;
    if (!snapshot_cursor(*fresh, only, select, con))
    {
        mm::free(fresh);
        return nullptr;
    }
    if (!external)
        return fresh;

    stdlib::AutoLock lock(control());
    if (fresh->epoch != rings_epoch)
    {
        con.printf("trace: the rings changed while the snapshot was made; try again\n");
        mm::free(fresh);
        return nullptr;
    }
    dump_serial++;
    if (dump_serial == 0)
        dump_serial = 1;
    fresh->id = dump_serial;
    id = fresh->id;
    paged_dump = *fresh;
    paged_dump_active = true;
    paged_dump_busy = false;
    mm::free(fresh);
    return &paged_dump;
}

bool valid_page_cursor(DumpCursor& cursor, bool external, u64 expected, stdlib::Printer& con)
{
    if (!external)
        return true;
    if (paged_dump_active && &cursor == &paged_dump && cursor.id == expected)
        return true;
    con.printf("trace: no active dump cursor %lu; start another paged dump\n", expected);
    return false;
}

void rewind_page(DumpCursor& cursor, const u64 before[MAX_CPUS])
{
    for (ulong cpu = 0; cpu < MAX_CPUS; cpu++)
        cursor.next[cpu] = before[cpu];
}

bool collect_page(DumpCursor& cursor, ulong take, bool external, u64 expected, Window windows[MAX_CPUS],
    u64 before[MAX_CPUS], ulong& total, bool& lost, DumpPage& page, stdlib::Printer& con)
{
    total = 0;
    lost = false;
    stdlib::AutoLock lock(control());
    if (!valid_page_cursor(cursor, external, expected, con))
        return false;
    if (external && paged_dump_busy)
    {
        con.printf("trace: dump cursor %lu is already being read\n", expected);
        return false;
    }
    if (cursor.epoch != rings_epoch)
    {
        con.printf("trace: dump cursor %lu is stale: the rings were cleared or made again\n", expected);
        lost = true;
        return false;
    }

    page.id = cursor.id;
    page.now_cycles = cursor.now_cycles;
    page.now_ns = cursor.now_ns;
    for (ulong cpu = 0; cpu < MAX_CPUS; cpu++)
    {
        windows[cpu] = {};
        windows[cpu].complete_from = cursor.complete[cpu];
        before[cpu] = cursor.next[cpu];
        page.raw_left[cpu] = cursor.next[cpu] != cursor.end[cpu];
    }
    if (take == 0)
        return true;

    for (ulong cpu = 0; cpu < MAX_CPUS; cpu++)
    {
        if (cursor.next[cpu] == cursor.end[cpu])
            continue;
        TraceRing* ring = __atomic_load_n(&rings[cpu], __ATOMIC_ACQUIRE);
        if (ring == nullptr)
        {
            con.printf("trace: cpu %lu's ring is gone before the dump finished\n", cpu);
            rewind_page(cursor, before);
            lost = true;
            return false;
        }
        auto records = static_cast<TraceRing::Record*>(mm::alloc(take * sizeof(TraceRing::Record), TAG));
        if (records == nullptr)
        {
            con.printf("trace: no memory to read cpu %lu for the next page\n", cpu);
            rewind_page(cursor, before);
            return false;
        }
        windows[cpu].records = records;
        u64 next;
        ulong kept;
        if (!read_page(*ring, cursor.next[cpu], cursor.end[cpu], take, cursor.select, (u32)cpu,
                records, next, kept))
        {
            con.printf("trace: cpu %lu was overwritten before the dump reached index %lu; start another dump\n",
                cpu, next);
            rewind_page(cursor, before);
            lost = true;
            return false;
        }
        cursor.next[cpu] = next;
        page.raw_left[cpu] = next != cursor.end[cpu];
        windows[cpu].count = kept;
        total += kept;
    }
    if (external)
        paged_dump_busy = true;
    return true;
}

bool dump_page(DumpCursor& cursor, ulong take, bool header, bool emit, bool external, bool close_when_done,
    u64 expected, stdlib::Printer& out, FilePrinter* file, DumpPage& page, stdlib::Printer& con)
{
    Window windows[MAX_CPUS] = {};
    u64 before[MAX_CPUS];
    ulong total;
    bool lost;
    if (!collect_page(cursor, take, external, expected, windows, before, total, lost, page, con))
    {
        release_windows(windows);
        if (external && lost)
        {
            stdlib::AutoLock lock(control());
            if (paged_dump_active && paged_dump.id == expected)
                forget_paged_dump();
        }
        return false;
    }

    page.records = (total < take) ? total : take;
    page.more = total > take;
    for (ulong cpu = 0; cpu < MAX_CPUS && !page.more; cpu++)
        page.more = page.raw_left[cpu];

    if (header)
    {
        ulong limit_cpu;
        const u64 start = window_start(windows, MAX_CPUS, limit_cpu);
        dump_window(out, page.records, start, limit_cpu, page.now_cycles, page.now_ns,
            external, page.id, page.more);
    }
    ulong taken = 0;
    const TraceRing::Record* r;
    while (taken < page.records && merge_next(windows, MAX_CPUS, r))
    {
        if (emit)
            dump_record(out, *r, record_ns(r->cycles, page.now_cycles, page.now_ns));
        taken++;
        if (file != nullptr && !file->good())
            break;
    }
    const bool merged_all = taken == page.records;
    if (!merged_all)
        con.printf("trace: a page merge ended before its record count; the page was not committed\n");
    const bool commit = (file == nullptr || file->good()) && merged_all;

    bool valid = true;
    {
        stdlib::AutoLock lock(control());
        valid = valid_page_cursor(cursor, external, expected, con);
        if (valid)
        {
            if (!commit)
                rewind_page(cursor, before);
            else
            {
                for (ulong cpu = 0; cpu < MAX_CPUS; cpu++)
                {
                    Window& w = windows[cpu];
                    if (w.next < w.count)
                        cursor.next[cpu] = w.records[w.next].index;
                }
            }
            if (external && take != 0)
                paged_dump_busy = false;
            if (external && close_when_done && commit && !page.more)
                forget_paged_dump();
        }
    }
    release_windows(windows);
    return valid && commit;
}

bool skip_dump_records(DumpCursor& cursor, ulong left, bool external, u64 expected,
    stdlib::Printer& con, ulong& skipped)
{
    skipped = 0;
    while (skipped < left)
    {
        const ulong take = (left - skipped < SHOW_MAX) ? left - skipped : SHOW_MAX;
        DumpPage page;
        if (!dump_page(cursor, take, false, false, external, false, expected, con, nullptr, page, con))
            return false;
        skipped += page.records;
        if (page.records == 0 || !page.more)
            break;
    }
    return true;
}

void dump(stdlib::Printer& con, ulong count, ulong only, const Select& select)
{
    Window windows[MAX_CPUS];
    ulong total;
    {
        stdlib::AutoLock lock(control());
        total = collect(windows, con, count, only, select);
    }
    u64 now_cycles;
    ulong now_ns;
    now_point(now_cycles, now_ns);

    if (total == 0)
    {
        release_windows(windows);
        nothing_recorded(con);
        return;
    }

    /* The window first: how many records follow, and from when on none of
       them is missing -- where a reader of the dump may pair waits from, as
       `trace latency` does (scripts/trace-decode.py): 0 when nothing is,
       null when a CPU's part could not be read at all. */
    ulong skip = (total > count) ? total - count : 0;
    ulong limit_cpu;
    u64 start = window_start(windows, MAX_CPUS, limit_cpu);
    dump_window(con, total - skip, start, limit_cpu, now_cycles, now_ns, false, 0, false);

    const TraceRing::Record* r;
    ulong taken = 0;
    while (merge_next(windows, MAX_CPUS, r))
    {
        if (taken++ < skip)
            continue;
        dump_record(con, *r, record_ns(r->cycles, now_cycles, now_ns));
    }
    release_windows(windows);
}

/* ---- `trace latency`: how long a woken task waited for its CPU ---- */

/* A wait as text: ns, then us, then ms, then s, three decimals past the
   point -- the units a person reads a scheduler's waits in. */
void wait_text(char* to, ulong len, u64 ns)
{
    if (ns < consts::NANO_SECS_IN_USEC)
        stdlib::sn_printf(to, len, "%luns", (ulong)ns);
    else if (ns < consts::NANO_SECS_IN_MS)
        stdlib::sn_printf(to, len, "%lu.%03luus", (ulong)(ns / consts::NANO_SECS_IN_USEC),
            (ulong)(ns % consts::NANO_SECS_IN_USEC));
    else if (ns < consts::NANO_SECS_IN_SEC)
        stdlib::sn_printf(to, len, "%lu.%03lums", (ulong)(ns / consts::NANO_SECS_IN_MS),
            (ulong)((ns / consts::NANO_SECS_IN_USEC) % 1000));
    else
        stdlib::sn_printf(to, len, "%lu.%03lus", (ulong)(ns / consts::NANO_SECS_IN_SEC),
            (ulong)((ns / consts::NANO_SECS_IN_MS) % 1000));
}

void print_waits(stdlib::Printer& con, const WakePairing& pairing, WakeWait* waits, ulong walked, ulong cpus,
    u64 start, ulong limit_cpu, u64 now_cycles, ulong now_ns);

/* Each wakeup of the window `trace show` prints paired with the first
   switch to its task after it (WakePairing): the waits' percentiles, and
   the longest with their tasks and CPUs. Only from where every CPU's part
   of the window is whole (window_start): before, a wakeup's switch may be
   among what a ring lost. */
void latency(stdlib::Printer& con, ulong count, ulong only, const Select& select)
{
    Window windows[MAX_CPUS];
    ulong total;
    {
        stdlib::AutoLock lock(control());
        total = collect(windows, con, count, only, select);
    }
    u64 now_cycles;
    ulong now_ns;
    now_point(now_cycles, now_ns);

    ulong cpus = 0;
    for (ulong cpu = 0; cpu < MAX_CPUS; cpu++)
        cpus += (windows[cpu].count != 0) ? 1 : 0;

    ulong limit_cpu;
    u64 start = window_start(windows, MAX_CPUS, limit_cpu);
    if (start == COMPLETE_NEVER)
    {
        Cmd::set_status(1);
        con.printf("trace latency: cpu %lu's ring could not be read: no wait is paired across it\n", limit_cpu);
        release_windows(windows);
        return;
    }

    /* The walk meets at most the window's newest `count`, and a wait is a
       switch among them: room for that many */
    ulong walked = (total < count) ? total : count;
    WakeWait* waits = nullptr;
    if (walked != 0)
    {
        waits = static_cast<WakeWait*>(mm::alloc(walked * sizeof(WakeWait), TAG));
        if (waits == nullptr)
        {
            Cmd::set_status(1);
            con.printf("trace latency: no memory to hold %lu waits\n", walked);
            release_windows(windows);
            return;
        }
    }

    /* A pid's table of a few KiB: the heap's, not the shell's stack */
    auto pairing = new (mm::NO_THROW) WakePairing(waits, walked, start, cycle_counter_delta_to_ns);
    if (pairing == nullptr)
    {
        Cmd::set_status(1);
        con.printf("trace latency: no memory to pair waits\n");
        if (waits != nullptr)
            mm::free(waits);
        release_windows(windows);
        return;
    }
    ulong skip = total - walked;
    const TraceRing::Record* r;
    ulong taken = 0;
    while (merge_next(windows, MAX_CPUS, r))
    {
        if (taken++ < skip)
            continue;
        pairing->feed(*r);
    }
    release_windows(windows);
    print_waits(con, *pairing, waits, walked, cpus, start, limit_cpu, now_cycles, now_ns);
    delete pairing;
    if (waits != nullptr)
        mm::free(waits);
}

/* What latency paired, said: the counts, why some were left out, the
   percentiles and the longest five. */
void print_waits(stdlib::Printer& con, const WakePairing& pairing, WakeWait* waits, ulong walked, ulong cpus,
    u64 start, ulong limit_cpu, u64 now_cycles, ulong now_ns)
{
    ulong ran = pairing.waits();
    con.printf("trace latency: %lu records on %lu cpus -- %lu wakeups, %lu ran in the window, %lu not run in it\n",
        walked, cpus, pairing.wakeups(), ran, pairing.pending());
    if (pairing.before_start() != 0)
    {
        ulong ns = record_ns(start, now_cycles, now_ns);
        con.printf("  the oldest %lu left out: cpu %lu holds nothing before %lu.%06lu -- its older records were "
            "written over\n", pairing.before_start(), limit_cpu, ns / consts::NANO_SECS_IN_SEC,
            (ns / consts::NANO_SECS_IN_USEC) % USECS_IN_SEC);
    }
    if (pairing.superseded() != 0)
        con.printf("  %lu wakeups were followed by another of their task's before any switch to it\n",
            pairing.superseded());
    if (pairing.strange() != 0)
        con.printf("  %lu wakeups named a pid past the table's %lu, and are left out\n", pairing.strange(),
            WakePairing::PID_SLOTS);
    if (pairing.dropped() != 0)
        con.printf("  %lu waits found no room, and are left out\n", pairing.dropped());
    if (ran == 0)
    {
        if (walked != 0)
            con.printf("  no wakeup of the window was followed by its task's switch -- "
                "`trace on sched_switch,sched_wakeup`, and a window with both in it\n");
        return;
    }

    /* p50, p90, p99 and the most: the waits sorted, so that a percentile is
       one index -- a histogram's would be its buckets' bounds */
    auto sorted = static_cast<u32*>(mm::alloc(ran * sizeof(u32), TAG));
    if (sorted == nullptr)
    {
        Cmd::set_status(1);
        con.printf("  no memory to sort %lu waits\n", ran);
        return;
    }
    for (ulong i = 0; i < ran; i++)
        sorted[i] = waits[i].ns;
    sort_u32(sorted, ran);

    const ulong P50 = 50;
    const ulong P90 = 90;
    const ulong P99 = 99;
    char p50[32];
    char p90[32];
    char p99[32];
    char pmax[32];
    wait_text(p50, sizeof(p50), sorted[percentile_index(ran, P50)]);
    wait_text(p90, sizeof(p90), sorted[percentile_index(ran, P90)]);
    wait_text(p99, sizeof(p99), sorted[percentile_index(ran, P99)]);
    wait_text(pmax, sizeof(pmax), sorted[ran - 1]);
    con.printf("  wait p50 %s p90 %s p99 %s max %s\n", p50, p90, p99, pmax);

    /* The five longest, each with its task and CPUs: what a histogram
       cannot say */
    const ulong WORST = 5;
    ulong worst[WORST];
    ulong n = top_waits(waits, ran, worst, WORST);
    con.printf("  the longest:\n");
    for (ulong i = 0; i < n; i++)
    {
        const WakeWait& ww = waits[worst[i]];
        char text[32];
        wait_text(text, sizeof(text), ww.ns);
        con.printf("    %9s pid %u %-12s cpu %u -> %u\n", text, ww.pid, ww.comm, ww.woken_cpu, ww.ran_cpu);
    }
    mm::free(sorted);
}

void stat(stdlib::Printer& con)
{
    const ulong kib = ring_size_kib();
    con.printf("trace: rings of %lu KiB a cpu (%lu records)%s%s\n", kib, kib * consts::KB / TraceRing::SLOT_BYTES,
        have_rings() ? "" : ", none made yet",
        __atomic_load_n(&frozen, __ATOMIC_RELAXED) ? ", frozen" : "");

    u64 armed = __atomic_load_n(&wakeup_trigger_ns, __ATOMIC_RELAXED);
    if (armed != 0)
    {
        char text[32];
        wait_text(text, sizeof(text), armed);
        con.printf("trace: a wakeup trigger is armed: the rings freeze when a wakeup waits over %s\n", text);
    }

    WakeupTrigger t;
    bool busy;
    if (triggered(t, busy))
    {
        char text[32];
        char name[COMM_BYTES + 1] = {};
        stdlib::mem_cpy(name, t.comm, COMM_BYTES);
        wait_text(text, sizeof(text), t.waited_ns);
        ulong at = (ulong)t.at_ns;
        con.printf("trace: frozen by the wakeup trigger: pid %u %s waited %s on cpu %u, at %lu.%06lu\n",
            (u32)(t.pid_cpu >> 32), name, text, (u32)t.pid_cpu, at / consts::NANO_SECS_IN_SEC,
            (at / consts::NANO_SECS_IN_USEC) % USECS_IN_SEC);
    }
    else if (busy)
    {
        con.printf("trace: the wakeup trigger's record was being written at every look: ask again\n");
    }

    con.printf("cpu      written       kept    dropped\n");
    for (ulong cpu = 0; cpu < MAX_CPUS; cpu++)
    {
        TraceRing* ring = __atomic_load_n(&rings[cpu], __ATOMIC_ACQUIRE);
        if (ring == nullptr)
            continue;
        u64 head = ring->head();
        u64 kept = head - cleared_at[cpu];
        if (kept > ring->capacity())
            kept = ring->capacity();
        con.printf("%3lu %12lu %10lu %10lu\n", cpu, (ulong)head, (ulong)kept, (ulong)ring->dropped());
    }
}

void list(stdlib::Printer& con)
{
    for (ulong i = 0; i < COUNT; i++)
    {
        const Event& e = EVENTS[i];
        con.printf("  %s %-22s %-8s %s\n", on((Id)i) ? "on " : "off", e.name, e.group, e.help);
    }
}

/* `trace test [n]`: n Test records on this CPU -- one CPU's: preemption is
   off for the loop, so that nothing moves the shell to another CPU midway
   and the records stay in the ring the line names. */
void test_records(stdlib::Printer& con, ulong n)
{
    if (!on(Id::Test))
    {
        con.printf("trace: `trace on test` first\n");
        return;
    }
    if (__atomic_load_n(&frozen, __ATOMIC_RELAXED))
    {
        con.printf("trace: the rings are frozen -- `trace thaw` first\n");
        return;
    }
    preempt_disable();
    ulong cpu = CpuTable::get_instance().get_current_cpu_id();
    for (ulong i = 0; i < n; i++)
    {
        Test t = { i, i * 0x9E3779B97F4A7C15ULL };
        emit(Id::Test, t);
    }
    preempt_enable();
    con.printf("trace: %lu test records on cpu %lu\n", n, cpu);
}

/* A record of event `n` into the ring `table` has for this CPU, as record()
   writes one: with interrupts off, from the table's slot for the CPU it
   runs on. The kernel's rings, or `trace bench`'s own. In line in every
   caller, as everything it does is -- the CPU's own instructions for the
   interrupts and the counter, the slot's stores -- so that a record is
   straight-line code with no call in it. */
inline __attribute__((always_inline)) void write_through(TraceRing* const* table, ulong n, ulong size,
    const u64 (&words)[TraceRing::PAYLOAD_WORDS], u64 stamp = 0)
{
    ulong flags = hal::irq_save();
    ulong cpu = hal::get_current_cpu_hw_id();
    if (likely(cpu < MAX_CPUS))
    {
        TraceRing* ring = __atomic_load_n(&table[cpu], __ATOMIC_ACQUIRE);
        if (likely(ring != nullptr))
            ring->write_words((u16)n, stamp ? stamp : hal::read_cycle_counter_unordered(), size, words);
    }
    hal::irq_restore(flags);
}

/* A record of event `n`, `size` bytes of it in `words`, into the kernel's
   rings: what record() and the kernel's own sites' builders (put) do. */
inline __attribute__((always_inline)) void record_in(ulong n, ulong size,
    const u64 (&words)[TraceRing::PAYLOAD_WORDS], u64 stamp = 0)
{
    if (BUG_ON(n >= COUNT || size != EVENTS[n].size))
        return;
    if (unlikely(__atomic_load_n(&frozen, __ATOMIC_RELAXED)))
        return;
    write_through(rings, n, size, words, stamp);
}

/* What `trace bench` measured: picoseconds an iteration, and the CPU it ran
   on, first and last -- one CPU unless the shell's task moved midway. */
struct BenchResult
{
    ulong cpu_first;
    ulong cpu_last;
    /* A tracepoint that is off, over an empty loop's iteration */
    ulong off_ps;
    /* A record, all of it, into a ring of its own */
    ulong record_ps;
    /* Its parts, each over an empty loop's iteration: interrupts off and
       back, the cycle counter's read, and the slot's stores alone */
    ulong irq_ps;
    ulong counter_ps;
    ulong slot_ps;
    /* The counter read ordered, as what times an interval reads it: what a
       record would pay for its stamp without read_cycle_counter_unordered */
    ulong ordered_ps;
    /* The slot's stores into a ring of `trace size`'s KiB instead, round it
       a few times: what its pages cost the TLB and its lines the caches,
       that 64 KiB of chunk does not show. 0 KiB: not measured -- the size
       is the chunk's, or no memory for it */
    ulong big_kib;
    ulong big_slot_ps;
    /* False: no memory for the ring of its own */
    bool ring;
};

/* How many iterations each of `trace bench`'s loops makes: the off one and
   the empty one it is measured against; a record's; and each part's. */
const ulong BENCH_OFF_LOOPS = 10000000;
const ulong BENCH_ON_LOOPS = 100000;
const ulong BENCH_PART_LOOPS = 1000000;

/* `cycles` over `loops` iterations in picoseconds an iteration, the empty
   loop's share of them -- `empty` cycles over BENCH_OFF_LOOPS -- taken off. */
ulong per_iteration_ps(u64 cycles, ulong loops, u64 empty)
{
    u64 share = empty * loops / BENCH_OFF_LOOPS;
    u64 net = (cycles > share) ? cycles - share : 0;
    /* Nanoseconds of the whole loop first: the conversion's product of a
       count this big times a thousand could overflow */
    return cycle_counter_delta_to_ns(net) * 1000 / loops;
}

/* `trace bench`'s measurements, on the CPU this runs on: the tracepoint off,
   a record on -- into a ring of its own, every CPU's slot of a table of its
   own pointing at it, its caller its only writer, so that what the kernel's
   rings hold stays as it was, frozen or not -- and the record's parts. */
void measure(BenchResult& r)
{
    bool was_on = on(Id::Test);
    ulong hits = 0;
    auto& cpus = CpuTable::get_instance();
    r.cpu_first = cpus.get_current_cpu_id();

    __atomic_store_n(&enabled[(ulong)Id::Test], 0, __ATOMIC_RELEASE);
    u64 start = hal::read_cycle_counter();
    for (ulong i = 0; i < BENCH_OFF_LOOPS; i++)
    {
        if (unlikely(on(Id::Test)))
            hits++;
        hal::compiler_barrier();
    }
    u64 off_cycles = hal::read_cycle_counter() - start;

    start = hal::read_cycle_counter();
    for (ulong i = 0; i < BENCH_OFF_LOOPS; i++)
        hal::compiler_barrier();
    u64 empty_cycles = hal::read_cycle_counter() - start;

    r.off_ps = per_iteration_ps(off_cycles, BENCH_OFF_LOOPS, empty_cycles);
    __atomic_store_n(&enabled[(ulong)Id::Test], was_on ? 1 : 0, __ATOMIC_RELEASE);
    (void)hits;

    /* Interrupts off and back as a record has them: on before, so that the
       restore is the STI a site with interrupts on pays */
    start = hal::read_cycle_counter();
    for (ulong i = 0; i < BENCH_PART_LOOPS; i++)
    {
        ulong flags = hal::irq_save();
        hal::compiler_barrier();
        hal::irq_restore(flags);
    }
    r.irq_ps = per_iteration_ps(hal::read_cycle_counter() - start, BENCH_PART_LOOPS, empty_cycles);

    u64 sum = 0;
    start = hal::read_cycle_counter();
    for (ulong i = 0; i < BENCH_PART_LOOPS; i++)
    {
        sum += hal::read_cycle_counter_unordered();
        hal::compiler_barrier();
    }
    r.counter_ps = per_iteration_ps(hal::read_cycle_counter() - start, BENCH_PART_LOOPS, empty_cycles);

    start = hal::read_cycle_counter();
    for (ulong i = 0; i < BENCH_PART_LOOPS; i++)
    {
        sum += hal::read_cycle_counter();
        hal::compiler_barrier();
    }
    r.ordered_ps = per_iteration_ps(hal::read_cycle_counter() - start, BENCH_PART_LOOPS, empty_cycles);
    (void)sum;

    TraceRing ring;
    r.ring = ring.init(1, TAG);
    if (!r.ring)
    {
        r.cpu_last = cpus.get_current_cpu_id();
        return;
    }
    TraceRing* table[MAX_CPUS];
    for (ulong i = 0; i < MAX_CPUS; i++)
        table[i] = &ring;

    /* The slot's stores alone: interrupts left on -- the ring is this
       loop's alone, whichever CPU it runs on -- and the counter not read */
    start = hal::read_cycle_counter();
    for (ulong i = 0; i < BENCH_ON_LOOPS; i++)
    {
        Test t = { i, i };
        u64 w[TraceRing::PAYLOAD_WORDS] = {};
        payload_words(t, w);
        ring.write_words((u16)Id::Test, i, sizeof(t), w);
    }
    r.slot_ps = per_iteration_ps(hal::read_cycle_counter() - start, BENCH_ON_LOOPS, empty_cycles);

    /* The same into a ring of the size records go into, round it four
       times at least: past the first round every slot is one written a
       ring ago, its line and its page's translation as the rest of the
       loop left them */
    r.big_kib = 0;
    ulong kib = ring_size_kib();
    if (kib > MIN_RING_KIB)
    {
        TraceRing big;
        if (big.init(kib / MIN_RING_KIB, TAG))
        {
            const ulong ROUNDS = 4;
            ulong loops = stdlib::max(BENCH_ON_LOOPS, ROUNDS * big.capacity());
            start = hal::read_cycle_counter();
            for (ulong i = 0; i < loops; i++)
            {
                Test t = { i, i };
                u64 w[TraceRing::PAYLOAD_WORDS] = {};
                payload_words(t, w);
                big.write_words((u16)Id::Test, i, sizeof(t), w);
            }
            r.big_slot_ps = per_iteration_ps(hal::read_cycle_counter() - start, loops, empty_cycles);
            r.big_kib = kib;
            big.release();
        }
    }

    /* A record, all of it, as the kernel's sites write one */
    start = hal::read_cycle_counter();
    for (ulong i = 0; i < BENCH_ON_LOOPS; i++)
    {
        Test t = { i, i };
        u64 w[TraceRing::PAYLOAD_WORDS] = {};
        payload_words(t, w);
        write_through(table, (ulong)Id::Test, sizeof(t), w);
    }
    u64 on_cycles = hal::read_cycle_counter() - start;
    r.record_ps = cycle_counter_delta_to_ns(on_cycles) * 1000 / BENCH_ON_LOOPS;
    ring.release();
    r.cpu_last = cpus.get_current_cpu_id();
}

/* `trace bench cpu=N`'s task: the measurements on the CPU it is pinned to. */
void bench_task(void* ctx)
{
    measure(*static_cast<BenchResult*>(ctx));
}

/* The CPU `trace bench` measures on when told none: the shell's own. */
const ulong BENCH_HERE = MAX_CPUS;

/* `trace bench [cpu=N]`: what a tracepoint costs a CPU off, and on -- the
   shell's, or N's, by a task pinned to it that the shell waits for. */
void bench(stdlib::Printer& con, ulong cpu)
{
    BenchResult r = {};
    if (cpu == BENCH_HERE)
    {
        measure(r);
    }
    else
    {
        Task* task = mm::talloc<Task, TAG>("trace/bench");
        if (task == nullptr)
        {
            Cmd::set_status(1);
            con.printf("trace bench: no memory for a task on cpu %lu\n", cpu);
            return;
        }
        /* What it measures is that CPU's */
        task->pin_to_cpu(cpu);
        if (!task->start(bench_task, &r))
        {
            task->put();
            Cmd::set_status(1);
            con.printf("trace bench: could not start a task on cpu %lu\n", cpu);
            return;
        }
        task->wait();
        task->put();
    }

    if (r.cpu_first == r.cpu_last)
        con.printf("trace bench: on cpu %lu\n", r.cpu_first);
    else
        con.printf("trace bench: on cpu %lu, then cpu %lu -- moved midway\n", r.cpu_first, r.cpu_last);
    con.printf("trace bench: a tracepoint that is off, %lu.%03lu ns over an empty loop's iteration (%lu loops)\n",
        r.off_ps / 1000, r.off_ps % 1000, BENCH_OFF_LOOPS);
    if (!r.ring)
    {
        Cmd::set_status(1);
        con.printf("trace bench: no memory for a ring of its own, to time one that is on\n");
        return;
    }
    con.printf("trace bench: one that is on, %lu.%03lu ns a record (%lu records into a ring of its own)\n",
        r.record_ps / 1000, r.record_ps % 1000, BENCH_ON_LOOPS);
    con.printf("trace bench: of it, each over an empty loop's iteration: interrupts off and back %lu.%03lu ns, "
        "the cycle counter %lu.%03lu ns (ordered: %lu.%03lu ns), the slot's stores %lu.%03lu ns\n",
        r.irq_ps / 1000, r.irq_ps % 1000, r.counter_ps / 1000, r.counter_ps % 1000, r.ordered_ps / 1000,
        r.ordered_ps % 1000, r.slot_ps / 1000, r.slot_ps % 1000);
    if (r.big_kib != 0)
        con.printf("trace bench: the slot's stores into a ring of %lu KiB, as `trace size` makes them: %lu.%03lu ns "
            "(into %lu KiB: %lu.%03lu ns)\n", r.big_kib, r.big_slot_ps / 1000, r.big_slot_ps % 1000, MIN_RING_KIB,
            r.slot_ps / 1000, r.slot_ps % 1000);
}

/* The words of `args` past the first, each into `words` (up to `max`, of
   `len` bytes each). */
const ulong WORDS_MAX = 16;
const ulong WORD_LEN = 32;

/* What of a line split() did not take */
struct Left
{
    ulong dropped;  /* words past WORDS_MAX */
    ulong cut;      /* words longer than WORD_LEN - 1 */
    bool bad_file;
};

/* The words of a line, WORDS_MAX of them at most, each cut to WORD_LEN - 1;
   what did not fit is counted into left, for whole() to refuse the line
   by. They used to be dropped and cut without a word: `trace on` of
   seventeen events turned on sixteen. */
ulong split(const char* args, char words[WORDS_MAX][WORD_LEN], Left& left, char* file_word = nullptr)
{
    ulong n = 0;
    ulong dropped = 0;
    ulong cut = 0;
    bool bad_file = false;
    if (file_word != nullptr)
        file_word[0] = '\0';
    const char* end;
    for (const char* tok = stdlib::next_token(args, end); tok; tok = stdlib::next_token(end, end))
    {
        const ulong token_len = (ulong)(end - tok);
        if (file_word != nullptr && n > 0 && stdlib::str_cmp(words[0], "dump") == 0 && token_len >= 5
            && stdlib::mem_cmp(tok, "file=", 5) == 0)
        {
            if (file_word[0] != '\0' || token_len == 5 || token_len - 5 >= TRACE_PATH_MAX)
                bad_file = true;
            else
            {
                stdlib::mem_cpy(file_word, tok, token_len);
                file_word[token_len] = '\0';
            }
            continue;
        }
        char token[WORDS_MAX * WORD_LEN];
        if ((ulong)(end - tok) >= sizeof(token))
            cut++;
        stdlib::token_copy(tok, end, token, sizeof(token));
        /* Commas split words too, as spaces do: `trace on
           sched_switch,sched_wakeup`. An empty word between two is none. */
        const char* from = token;
        for (;;)
        {
            const char* comma = from;
            while (*comma != '\0' && *comma != ',')
                comma++;
            ulong len = (ulong)(comma - from);
            if (len != 0 && n < WORDS_MAX)
            {
                if (len >= WORD_LEN)
                {
                    len = WORD_LEN - 1;
                    cut++;
                }
                stdlib::mem_cpy(words[n], from, len);
                words[n][len] = '\0';
                n++;
            }
            else if (len != 0)
            {
                dropped++;
            }
            if (*comma == '\0')
                break;
            from = comma + 1;
        }
    }
    left.dropped = dropped;
    left.cut = cut;
    left.bad_file = bad_file;
    return n;
}

/* Whether split() took all of a line; said, and nothing to be done with the
   line, when it did not: a list acted on as far as it fitted is a command
   that did part of what was typed. */
bool whole(const Left& left, stdlib::Printer& con)
{
    if (left.bad_file)
    {
        con.printf("trace: dump takes one file=/absolute/path, of at most %lu path characters\n", TRACE_PATH_MAX - 1);
        return false;
    }
    if (left.dropped == 0 && left.cut == 0)
        return true;

    con.printf("trace: %lu words a line at most, of %lu characters each: this one has %lu more, and %lu longer -- "
        "nothing done\n", WORDS_MAX, WORD_LEN - 1, left.dropped, left.cut);
    return false;
}

}

void record(ulong id_size, u64 w0, u64 w1, u64 w2, u64 w3, u64 w4)
{
    const u64 words[TraceRing::PAYLOAD_WORDS] = { w0, w1, w2, w3, w4 };
    record_in(id_size & RECORD_ID_MASK, id_size >> RECORD_SIZE_SHIFT, words);
}

bool set_ring_kib(ulong kib, stdlib::Printer& con)
{
    if (!valid_ring_kib(kib))
    {
        con.printf("trace: a ring is %lu KiB times a power of two, up to %lu KiB (now %lu)\n",
            MIN_RING_KIB, MAX_RING_KIB, ring_size_kib());
        return false;
    }
    stdlib::AutoLock lock(control());
    /* Atomics: ring_size_kib() reads it without the lock. */
    ulong was = __atomic_load_n(&ring_kib, __ATOMIC_RELAXED);
    __atomic_store_n(&ring_kib, kib, __ATOMIC_RELAXED);
    /* Rings made already are made again at the new size: what they held
       goes with them, and so does a freeze, or a trigger armed to keep it */
    if (have_rings())
    {
        if (!make_rings(con))
        {
            __atomic_store_n(&ring_kib, was, __ATOMIC_RELAXED);
            return false;
        }
        thaw();
    }
    return true;
}

ulong ring_size_kib()
{
    return __atomic_load_n(&ring_kib, __ATOMIC_RELAXED);
}

void free_rings()
{
    stdlib::AutoLock lock(control());
    for (ulong i = 0; i < COUNT; i++)
        __atomic_store_n(&enabled[i], 0, __ATOMIC_RELEASE);
    /* As it was before the first `trace on`: no freeze, no trigger, so that
       the rings the next one makes record */
    thaw();
    TraceRing* none[MAX_CPUS] = {};
    swap_rings(none, nullptr);
}

ulong read_cpu(ulong cpu, Id id, TraceRing::Record* out, ulong max)
{
    if (cpu >= MAX_CPUS || max == 0)
        return 0;
    stdlib::AutoLock lock(control());
    TraceRing* ring = __atomic_load_n(&rings[cpu], __ATOMIC_ACQUIRE);
    if (ring == nullptr)
        return 0;

    u64 head = ring->head();
    u64 from = cleared_at[cpu];
    if (head > ring->capacity() && head - ring->capacity() > from)
        from = head - ring->capacity();

    /* The newest `max` of `id`'s: the ring walked from its newest back, the
       ones kept turned round after. */
    ulong got = 0;
    for (u64 index = head; index > from && got < max; index--)
    {
        TraceRing::Record r;
        if (!ring->read(index - 1, r) || r.id != (u16)id)
            continue;
        r.cpu = (u32)cpu;
        out[got++] = r;
    }
    for (ulong i = 0; i < got / 2; i++)
    {
        TraceRing::Record t = out[i];
        out[i] = out[got - 1 - i];
        out[got - 1 - i] = t;
    }
    return got;
}

const Event& event(Id id)
{
    return EVENTS[(ulong)id < COUNT ? (ulong)id : 0];
}

static long set_events(const char* what, bool turn_on, stdlib::Printer& con, bool& unknown)
{
    char words[WORDS_MAX][WORD_LEN] = {};
    Left left = {};
    ulong n = split(what, words, left);
    if (!whole(left, con))
        return -1;
    if (n == 0)
    {
        con.printf("trace: name events, groups or `all`\n");
        return -1;
    }

    EventMask chosen = 0;
    for (ulong w = 0; w < n; w++)
    {
        if (!name_mask(words[w], chosen))
        {
            unknown = true;
            con.printf("trace: no event or group called %s\n", words[w]);
        }
    }
    long named = 0;
    for (ulong i = 0; i < COUNT; i++)
        named += ((chosen & event_bit(i)) != 0) ? 1 : 0;
    if (named == 0)
        return -1;

    stdlib::AutoLock lock(control());
    if (turn_on && !have_rings() && !make_rings(con))
        return -1;
    for (ulong i = 0; i < COUNT; i++)
    {
        if ((chosen & event_bit(i)) != 0)
            __atomic_store_n(&enabled[i], turn_on ? 1 : 0, __ATOMIC_RELEASE);
    }
    /* On, and recording nothing, would be a trace that looks empty */
    if (turn_on && __atomic_load_n(&frozen, __ATOMIC_RELAXED))
        con.printf("trace: the rings are frozen -- nothing is recorded until `trace thaw`\n");
    return named;
}

long set(const char* what, bool turn_on, stdlib::Printer& con)
{
    bool unknown = false;
    return set_events(what, turn_on, con, unknown);
}

void boot_on(const char* list)
{
    if (list == nullptr || list[0] == '\0')
        return;

    /* The boot's printer: whatever it says goes to the log. */
    class LogPrinter final : public stdlib::Printer
    {
    public:
        PRINTF_FORMAT(2, 3) void printf(const char* fmt, ...) override
        {
            va_list args;
            va_start(args, fmt);
            v_printf(fmt, args);
            va_end(args);
        }
        PRINTF_FORMAT(2, 0) void v_printf(const char* fmt, va_list args) override
        {
            char line[256];
            int len = stdlib::vsn_printf(line, sizeof(line), fmt, args);
            /* klog ends the line itself */
            if (len > 0 && (size_t)len < sizeof(line) && line[len - 1] == '\n')
                line[len - 1] = '\0';
            klog(0, "%s", line);
        }
        void print_string(const char* s) override
        {
            klog(0, "%s", s);
        }
        void backspace() override
        {
        }
    };
    LogPrinter log;

    long named = set(list, true, log);
    if (named > 0)
        klog(0, "trace: %ld events on from boot (tracepoints=%s)", named, list);
}

/* show's, dump's and latency's arguments: [n] [cpu=N] [event|group|all...]
   [field=value...]. dump also takes offset=/len=/cursor= and a file= word
   split() kept whole. */
struct WindowArgs
{
    ulong count;
    ulong only;
    Select select;
    bool count_set;
    bool selection_set;
    bool offset_set;
    bool len_set;
    bool cursor_set;
    ulong offset;
    ulong length;
    ulong cursor;
    char file[TRACE_PATH_MAX];
};

/* A number as a field filter takes one: decimal, or hex after 0x. */
bool parse_filter_number(const char* text, u64& value)
{
    if (text[0] == '0' && (text[1] == 'x' || text[1] == 'X'))
    {
        const ulong HEX_DIGITS_MAX = 16;
        value = 0;
        ulong digits = 0;
        for (const char* c = text + 2; *c != '\0'; c++)
        {
            u8 nibble = stdlib::hex_char_to_nibble(*c);
            if (nibble == 0xFF || ++digits > HEX_DIGITS_MAX)
                return false;
            value = (value << 4) | nibble;
        }
        return digits != 0;
    }
    ulong v;
    if (!stdlib::parse_ulong(text, v))
        return false;
    value = v;
    return true;
}

/* `name=value` made the next of `select`'s field filters: for each event of
   its mask, the field called `name` -- where it lies, and the value it is to
   be: `value` as a number, or for an enumeration the place of that name in
   the event's own names. False, said, when no event of the mask has such a
   field that can be such a value: a filter that would match nothing is a
   mistake to say, as a word that names nothing is. */
bool field_filter(const char* name, const char* value, Select& select, stdlib::Printer& con)
{
    if (select.filter_count >= FIELD_FILTERS_MAX)
    {
        con.printf("trace: %lu field filters at most\n", FIELD_FILTERS_MAX);
        return false;
    }
    FieldFilter& f = select.filters[select.filter_count];
    u64 number = 0;
    const bool numeric = parse_filter_number(value, number);
    bool any = false;
    bool a_time = false;
    for (ulong id = 0; id < COUNT; id++)
    {
        f.offset[id] = 0;
        f.size[id] = 0;
        f.value[id] = 0;
        if (select.mask != ALL_EVENTS && (event_bit(id) & select.mask) == 0)
            continue;
        const Event& e = EVENTS[id];
        for (ulong i = 0; i < e.field_count; i++)
        {
            const Field& field = e.fields[i];
            if (stdlib::str_cmp(field.name, name) != 0)
                continue;
            u64 v = 0;
            bool fits = false;
            /* Not a field to match a value against: what it holds is half
               of a stamp, shown as the time from it to the record's. A
               number given for it was compared with the stamp's bits. */
            if (field.kind == Kind::Since)
            {
                a_time = true;
                break;
            }
            if (numeric)
            {
                v = number;
                fits = field.size >= sizeof(u64) || v < ((u64)1 << (8 * field.size));
            }
            else if (field.kind == Kind::Enum && field.names != nullptr)
            {
                for (ulong k = 0; k < field.name_count; k++)
                {
                    if (stdlib::str_cmp(field.names[k], value) == 0)
                    {
                        v = k;
                        fits = true;
                        break;
                    }
                }
            }
            if (fits && field.size <= sizeof(u64))
            {
                f.offset[id] = field.offset;
                f.size[id] = field.size;
                f.value[id] = v;
                any = true;
            }
            break;
        }
    }
    if (!any)
    {
        if (a_time)
            con.printf("trace: %s is a time, shown from a stamp the record holds: not a field to filter by\n", name);
        else
            con.printf("trace: no event of the window has a field %s that can be %s\n", name, value);
        return false;
    }
    select.filter_count++;
    return true;
}

/* The window the words after the verb ask for -- false, said, for a word
   that is none of n (1 up; SHOW_MAX at most, more taken as it), cpu=N of a
   running CPU, or what `trace on` takes: a word that names nothing is a
   mistake to say, not a filter that silently matches nothing. */
bool window_args(char words[WORDS_MAX][WORD_LEN], ulong n, WindowArgs& out, bool dump,
    const char* file_word, stdlib::Printer& con)
{
    const ulong CPU_PREFIX_LEN = 4;
    const ulong OFFSET_PREFIX_LEN = 7;
    const ulong LEN_PREFIX_LEN = 4;
    const ulong CURSOR_PREFIX_LEN = 7;
    out.count = SHOW_DEFAULT;
    out.only = MAX_CPUS;
    out.select.mask = 0;
    out.select.filter_count = 0;
    out.count_set = false;
    out.selection_set = false;
    out.offset_set = false;
    out.len_set = false;
    out.cursor_set = false;
    out.offset = 0;
    out.length = SHOW_MAX;
    out.cursor = 0;
    out.file[0] = '\0';
    if (dump && file_word[0] != '\0')
    {
        const ulong len = stdlib::str_len(file_word + 5);
        if (file_word[5] != '/' || len >= sizeof(out.file))
        {
            con.printf("trace: file= takes an absolute path of at most %lu characters\n", sizeof(out.file) - 1);
            return false;
        }
        stdlib::mem_cpy(out.file, file_word + 5, len + 1);
    }
    /* The words that are field filters, resolved once the events are known */
    ulong filters[FIELD_FILTERS_MAX] = {};
    ulong filter_words = 0;
    for (ulong w = 1; w < n; w++)
    {
        ulong value;
        if (stdlib::mem_cmp(words[w], "cpu=", CPU_PREFIX_LEN) == 0)
        {
            if (!stdlib::parse_ulong(words[w] + CPU_PREFIX_LEN, value) || value >= MAX_CPUS
                || !CpuTable::get_instance().get_running_cpus().contains(value))
            {
                con.printf("trace: no running cpu %s\n", words[w] + CPU_PREFIX_LEN);
                return false;
            }
            out.only = value;
            out.selection_set = true;
        }
        else if (dump && stdlib::mem_cmp(words[w], "offset=", OFFSET_PREFIX_LEN) == 0)
        {
            if (out.offset_set || !stdlib::parse_ulong(words[w] + OFFSET_PREFIX_LEN, out.offset))
            {
                con.printf("trace: offset= takes one non-negative record index\n");
                return false;
            }
            out.offset_set = true;
        }
        else if (dump && stdlib::mem_cmp(words[w], "len=", LEN_PREFIX_LEN) == 0)
        {
            if (out.len_set || !stdlib::parse_ulong(words[w] + LEN_PREFIX_LEN, out.length)
                || out.length > SHOW_MAX)
            {
                con.printf("trace: len= takes one length of 0 to %lu records\n", SHOW_MAX);
                return false;
            }
            out.len_set = true;
        }
        else if (dump && stdlib::mem_cmp(words[w], "cursor=", CURSOR_PREFIX_LEN) == 0)
        {
            if (out.cursor_set || !stdlib::parse_ulong(words[w] + CURSOR_PREFIX_LEN, out.cursor)
                || out.cursor == 0)
            {
                con.printf("trace: cursor= takes one nonzero cursor id\n");
                return false;
            }
            out.cursor_set = true;
        }
        else if (stdlib::parse_ulong(words[w], value))
        {
            if (value == 0)
            {
                con.printf("trace: a window is 1 to %lu records\n", SHOW_MAX);
                return false;
            }
            out.count = (value < SHOW_MAX) ? value : SHOW_MAX;
            out.count_set = true;
        }
        else if (stdlib::str_chr(words[w], '=') != nullptr)
        {
            if (filter_words >= FIELD_FILTERS_MAX)
            {
                con.printf("trace: %lu field filters at most\n", FIELD_FILTERS_MAX);
                return false;
            }
            filters[filter_words++] = w;
            out.selection_set = true;
        }
        else
        {
            if (!name_mask(words[w], out.select.mask))
            {
                con.printf("trace: no event or group called %s\n", words[w]);
                return false;
            }
            out.selection_set = true;
        }
    }
    if (out.select.mask == 0)
        out.select.mask = ALL_EVENTS;
    for (ulong i = 0; i < filter_words; i++)
    {
        /* The word cut at its '=' in place: the name before, the value after */
        char* word = words[filters[i]];
        char* eq = word;
        while (*eq != '=')
            eq++;
        *eq = '\0';
        if (word[0] == '\0' || eq[1] == '\0')
        {
            con.printf("trace: a field filter is name=value\n");
            return false;
        }
        if (!field_filter(word, eq + 1, out.select, con))
            return false;
    }
    if (dump && out.cursor_set && (out.count_set || out.offset_set || out.selection_set))
    {
        con.printf("trace: cursor= already carries its window and filters; only len= and file= may go with it\n");
        return false;
    }
    if (dump && out.count_set && (out.offset_set || out.len_set || out.cursor_set || out.file[0] != '\0'))
    {
        con.printf("trace: a record count belongs to an unpaged dump, not offset=/len=/cursor=/file=\n");
        return false;
    }
    return true;
}

bool dump_stream(stdlib::Printer& con, const WindowArgs& args, stdlib::Printer& out, FilePrinter* file,
    ulong& saved_records, DumpPage& last_page)
{
    const bool external = args.offset_set || args.len_set || args.cursor_set;
    DumpCursor* cursor = nullptr;
    u64 expected = 0;
    ulong take = args.length;
    saved_records = 0;
    last_page = {};

    if (args.cursor_set)
    {
        cursor = &paged_dump;
        expected = args.cursor;
        stdlib::AutoLock lock(control());
        if (!valid_page_cursor(*cursor, true, expected, con))
            return false;
        if (paged_dump_busy)
        {
            con.printf("trace: dump cursor %lu is already being read\n", expected);
            return false;
        }
        if (args.len_set)
            cursor->page_len = args.length;
        take = cursor->page_len;
    }
    else
    {
        cursor = new_cursor(args.only, args.select, args.length, external, expected, con);
        if (cursor == nullptr)
            return false;
    }

    bool ok = true;
    if (!external)
    {
        do
        {
            ok = dump_page(*cursor, SHOW_MAX, true, true, false, false, 0, out, file, last_page, con);
            if (!ok)
                break;
            saved_records += last_page.records;
        } while (last_page.more);
    }
    else
    {
        if (args.offset_set)
        {
            ulong skipped;
            ok = skip_dump_records(*cursor, args.offset, true, expected, con, skipped);
        }
        if (ok)
        {
            ok = dump_page(*cursor, take, true, true, true, true, expected, out, file, last_page, con);
            if (ok)
                saved_records = last_page.records;
        }
        if (!ok && !args.cursor_set)
        {
            stdlib::AutoLock lock(control());
            if (paged_dump_active && paged_dump.id == expected)
                forget_paged_dump();
        }
    }

    if (!external)
        mm::free(cursor);
    return ok;
}

void dump_file(stdlib::Printer& con, const WindowArgs& args)
{
    FilePrinter file;
    if (!file.open(args.file))
    {
        Cmd::set_status(1);
        con.printf("trace: cannot create %s: an existing file is left alone\n", args.file);
        return;
    }

    ulong records;
    DumpPage last_page;
    const bool ok = dump_stream(con, args, file, &file, records, last_page);
    const bool finished = file.finish();
    if (!ok || !finished)
    {
        const bool external = args.offset_set || args.len_set || args.cursor_set;
        if (external && last_page.id != 0)
        {
            stdlib::AutoLock lock(control());
            if (paged_dump.id == last_page.id)
                forget_paged_dump();
        }
        const int removed = kernel_file_remove(args.file, stdlib::str_len(args.file));
        Cmd::set_status(1);
        con.printf("trace: cannot save the dump to %s; partial file %s%s\n", args.file,
            (removed == 0) ? "removed" : "could not be removed",
            external ? "; start another dump" : "");
        return;
    }
    con.printf("trace: saved %lu records (%lu bytes) to %s\n", records, file.bytes(), args.file);
    if (last_page.more)
        con.printf("trace: next page: trace dump cursor=%lu\n", last_page.id);
}

void dump_extended(stdlib::Printer& con, const WindowArgs& args)
{
    const bool paged = args.offset_set || args.len_set || args.cursor_set;
    if (!paged && args.file[0] == '\0')
    {
        dump(con, args.count, args.only, args.select);
        return;
    }
    if (args.file[0] != '\0')
    {
        dump_file(con, args);
        return;
    }
    ulong records;
    DumpPage last_page;
    if (!dump_stream(con, args, con, nullptr, records, last_page))
        Cmd::set_status(1);
}

/* `wakeup>N` and a unit -- ns, us, ms or s -- as `trace freeze` takes it. */
bool parse_wakeup_trigger(const char* word, u64& ns)
{
    const ulong PREFIX_LEN = 7;
    if (stdlib::mem_cmp(word, "wakeup>", PREFIX_LEN) != 0)
        return false;
    return parse_duration(word + PREFIX_LEN, ns);
}

void command(const char* args, stdlib::Printer& con)
{
    char words[WORDS_MAX][WORD_LEN] = {};
    char file_word[TRACE_PATH_MAX + 5];
    Left left = {};
    ulong n = split(args, words, left, file_word);
    const char* verb = (n == 0) ? "list" : words[0];

    /* on and off take the rest of the line by themselves (set), which says
       what of it does not fit; every other verb's words are these */
    const bool sets = stdlib::str_cmp(verb, "on") == 0 || stdlib::str_cmp(verb, "off") == 0;
    if (!sets && !whole(left, con))
    {
        Cmd::set_status(2);
        return;
    }

    /* The rest of the line after the verb, for set(). */
    const char* rest = args;
    {
        const char* end;
        const char* tok = stdlib::next_token(args, end);
        rest = (tok != nullptr) ? end : args;
    }

    if (stdlib::str_cmp(verb, "list") == 0)
    {
        list(con);
    }
    else if (stdlib::str_cmp(verb, "on") == 0 || stdlib::str_cmp(verb, "off") == 0)
    {
        bool unknown = false;
        long named = set_events(rest, stdlib::str_cmp(verb, "on") == 0, con, unknown);
        if (named > 0)
            con.printf("trace: %ld events %s\n", named, verb);
        if (unknown || named <= 0)
            Cmd::set_status(unknown ? 2 : 1);
    }
    else if (stdlib::str_cmp(verb, "show") == 0 || stdlib::str_cmp(verb, "dump") == 0
        || stdlib::str_cmp(verb, "latency") == 0)
    {
        /* Each takes control() to read the rings, and prints with it let go */
        const bool is_dump = stdlib::str_cmp(verb, "dump") == 0;
        WindowArgs window = {};
        if (!window_args(words, n, window, is_dump, file_word, con))
        {
            Cmd::set_status(2);
            return;
        }
        if (stdlib::str_cmp(verb, "show") == 0)
            show(con, window.count, window.only, window.select);
        else if (is_dump)
            dump_extended(con, window);
        else
            latency(con, window.count, window.only, window.select);
    }
    else if (stdlib::str_cmp(verb, "stat") == 0)
    {
        stdlib::AutoLock lock(control());
        stat(con);
    }
    else if (stdlib::str_cmp(verb, "clear") == 0)
    {
        stdlib::AutoLock lock(control());
        rings_epoch++;
        forget_paged_dump();
        for (ulong cpu = 0; cpu < MAX_CPUS; cpu++)
        {
            TraceRing* ring = __atomic_load_n(&rings[cpu], __ATOMIC_ACQUIRE);
            if (ring != nullptr)
                cleared_at[cpu] = ring->head();
        }
        con.printf("trace: cleared\n");
    }
    else if (stdlib::str_cmp(verb, "size") == 0)
    {
        ulong kib;
        if (n < 2 || !stdlib::parse_ulong(words[1], kib))
            kib = 0;
        if (set_ring_kib(kib, con))
            con.printf("trace: rings of %lu KiB a cpu\n", kib);
        else
            Cmd::set_status(1);
    }
    else if (stdlib::str_cmp(verb, "free") == 0)
    {
        free_rings();
        con.printf("trace: every event off, the rings freed\n");
    }
    else if (stdlib::str_cmp(verb, "freeze") == 0 || stdlib::str_cmp(verb, "thaw") == 0)
    {
        bool freeze = stdlib::str_cmp(verb, "freeze") == 0;
        u64 over = 0;
        if (freeze && n >= 2)
        {
            if (!parse_wakeup_trigger(words[1], over))
            {
                Cmd::set_status(2);
                con.printf("usage: trace freeze [wakeup>N<ns|us|ms|s>]\n");
                return;
            }

            stdlib::AutoLock lock(control());
            arm_trigger(over);
            char text[32];
            wait_text(text, sizeof(text), over);
            con.printf("trace: armed -- the rings freeze when a wakeup waits over %s\n", text);
            return;
        }

        /* A freeze keeps what a trigger fired on, for `trace stat`; a thaw
           forgets it */
        stdlib::AutoLock lock(control());
        if (freeze)
        {
            disarm_trigger(false);
            __atomic_store_n(&frozen, 1, __ATOMIC_RELEASE);
            con.printf("trace: frozen -- nothing more is recorded until `trace thaw`\n");
        }
        else
        {
            thaw();
            con.printf("trace: recording\n");
        }
    }
    else if (stdlib::str_cmp(verb, "test") == 0)
    {
        ulong count = 10;
        if (n >= 2 && (!stdlib::parse_ulong(words[1], count) || count == 0 || count > TraceRing::SLOTS_PER_CHUNK * 16))
        {
            Cmd::set_status(2);
            con.printf("usage: trace test [n]\n");
            return;
        }
        test_records(con, count);
    }
    else if (stdlib::str_cmp(verb, "bench") == 0)
    {
        const ulong CPU_PREFIX_LEN = 4;
        ulong cpu = BENCH_HERE;
        if (n >= 2)
        {
            if (n > 2 || stdlib::mem_cmp(words[1], "cpu=", CPU_PREFIX_LEN) != 0
                || !stdlib::parse_ulong(words[1] + CPU_PREFIX_LEN, cpu) || cpu >= MAX_CPUS
                || !CpuTable::get_instance().get_running_cpus().contains(cpu))
            {
                Cmd::set_status(2);
                con.printf("usage: trace bench [cpu=N], N a running cpu\n");
                return;
            }
        }
        stdlib::AutoLock lock(control());
        bench(con, cpu);
    }
    else
    {
        Cmd::set_status(2);
        con.printf("usage: trace [list] | on <event|group|all>... | off <...> | show [n] [cpu=N] [event|group|all...] "
            "[field=value...] | dump [n|offset=N] [len=N] [cursor=N] [file=/path] [...] | latency [...] | stat | clear | "
            "size <KiB> | free | freeze [wakeup>N<ns|us|ms|s>] | thaw | test [n] | bench [cpu=N]\n");
    }
}

/* ---- the scheduler's sites ---- */

namespace
{

/* A kernel site's record: its payload laid into a slot's words and written
   in line (record_in) -- what the builders below do, where a caller of
   emit() reaches record() with a call. */
template <typename T>
inline __attribute__((always_inline)) void put(Id id, const T& payload, u64 stamp = 0)
{
    u64 w[TraceRing::PAYLOAD_WORDS] = {};
    payload_words(payload, w);
    record_in((ulong)id, sizeof(T), w, stamp);
}

static_assert(COMM_BYTES <= TASK_NAME_LEN, "a record's name is the start of a task's");

/* A task's name into a payload's field: the first COMM_BYTES bytes of it,
   which are the name and zeroes past its end -- a task's name is zeroed
   whole before it is written (Task::Task, Task::set_name) -- so that no byte
   of a record is whatever memory held, and a copy of a size the compiler
   knows: two moves, where a str_len and two string instructions were. A
   name is written once, when the task is made, before anything can find
   the task; reading it takes no lock. */
inline __attribute__((always_inline)) void put_comm(char* to, Task* task)
{
    if (task == nullptr)
    {
        __builtin_memset(to, 0, COMM_BYTES);
        return;
    }
    __builtin_memcpy(to, task->get_name(), COMM_BYTES);
}

u32 task_pid(Task* task)
{
    return (task != nullptr) ? (u32)task->pid_ : NO_TASK_PID;
}

}

/* The most recent traced switch on each CPU. Both producers run on
   that CPU with interrupts masked. Keep the scheduler's timestamp as
   well, since sched_block can be enabled independently or mid-run. */
namespace
{
struct alignas(64) SwitchStamp
{
    ulong start_ns;
    u64 cycles;
    u32 pid;
};
constinit SwitchStamp switch_stamps[MAX_CPUS] = {};
}

void emit_sched_switch(Task* prev, Task* next, ulong cpu, u8 state, u8 reason, ulong switched_in_ns)
{
    SchedSwitch s = {};
    s.prev_pid = task_pid(prev);
    put_comm(s.prev_comm, prev);
    s.next_pid = task_pid(next);
    put_comm(s.next_comm, next);
    s.next_cpu = (u32)cpu;
    s.prev_state = state;
    s.reason = reason;
    const u64 stamp = hal::read_cycle_counter();
    if (cpu < MAX_CPUS)
        switch_stamps[cpu] = SwitchStamp{switched_in_ns, stamp, s.next_pid};
    put(Id::SchedSwitch, s, stamp);
}

void emit_sched_wakeup(Task* task, ulong cpu, bool deadline, Task* waker, ulong late_ns)
{
    SchedWakeup w = {};
    w.pid = task_pid(task);
    put_comm(w.comm, task);
    w.cpu = (u32)cpu;
    w.deadline = deadline ? 1 : 0;
    w.waker_pid = task_pid(waker);
    w.late_ns = (u32)stdlib::min(late_ns, (ulong)~0U);
    put(Id::SchedWakeup, w);
}

void emit_sched_block(Task* task, ulong cpu, ulong switched_in_ns)
{
    SchedBlock b = {};
    b.pid = task_pid(task);
    put_comm(b.comm, task);
    b.cpu = (u32)cpu;
    b.deadline = ((ulong)task->sleep_until_.get() != 0) ? 1 : 0;
    // Use the two records' own counter readings. A host scheduling
    // pause between two clock reads otherwise becomes a spurious delay.
    const u64 stamp = hal::read_cycle_counter();
    const auto start = cpu < MAX_CPUS ? switch_stamps[cpu] : SwitchStamp{};
    ulong ran_ns;
    if (start.pid == b.pid && start.start_ns == switched_in_ns && start.cycles && stamp >= start.cycles)
        ran_ns = cycle_counter_delta_to_ns(stamp - start.cycles);
    else
    {
        const ulong now = get_boot_time().get_value();
        ran_ns = now > switched_in_ns ? now - switched_in_ns : 0;
    }
    b.ran_ns = (u32)stdlib::min(ran_ns, (ulong)~0U);
    put(Id::SchedBlock, b, stamp);
}

void emit_sched_migrate(Task* task, ulong from, ulong to)
{
    SchedMigrate m = {};
    m.pid = task_pid(task);
    put_comm(m.comm, task);
    m.from = (u32)from;
    m.to = (u32)to;
    put(Id::SchedMigrate, m);
}

void emit_sched_new(Task* task, ulong cpu)
{
    SchedNew n = {};
    n.pid = task_pid(task);
    put_comm(n.comm, task);
    n.cpu = (u32)cpu;
    put(Id::SchedNew, n);
}

void emit_sched_exit(Task* task, ulong cpu)
{
    SchedExit e = {};
    e.pid = task_pid(task);
    put_comm(e.comm, task);
    e.cpu = (u32)cpu;
    put(Id::SchedExit, e);
}

void emit_sched_ipi(ulong cpu, ulong tasks)
{
    SchedIpi i = {};
    i.cpu = (u32)cpu;
    i.tasks = (u32)tasks;
    put(Id::SchedIpi, i);
}

void emit_sched_preempt_deferred(Task* task, ulong cpu, ulong count, bool idle)
{
    SchedPreemptDeferred d = {};
    d.pid = task_pid(task);
    put_comm(d.comm, task);
    d.cpu = (u32)cpu;
    d.count = (u32)count;
    d.idle = idle ? 1 : 0;
    put(Id::SchedPreemptDeferred, d);
}

void emit_idle(Id id, ulong cpu, Task* idle_task)
{
    Idle i = {};
    i.cpu = (u32)cpu;
    i.pid = task_pid(idle_task);
    put(id, i);
}

void emit_mm_zero(ulong cpu, ulong pages, ulong huge_pages, ulong ns, MmZeroEnd end)
{
    MmZero z = {};
    z.cpu = (u32)cpu;
    z.pages = (u32)stdlib::min(pages, (ulong)~0U);
    z.huge_pages = (u32)stdlib::min(huge_pages, (ulong)~0U);
    z.ns = (u32)stdlib::min(ns, (ulong)~0U);
    z.end = end;
    put(Id::MmZero, z);
}

void emit_sched_slice(ulong cpu, Task* task, ulong slice_ns, ulong runnable)
{
    SchedSlice s = {};
    s.cpu = (u32)cpu;
    s.pid = task_pid(task);
    s.slice_ns = (u32)stdlib::min(slice_ns, (ulong)~0U);
    s.runnable = (u32)runnable;
    put(Id::SchedSlice, s);
}

/* ---- the interrupts' sites ---- */

void Irq::begin(u32 vector, IrqKind kind)
{
    vector_ = vector;
    kind_ = (u8)kind;
    /* The task the interrupt landed on: the one whose stack it runs on, as a
       wakeup's waker is found from an interrupt -- and none before the
       scheduler is up, whose stacks are not yet tasks' */
    pid_ = task_pid(preempt_is_on() ? Task::try_get_current_task() : nullptr);

    if (tp::on(Id::IrqEntry))
    {
        IrqEntry e = {};
        e.vector = vector_;
        e.pid = pid_;
        e.kind = kind_;
        put(Id::IrqEntry, e);
    }

    /* After the entry's record, so that the time the exit says is the
       handler's own */
    if (tp::on(Id::IrqExit))
    {
        stamp_ = hal::read_cycle_counter_unordered();
        open_ = true;
    }
}

void Irq::finish()
{
    open_ = false;
    if (!tp::on(Id::IrqExit))
        return;

    IrqExit x = {};
    x.vector = vector_;
    x.pid = pid_;
    /* The entry's stamp's low half: the record's write reads the counter,
       and the distance is taken from its own stamp (field_value) */
    x.ns = (u32)stamp_;
    x.late_ns = late_ns_;
    x.kind = kind_;
    put(Id::IrqExit, x);
}

/* ---- the soft IRQs' sites ---- */

void emit_softirq_raise(ulong type, SoftirqHow how)
{
    SoftirqRaise r = {};
    r.type = (u8)type;
    r.how = how;
    put(Id::SoftirqRaise, r);
}

void emit_softirq_entry(ulong type, ulong wait_ns)
{
    SoftirqEntry e = {};
    e.type = (u8)type;
    e.wait_ns = (u32)stdlib::min(wait_ns, (ulong)~0U);
    put(Id::SoftirqEntry, e);
}

void emit_softirq_exit(ulong type, ulong ns, bool again)
{
    SoftirqExit x = {};
    x.type = (u8)type;
    x.ns = (u32)stdlib::min(ns, (ulong)~0U);
    x.again = again ? 1 : 0;
    put(Id::SoftirqExit, x);
}

/* A wakeup's wait, from the scheduler (TaskQueue::note_run), which has it in
   its hand: the rings are frozen, once, if it is over the trigger's. The
   first CPU to claim writes the record the others see; a second wakeup over
   the threshold at the same moment finds it claimed and does nothing. */
void note_wakeup(ulong waited_ns, ulong now_ns, Task* task, ulong cpu)
{
    u64 threshold = __atomic_load_n(&wakeup_trigger_ns, __ATOMIC_RELAXED);
    if (threshold == 0 || waited_ns < threshold)
        return;

    if (__atomic_exchange_n(&trigger.claim, 1, __ATOMIC_ACQ_REL) != 0)
        return;

    /* The record, a seqlock's write: odd while it goes in, even after */
    u32 seq = __atomic_load_n(&trigger.seq, __ATOMIC_RELAXED);
    __atomic_store_n(&trigger.seq, seq + 1, __ATOMIC_RELAXED);
    hal::smp_wmb();
    __atomic_store_n(&trigger.waited_ns, waited_ns, __ATOMIC_RELAXED);
    __atomic_store_n(&trigger.at_ns, now_ns, __ATOMIC_RELAXED);
    __atomic_store_n(&trigger.pid_cpu, ((u64)task_pid(task) << 32) | (u64)(u32)cpu, __ATOMIC_RELAXED);
    {
        u64 words[2] = {};
        put_comm(reinterpret_cast<char*>(words), task);
        __atomic_store_n(&trigger.comm[0], words[0], __ATOMIC_RELAXED);
        __atomic_store_n(&trigger.comm[1], words[1], __ATOMIC_RELAXED);
    }
    hal::smp_wmb();
    __atomic_store_n(&trigger.seq, seq + 2, __ATOMIC_RELEASE);

    /* Fired is done: the rings are frozen, and no wakeup has anything more
       to trigger. After the record, so that whoever finds the rings frozen
       can read what froze them. */
    __atomic_store_n(&frozen, 1, __ATOMIC_RELEASE);
    __atomic_store_n(&wakeup_trigger_ns, 0, __ATOMIC_RELEASE);
}

}
}
