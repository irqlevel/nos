#pragma once

#include <lib/stdlib.h>
#include <lib/printer.h>
#include <kernel/trace_ring.h>

#include "forward.h"

namespace kernel
{
namespace tp
{

/* Tracepoints: events a subsystem records at the moment they happen, each
   turned on and off while the kernel runs (`trace on sched_switch`), into a
   ring of the recording CPU's own (kernel/trace_ring.h) -- no lock, no
   allocation, interrupts off for the few dozen stores of one record -- and
   read out of every CPU's ring, merged by time, without stopping anything
   (`trace show`). docs/tracing.md is the long form.

   An event is a number (Id), a payload struct of at most
   TraceRing::PAYLOAD_BYTES, and a description in tracepoint.cpp's table --
   its name, group, help line and fields -- from which a record is printed.
   A tracepoint site is

       if (unlikely(tp::on(tp::Id::SchedSwitch)))
           tp_sched::sched_switch(...);

   so that one that is off costs a byte's load from a line every CPU only
   reads, and a branch not taken: its arguments are computed only inside. */

/* Every event, by number: its index into the descriptions and the flags.
   Appended to, never reordered -- a saved trace names events by number. */
enum class Id : u16
{
    /* The self-test's, and `trace test`'s and `trace bench`'s. */
    Test,

    /* The scheduler's (group "sched"): a decision and everything it does --
       who left a CPU, who took it, who was woken by whom. */
    SchedSwitch,
    SchedWakeup,
    SchedBlock,
    SchedMigrate,
    SchedNew,
    SchedExit,
    SchedIpi,
    SchedPreemptDeferred,
    /* Group "idle": a CPU about to halt, and back from it. */
    IdleEnter,
    IdleExit,
    /* Group "debug": what the scheduler is expensive enough to be worth a
       record of its own -- the slice armed on the timer. */
    SchedSlice,

    /* The hypervisor's (group "hv"), recorded by the hv module's Rust: a
       guest CPU's exits, what goes in at its entries, its halts and what
       woke it, its timer's interrupts, and the rings between its CPUs. */
    HvExit,
    HvInject,
    HvHalt,
    HvWake,
    HvTimer,
    HvRing,

    /* A guest's disk, a request at a time: group "blk", the guest's virtio
       disk taking it and giving it back (the hv module's device); group
       "disk", what serves it -- the disk's task, the image the disk is, and
       the block layer's asynchronous queue the image's commands go to the
       device through; group "fs", the ext4 journal's commits. */
    BlkSubmit,
    BlkComplete,
    DiskStart,
    DiskDone,
    ImageSync,
    ImageNote,
    BioSubmit,
    BioDone,
    Ext4Commit,

    /* TCP's (group "tcp"), recorded by the net layer's Rust: every segment a
       connection sends -- a pure acknowledgement apart -- and why; every pure
       acknowledgement, with the window it offers; every segment a connection
       takes in, and what was made of it; what its sender made of a loss; its
       round trips; and its program's waits, for room and for data. */
    TcpSend,
    TcpAck,
    TcpRecv,
    TcpLoss,
    TcpRtt,
    TcpWait,

    /* The memory's (group "mm"): the zeroing of free pages, a batch of a
       zeroing task's at a time (mm/page_zeroer.cpp). */
    MmZero,

    /* The hardware interrupts' (group "irq"): one taken where a CPU's
       dispatch takes it, and its handler done -- before the reschedule it
       may end in -- with how long it took, the task it took the time from,
       and for the local timer how late it came. */
    IrqEntry,
    IrqExit,
    /* The deferred work's (group "softirq"): a soft IRQ raised, and its
       handler's run on its CPU's softirq task -- how long the work waited
       for the task, and how long the handler ran. */
    SoftirqRaise,
    SoftirqEntry,
    SoftirqExit,

    /* NBS's (group "nbs"), recorded by its modules' Rust: a volume's
       request from its session's client to a chunk server -- sent, answered,
       or bounced by the channel -- and the chunk server's side of it, taken
       and answered. The client's and the server's records name a request by
       its session's id, and ipcnet's records of its message by the same
       number, its reference. */
    NbsReq,
    NbsAns,
    NbsBounce,
    NbsCsReq,
    NbsCsDone,
    /* Raft's (group "raft"), recorded by raftmember for the cluster's
       registry, NBS's metadata service and vnet's state alike: a member's
       role, term or leader changed; a message sent and one taken in; its
       commit and its apply moving on. */
    RaftRole,
    RaftSend,
    RaftRecv,
    RaftCommit,
    /* The channel between hosts (group "ipcnet"): a peer's session up or
       lost, a message queued for a peer, and one bounced back to its
       sender. */
    IpcnetLink,
    IpcnetQueue,
    IpcnetBounce,

    /* The guests' firewalls' (group "fw"), recorded by the hv module's
       switch: each packet to or from a VM its firewall kept out -- which
       way, what kept it out, and what it was. */
    FwDeny,

    /* vnet's tunnel between hosts (group "tunnel"), recorded by the hv
       module's tunnel: a datagram of its not taken, or a packet not sent
       into it, and why; and its keys with another host -- given, taken,
       dropped, asked for -- a host gone silent, a way narrower than the
       networks' MTU. */
    TunnelDrop,
    TunnelKey,

    /* A VM moved between hosts' hv (group "migrate", plans/vm-migration.md):
       the old host's rounds of its memory, each side's takes of its first
       volume in the handover and each side's end of a move, the messages the
       new host takes, and -- in the run loop -- the waits for every CPU of a
       guest to drop what its TLB kept of a table the dirty log narrowed. */
    MigRound,
    MigTake,
    MigEnd,
    MigRecv,
    MigSync,
    /* A chunk server's storage stage or a turn's wait (group "nbs"). */
    NbsCsStep,
    NbsTurn,
    /* An active TCP open's stages and a listener's (group "tcp"), appended
       after the events above so every existing number stays as it was. */
    TcpOpen,
    TcpListen,

    /* A packet's way between a guest and another host (group "vnetio"). */
    VnetIo,
    SimdOwner,

    Count
};

const ulong COUNT = (ulong)Id::Count;

/* Whether each event is recorded: a byte each, written by `trace on` and
   `trace off` (task context, any CPU), read at every tracepoint. A stale
   read costs at most a record kept or lost as the flag moves. */
extern u8 enabled[COUNT];

static inline __attribute__((always_inline)) bool on(Id id)
{
    return __atomic_load_n(&enabled[(ulong)id], __ATOMIC_RELAXED) != 0;
}

/* Where a record's payload size sits in record()'s first argument: above
   the event's number. */
const ulong RECORD_SIZE_SHIFT = 16;
const ulong RECORD_ID_MASK = (1UL << RECORD_SIZE_SHIFT) - 1;

/* The record of an event, its payload in a slot's words: `id_size` the
   event's number in its low 16 bits and its payload's size above them --
   exactly its description's size (BUG_ON otherwise: a site that disagrees
   with its own event is a bug) -- and `w0`..`w4` the payload, the bytes past
   its size zero. Into this CPU's ring, with the cycle counter; nothing when
   there is no ring, or recording is frozen. Any context: interrupts are
   turned off for the write. Out of line, called only when on(). Six words,
   every one in a register on both architectures, so that a payload goes
   from the site that built it into the slot with no copy in memory
   between: what Rust's sites reach it by too (kernel_tp_record). */
void record(ulong id_size, u64 w0, u64 w1, u64 w2, u64 w3, u64 w4);

static_assert(TraceRing::PAYLOAD_WORDS == 5, "record() takes a slot's payload words, five");

/* A payload laid into a slot's words, `w` zero past it: a struct of its
   event's description's layout with no padding -- every byte of it a
   field's, so that no byte of the stack is copied out -- by a copy of a size
   the compiler knows, which it makes a few moves. */
template <typename T>
inline __attribute__((always_inline)) void payload_words(const T& payload, u64 (&w)[TraceRing::PAYLOAD_WORDS])
{
    static_assert(sizeof(T) <= TraceRing::PAYLOAD_BYTES, "a payload fits a slot");
    static_assert(__has_unique_object_representations(T), "a payload has no padding");
    __builtin_memcpy(w, &payload, sizeof(T));
}

/* The record of event `id`, its payload `payload` (payload_words). */
template <typename T>
inline __attribute__((always_inline)) void emit(Id id, const T& payload)
{
    u64 w[TraceRing::PAYLOAD_WORDS] = {};
    payload_words(payload, w);
    record((ulong)id | (sizeof(T) << RECORD_SIZE_SHIFT), w[0], w[1], w[2], w[3], w[4]);
}

/* How a field is printed. */
enum class Kind : u8
{
    Unsigned,
    Signed,
    Hex,
    /* Nanoseconds, printed as microseconds. */
    Ns,
    /* The low 32 bits of the cycle counter at a moment before the record
       (0: none), read back as the nanoseconds from it to the record's own
       stamp (field_value) -- a time the site needs no counter's read for,
       the record's write reading it anyway -- and printed as Ns is. Right
       for any distance under 2^32 cycles, a second at least. */
    Since,
    Cpu,
    Pid,
    /* An index into the field's names. */
    Enum,
    /* A task's name: the field's bytes, up to the first zero, printed as a
       string -- what a task is called, not what it points at. */
    Comm,
    /* An IPv4 address, the first octet in its most significant byte as
       the network layer holds one: printed a.b.c.d. */
    Ipv4,
};

struct Field
{
    const char* name;
    u8 offset;
    u8 size;
    Kind kind;
    /* Kind::Enum: what the values from 0 up are called. */
    const char* const* names;
    u8 name_count;
};

struct Event
{
    const char* name;
    const char* group;
    const char* help;
    u8 size;
    u8 field_count;
    const Field* fields;
};

/* The description of event `id`. */
const Event& event(Id id);

/* `trace on` and `trace off`, for every event `what` names -- an event's
   name, a group's, or `all`: how many it named, or -1 when it named none
   or the rings could not be made. Task context. */
long set(const char* what, bool turn_on, stdlib::Printer& con);

/* The events `tracepoints=` named at boot, turned on: once every CPU is up,
   so that each has its ring. */
void boot_on(const char* list);

/* The shell's `trace` command. */
void command(const char* args, stdlib::Printer& con);

/* The size of the rings made from now on, in KiB -- 64 times a power of two
   -- and the rings there are made again at it, what they held with them:
   false, and nothing changed, for a size not taken or no memory. Task
   context. */
bool set_ring_kib(ulong kib, stdlib::Printer& con);

/* The size rings are made at, in KiB. */
ulong ring_size_kib();

/* Every event off and every ring freed, once no CPU can be writing into
   one (CpuTable::synchronize). Task context. */
void free_rings();

/* The records of event `id` cpu's ring holds, oldest first, the newest
   `max` of them at most: how many went into `out`. The self-test's. */
ulong read_cpu(ulong cpu, Id id, TraceRing::Record* out, ulong max);

/* The self-test's: the payload `trace test` records. */
struct Test
{
    u64 seq;
    u64 value;
};

/* A task's name in a payload: what fits, no terminator needed -- the field's
   own size is where a reader stops, so a name longer than it is cut, never
   read past. */
const ulong COMM_BYTES = 12;

/* waker_pid of a wakeup nobody made -- a deadline's, from the sleep list */
const u32 NO_TASK_PID = 0xFFFFFFFF;

/* ---- the scheduler's payloads (the sites are sched.cpp, task.cpp, cpu.cpp:
   where each event is emitted, and why there, is in docs/tracing.md) ---- */

/* The states `prev_state` names: what a task left its CPU to be. */
enum class SwitchState : u8
{
    Runnable = 0, /* displaced while it could still run */
    Blocked = 1,  /* waiting on someone else's wakeup */
    Sleeping = 2, /* asleep until a deadline */
    Exited = 3,
};

struct SchedSwitch
{
    u32 prev_pid;
    char prev_comm[COMM_BYTES];
    u32 next_pid;
    char next_comm[COMM_BYTES];
    u32 next_cpu;
    u8 prev_state;
    u8 reason;
    /* Zero: a payload has no padding the compiler put in (payload_words) */
    u8 pad[2];
};

struct SchedWakeup
{
    u32 pid;
    char comm[COMM_BYTES];
    /* The CPU whose queue it went back to */
    u32 cpu;
    /* 1: its deadline came; 0: someone's unblock() */
    u8 deadline;
    u8 pad[3];
    /* The task that woke it, when woken from one of a task's stacks --
       from an interrupt's context it is the task the interrupt landed on */
    u32 waker_pid;
    /* A deadline's: how long past the deadline the sleep list was walked
       -- a timer late, a CPU with interrupts off. Its wait is counted from
       the deadline, as `sched` and the wakeup trigger count it; 0 for an
       unblock() */
    u32 late_ns;
};

struct SchedBlock
{
    u32 pid;
    char comm[COMM_BYTES];
    u32 cpu;
    /* 1: asleep until a deadline; 0: waiting on someone else's wakeup */
    u8 deadline;
    u8 pad[3];
    /* How long it was on the CPU this time */
    u32 ran_ns;
};

struct SchedMigrate
{
    u32 pid;
    char comm[COMM_BYTES];
    u32 from;
    u32 to;
};

struct SchedNew
{
    u32 pid;
    char comm[COMM_BYTES];
    u32 cpu;
};

struct SchedExit
{
    u32 pid;
    char comm[COMM_BYTES];
    u32 cpu;
};

struct SchedIpi
{
    u32 cpu;
    /* What queued work the interrupt found, a wakeup's reschedule or a TLB
       shootdown among it */
    u32 tasks;
};

struct SchedPreemptDeferred
{
    u32 pid;
    char comm[COMM_BYTES];
    u32 cpu;
    /* Its preempt_disable_counter_ as the reschedule found it */
    u32 count;
    u8 idle;
    u8 pad[3];
};

/* idle_enter and idle_exit: the CPU, and its idle task. */
struct Idle
{
    u32 cpu;
    u32 pid;
};

struct SimdOwner { u32 cpu, from, to; };

struct SchedSlice
{
    u32 cpu;
    u32 pid;
    /* How long from now the current one's slice ends */
    u32 slice_ns;
    /* The tasks the queue had that could run */
    u32 runnable;
};

/* ---- the hypervisor's payloads ----
   Recorded by the hv module's Rust (src/crates/hypervisor/hv: vm.rs, run.rs, smp.rs),
   which declares each in base/kcore/src/trace/events.rs: every boot holds those
   to the descriptions in tracepoint.cpp, a field's name, offset and size and
   an enumeration's names value by value, so the two are one layout. These
   are here for the descriptions' offsets; nothing in C++ fills one. A guest
   CPU is said by its number in its guest and its task's pid, which tells
   one VM's from another's. `pad` keeps each free of padding, which Rust's
   side has to be. */

struct HvExit
{
    u64 detail;
    u64 rip;
    u32 pid;
    u32 guest_ns;
    u32 out_ns;
    u32 since_ns;
    u32 info;
    u16 vcpu;
    u8 reason;
    u8 pad;
};

struct HvInject
{
    u32 pid;
    u16 vcpu;
    u8 vector;
    u8 kind;
};

struct HvHalt
{
    u32 pid;
    u32 wait_ns;
    u32 poll_ns;
    u16 vcpu;
    u8 until;
    u8 pad;
};

struct HvWake
{
    u32 pid;
    u32 halted_ns;
    u32 late_ns;
    u16 vcpu;
    u8 how;
    u8 pad;
};

struct HvTimer
{
    u32 pid;
    u32 late_ns;
    u16 vcpu;
    u8 how;
    u8 pad;
};

struct HvRing
{
    u32 pid;
    u16 vcpu;
    u8 how;
    u8 pad;
};

/* ---- a guest disk's payloads ----
   Recorded by Rust as the hypervisor's are: the hv module's device and
   disk task (src/crates/hypervisor/hv/src/devices/blk.rs, src/crates/modules/hypervisor/hv/src/
   disk.rs), the image (src/crates/layers/fs/src/image.rs), the block layer's
   queue (src/crates/layers/block/src/queue.rs) and ext4's journal
   (src/crates/layers/fs/src/ext4/journal.rs). A request is said by its disk --
   its number among its guest's, vda 0 -- and its slot, the buffer it has
   while it is out; a command to the device by its queue's entry and its
   buffer. */

struct BlkSubmit
{
    u64 offset;
    u32 len;
    u32 pid;
    u16 slot;
    u8 disk;
    u8 op;
    u8 pad[4];
};

struct BlkComplete
{
    u64 offset;
    u32 len;
    u32 pid;
    u16 slot;
    u8 disk;
    u8 op;
    u8 ok;
    u8 pad[3];
};

struct DiskStart
{
    u64 offset;
    u32 len;
    u32 pid;
    u16 slot;
    u8 disk;
    u8 op;
    u8 pad[4];
};

struct DiskDone
{
    u32 pid;
    u16 slot;
    u8 disk;
    u8 op;
    u8 how;
    u8 ok;
    u8 pad[2];
};

struct ImageSync
{
    u64 offset;
    u32 ns;
    u32 len;
    u32 pid;
    u8 write;
    u8 ok;
    u8 pad[2];
};

struct ImageNote
{
    u64 from;
    u32 ns;
    u32 blocks;
    u32 pid;
    u8 ok;
    u8 pad[3];
};

struct BioSubmit
{
    u64 sector;
    u32 count;
    u32 pid;
    u16 entry;
    u16 buffer;
    u16 in_flight;
    u8 write;
    u8 pad;
};

struct BioDone
{
    u16 entry;
    u16 buffer;
    u8 ok;
    u8 refused;
    u8 pad[2];
};

struct Ext4Commit
{
    u32 seq;
    u32 blocks;
    u32 ns;
    u32 checkpoint_ns;
    u32 pid;
    u8 ok;
    u8 why;
    u16 txns;
};

/* TCP's: a connection is said by its slot and its two ports */
struct TcpSend
{
    u32 seq;
    u32 ack;
    u32 cwnd;
    u32 pipe;
    u32 pid;
    u16 lport;
    u16 rport;
    u16 len;
    u16 wnd;
    u8 slot;
    u8 flags;
    u8 why;
    u8 recovery;
};

struct TcpAck
{
    u32 ack;
    u32 edge;
    u32 free;
    u16 lport;
    u16 rport;
    u16 wnd;
    u8 slot;
    u8 blocks;
    u8 dsack;
    u8 ooo;
    u8 pad[2];
};

struct TcpRecv
{
    u32 seq;
    u32 ack;
    u32 rcv_nxt;
    u32 free;
    u32 owed;
    u16 lport;
    u16 rport;
    u16 len;
    u16 wnd;
    u8 slot;
    u8 flags;
    u8 verdict;
    u8 sacks;
};

struct TcpLoss
{
    u32 cwnd;
    u32 ssthresh;
    u32 pipe;
    u32 sacked;
    u32 lost;
    u32 una;
    u32 nxt;
    u16 lport;
    u16 rport;
    u8 slot;
    u8 what;
    u8 pad[2];
};

struct TcpRtt
{
    u32 sample_us;
    u32 srtt_us;
    u32 rttvar_us;
    u32 rto_ms;
    u32 min_rtt_us;
    u16 lport;
    u16 rport;
    u8 slot;
    u8 pad[3];
};

struct TcpWait
{
    u32 ns;
    u32 pid;
    u16 lport;
    u16 rport;
    u8 slot;
    u8 what;
    u8 pad[2];
};

struct TcpOpen
{
    u32 ip;
    u16 lport;
    u16 rport;
    u8 slot;
    u8 what;
    u8 state;
    u8 pad[1];
};

struct TcpListen
{
    u16 port;
    u8 slot;
    u8 what;
    u8 backlog;
    u8 pad[3];
};

/* fw_deny: a packet to or from a VM its firewall kept out (the hv module's
   switch): the other end's address and the two ports where the packet has
   them, the switch's port the VM is on and its firewall's place there,
   which way it went (FW_DIR), what kept it out (FW_WHY) -- for a rule, its
   number from 1 -- and the IP protocol. */
struct FwDeny
{
    u32 peer;
    u16 lport;
    u16 rport;
    u8 port;
    u8 place;
    u8 dir;
    u8 why;
    u8 rule;
    u8 proto;
    u8 pad[2];
};

/* tunnel_drop: a datagram of vnet's tunnel not taken, or a packet not sent
   into it (the hv module's tunnel): the other host's underlay address and
   port -- as the table has them, or as the datagram came where no host's
   key opens it -- the network it was of, its key's number and its counter's
   low word -- 0 for what it had not -- what it carried (TUNNEL_KIND) and
   why (TUNNEL_WHY). */
struct TunnelDrop
{
    u32 peer;
    u32 network;
    u32 key;
    u32 counter;
    u16 peer_port;
    u8 kind;
    u8 why;
};

/* tunnel_key: the tunnel's keys with another host (TUNNEL_KEY): its
   underlay address and port, and the key's number where one is meant (0
   else). */
struct TunnelKey
{
    u32 peer;
    u32 number;
    u16 peer_port;
    u8 what;
    u8 pad;
};

/* mig_round: a round of a migration's pages sent by the old host -- the
   first every page, each after it the pages its guest wrote meanwhile, the
   last (`last`) with the guest paused: the migration (`id`), the round, its
   pages and how many of them zeros, how long it took to send (`ms`), the
   pages marked written by its end (what the next round will be), and how
   slowed the guest was, percent. */
struct MigRound
{
    u64 id;
    u32 round;
    u32 pages;
    u32 zeros;
    u32 ms;
    u32 marked;
    u8 throttle;
    u8 last;
    u8 pad[2];
};

/* mig_take: a side's take of a volume in a migration's handover (MIG_SIDE)
   -- the new host's commit, the old one's taking back -- from the writer of
   `generation`: the disk's index, how long NBS took to answer, and what it
   came to (MIG_TOOK). */
struct MigTake
{
    u64 id;
    u64 generation;
    u32 ms;
    u8 side;
    u8 took;
    u8 disk;
    u8 pad;
};

/* mig_end: a side's end of a migration (MIG_SIDE, MIG_HOW): how long the
   guest was paused for it, the rounds, and the MiB of memory sent or
   taken. */
struct MigEnd
{
    u64 id;
    u32 paused_ms;
    u32 rounds;
    u32 mib;
    u8 side;
    u8 how;
    u8 pad[2];
};

/* mig_recv: a message of a migration taken by the new host (MIG_KIND):
   its sequence number's low word, its bytes and how long it took to
   handle -- written into the guest's memory or its folder, answered. */
struct MigRecv
{
    u64 id;
    u32 seq;
    u32 bytes;
    u32 ns;
    u8 kind;
    u8 pad[3];
};

/* mig_sync: every CPU of a guest made to drop what its TLB kept of its
   nested table, narrowed by a migration's dirty log (MIG_SYNC): the
   table's new identity, how long the narrowing took and the wait for the
   CPUs after it, the pages narrowed, the guest's CPUs. */
struct MigSync
{
    u64 table;
    u32 narrow_ns;
    u32 wait_ns;
    u32 pages;
    u16 cpus;
    u8 what;
    u8 pad;
};

/* mm_zero: a zeroing task's batch -- the free pages it zeroed, 4 KiB ones
   and pages of the huge pool, how long it took, and what ended it
   (MmZeroEnd) */
struct MmZero
{
    u32 cpu;
    u32 pages;
    u32 huge_pages;
    u32 ns;
    u8 end;
    u8 pad[3];
};

enum MmZeroEnd : u8
{
    /* As many as a batch has */
    MmZeroFull,
    /* Nothing left to zero */
    MmZeroNone,
    /* Another task wanted the CPU */
    MmZeroBusy,
    /* The task told to stop */
    MmZeroStop,
};

/* ---- the hardware interrupts' payloads (the sites are where each
   architecture's dispatch takes an interrupt: docs/tracing.md) ---- */

/* What an interrupt was, by where the CPU's dispatch took it: irq_entry's
   and irq_exit's `kind`. Appended to, never reordered. */
enum class IrqKind : u8
{
    /* This CPU's local timer: its tick, or a sleeper's deadline it was
       armed for */
    Timer = 0,
    /* An interprocessor interrupt: a wakeup's reschedule, queued work, a TLB
       shootdown -- or a soft IRQ's kick to its own CPU */
    Ipi = 1,
    /* A device's message-signalled interrupt: MSI-X on x86, an LPI on arm64 */
    Msi = 2,
    /* A device's line: a driver's INTx on x86, a GIC SPI on arm64 */
    Line = 3,
    /* x86: a line the handlers of several drivers share */
    Shared = 4,
    /* x86: the PIT's and the HPET's, the boot CPU's timekeeping */
    Pit = 5,
    Hpet = 6,
    /* x86: the 8042 keyboard's and the serial port's */
    Kbd = 7,
    Serial = 8,
    /* x86: a posted interrupt's notification that found its vCPU out of its
       guest */
    Posted = 9,
    /* A vector, or an INTID, no handler has */
    Stray = 10,
    /* The interrupt controller's own "nothing to take" */
    Spurious = 11,
};

struct IrqEntry
{
    /* The vector on x86, the INTID on arm64 */
    u32 vector;
    /* The task it landed on, whose time it takes: its CPU's idle task when
       the CPU had nothing to run */
    u32 pid;
    u8 kind;
    u8 pad[3];
};

struct IrqExit
{
    u32 vector;
    u32 pid;
    /* The cycle counter's low half at the entry (0: not timed), read back
       as the nanoseconds from it to this record (Kind::Since): the handler's
       time, which the site reads no counter for */
    u32 ns;
    /* The local timer's: how far past the deadline it was armed for the
       interrupt was taken -- interrupts off, a CPU waking from a deep idle;
       0 for any other kind, whose raise is a device's and unseen */
    u32 late_ns;
    u8 kind;
    u8 pad[3];
};

/* One interrupt's two records: irq_entry as the dispatch takes it, and
   irq_exit once its handler is done, the time between in the exit. A site
   is, where a CPU's dispatch takes an interrupt -- once an interrupt:

       tp::Irq irq;
       if (unlikely(tp::Irq::on()))
           irq.begin(vector, tp::IrqKind::Msi);

   and the exit is written as `irq` goes out of scope, or before then by
   end(): a handler that ends in a reschedule ends its record first --
   preempt() may switch to another task and come back to this one only
   later, and what the reschedule does is the scheduler's events'. Off, the
   site is two bytes' loads and a branch, and its end a byte of its own
   stack's load and a branch. Begun with irq_exit on, the exit is written
   if the event is on still at the end; one turned on halfway writes nothing
   for this interrupt, having no time for it. */
class Irq
{
public:
    Irq()
        : stamp_(0)
        , vector_(0)
        , pid_(0)
        , late_ns_(0)
        , kind_(0)
        , open_(false)
    {
    }

    ~Irq()
    {
        end();
    }

    Irq(const Irq& other) = delete;
    Irq(Irq&& other) = delete;
    Irq& operator=(const Irq& other) = delete;
    Irq& operator=(Irq&& other) = delete;

    /* Whether either event is on: what a site asks before it computes its
       interrupt's vector. Both flags' bytes read and or'ed, not one asked
       after the other: two loads of one line and a branch, where `||` is a
       branch each. */
    static inline __attribute__((always_inline)) bool on()
    {
        return (__atomic_load_n(&enabled[(ulong)Id::IrqEntry], __ATOMIC_RELAXED)
            | __atomic_load_n(&enabled[(ulong)Id::IrqExit], __ATOMIC_RELAXED)) != 0;
    }

    /* The interrupt taken: irq_entry recorded, if it is on, and if irq_exit
       is, what that needs kept -- the cycle counter, read after the entry's
       record so that the exit's time is the handler's, and the task the
       interrupt landed on. Once a scope; out of line. */
    void begin(u32 vector, IrqKind kind);

    /* Whether its irq_exit is to be written: what a site asks before it
       computes what only the exit records (late). */
    bool timed() const
    {
        return open_;
    }

    /* The local timer's lateness, for the exit's record */
    void late(ulong ns)
    {
        late_ns_ = (u32)stdlib::min(ns, (ulong)~0U);
    }

    /* The handler done: irq_exit recorded, once, if it was begun timed and
       the event is on still. */
    inline __attribute__((always_inline)) void end()
    {
        if (unlikely(open_))
            finish();
    }

private:
    void finish();

    u64 stamp_;
    u32 vector_;
    u32 pid_;
    u32 late_ns_;
    u8 kind_;
    bool open_;
};

/* ---- the soft IRQs' payloads (the sites are kernel/softirq.cpp's) ---- */

/* What a raise did (softirq_raise's `how`) */
enum SoftirqHow : u8
{
    /* Already pending: the run it is owed takes this too */
    SoftirqPending,
    /* Its CPU's softirq task is the task running, and finds it at its loop's
       next look: nothing sent */
    SoftirqRunning,
    /* The task woken, and its CPU sent the interrupt that switches to it */
    SoftirqKicked,
    /* No softirq task to run it -- before they are made, or once they are
       stopped: left pending */
    SoftirqNone,
};

struct SoftirqRaise
{
    u8 type;
    u8 how;
    u8 pad[2];
};

struct SoftirqEntry
{
    /* From the raise that made it pending -- the first of those this run
       takes -- to the run: the work's wait for its task. 0 when not timed:
       raised while the event was off */
    u32 wait_ns;
    u8 type;
    u8 pad[3];
};

struct SoftirqExit
{
    /* The handler's run, from its entry: the time the task was switched out
       of mid-run as well, which the scheduler's events show */
    u32 ns;
    u8 type;
    /* Raised again while it ran -- by an interrupt, or by the handler on its
       budget: the loop runs it again */
    u8 again;
    u8 pad[2];
};

/* nbs_req: a request a volume's client sent a chunk server -- its session's
   id, the volume, the chunk and where in it, how many bytes (a write's data,
   a read's asked), the cs it went to, and what it asks (NbsOp, nbswire's
   `Op`) */
struct NbsReq
{
    u64 id;
    u32 volume;
    u32 chunk;
    u32 offset;
    u32 len;
    u32 pid;
    u16 cs;
    u8 op;
    u8 pad[1];
};

/* nbs_ans: a chunk server's answer to it, at the client -- the host it came
   from, its bytes, and what it says (NbsStatus: ok, or why refused) */
struct NbsAns
{
    u64 id;
    u32 bytes;
    u32 pid;
    u16 from;
    u8 status;
    u8 pad[5];
};

/* nbs_bounce: a request that never reached its chunk server, back at the
   client: refused at the send, or bounced by the channel (BounceWhy) */
struct NbsBounce
{
    u64 id;
    u32 pid;
    u8 why;
    u8 pad[3];
};

/* nbs_cs_req: a request a chunk server took, from the host it came from, as
   nbs_req says one */
struct NbsCsReq
{
    u64 id;
    u32 volume;
    u32 chunk;
    u32 offset;
    u32 len;
    u32 pid;
    u16 from;
    u8 op;
    u8 pad[1];
};

/* nbs_cs_done: the chunk server's answer to it, and how long it took from
   the request's taking */
struct NbsCsDone
{
    u64 id;
    u32 ns;
    u32 pid;
    u16 from;
    u8 op;
    u8 status;
    u8 pad[4];
};

/* nbs_cs_step: a storage operation's stage and how long it took */
struct NbsCsStep
{
    u32 volume;
    u32 chunk;
    u32 offset;
    u32 len;
    u32 ns;
    u32 pid;
    u8 stage;
    u8 pad[3];
};

/* nbs_turn: a turn ticket's wait, acquisition and release */
struct NbsTurn
{
    u64 id;
    u32 key;
    u32 ns;
    u32 pid;
    u8 alone;
    u8 stage;
    u8 pad[2];
};

/* raft_role: a member's role, term or leader changed -- which raft it is
   (RaftOf: the cluster's registry, NBS's metadata) */
struct RaftRole
{
    u64 term;
    u64 leader;
    u32 pid;
    u8 of;
    u8 role;
    u8 pad[2];
};

/* raft_send, raft_recv: a raft message, to or from member `peer`: its kind
   (RaftKind), its term, the index it is about -- an append's previous one,
   a vote's last, a response's, a heartbeat's commit, a snapshot's -- the
   entries it carries (a snapshot piece's bytes), and for a response whether
   it granted or took it */
struct RaftSend
{
    u64 peer;
    u64 term;
    u64 index;
    u32 count;
    u32 pid;
    u8 of;
    u8 kind;
    u8 ok;
    u8 pad[5];
};

struct RaftRecv
{
    u64 peer;
    u64 term;
    u64 index;
    u32 count;
    u32 pid;
    u8 of;
    u8 kind;
    u8 ok;
    u8 pad[5];
};

/* raft_commit: what the member has committed and applied, as either moved */
struct RaftCommit
{
    u64 committed;
    u64 applied;
    u32 pid;
    u8 of;
    u8 pad[3];
};

/* ipcnet_link: a peer's session up, or lost -- the peer's host number and
   its sessions up and lost so far */
struct IpcnetLink
{
    u32 ups;
    u32 losses;
    u32 pid;
    u16 peer;
    u8 up;
    u8 pad[1];
};

/* ipcnet_queue: a message queued for a peer -- its reference, its bytes, and
   the bytes of its class's queue with it; `bulk` 1 for the bulk class's
   queue, 0 for the control one's */
struct IpcnetQueue
{
    u64 reference;
    u32 bytes;
    u32 queued;
    u32 pid;
    u16 peer;
    u8 bulk;
    u8 pad[1];
};

/* ipcnet_bounce: a message for a peer bounced back to its sender, and why
   (IpcnetWhy: its queue full, the peer not up, its session lost) */
struct IpcnetBounce
{
    u64 reference;
    u32 bytes;
    u32 queued;
    u32 pid;
    u16 peer;
    u8 bulk;
    u8 why;
};

/* vnet_io: one stage of a packet's way between a guest and another host --
   its fingerprint, how long the stage took, what it moved, and where. */
struct VnetIo
{
    u64 id;
    u32 ns;
    u32 bytes;
    u16 frames;
    u16 pair;
    u8 stage;
    u8 port;
    u8 pad[2];
};

/* ---- the sites ----
   One function an event, building its payload off what the scheduler has in
   its hands, so that a site is a line: the check, and the call with the
   values it already has. Each is called only when its event is on, and the
   task.h it needs for the pid and the name is tracepoint.cpp's to include
   -- not this header's, which the scheduler's own includes read. */
void emit_sched_switch(Task* prev, Task* next, ulong cpu, u8 state, u8 reason, ulong switched_in_ns);
void emit_sched_wakeup(Task* task, ulong cpu, bool deadline, Task* waker, ulong late_ns);
void emit_sched_block(Task* task, ulong cpu, ulong switched_in_ns);
void emit_sched_migrate(Task* task, ulong from, ulong to);
void emit_sched_new(Task* task, ulong cpu);
void emit_sched_exit(Task* task, ulong cpu);
void emit_sched_ipi(ulong cpu, ulong tasks);
void emit_sched_preempt_deferred(Task* task, ulong cpu, ulong count, bool idle);
void emit_idle(Id id, ulong cpu, Task* idle_task);
void emit_sched_slice(ulong cpu, Task* task, ulong slice_ns, ulong runnable);
void emit_mm_zero(ulong cpu, ulong pages, ulong huge_pages, ulong ns, MmZeroEnd end);
void emit_softirq_raise(ulong type, SoftirqHow how);
void emit_softirq_entry(ulong type, ulong wait_ns);
void emit_softirq_exit(ulong type, ulong ns, bool again);

/* The wakeup trigger: `trace freeze wakeup>N` arms it, and a task that gets
   its CPU later than that after a wakeup freezes the rings where they are,
   so that what led to the wait stays. The threshold in ns, 0 for none --
   read by the scheduler's own check (TaskQueue::note_run). */
extern u64 wakeup_trigger_ns;

inline bool wakeup_trigger_armed()
{
    return __atomic_load_n(&wakeup_trigger_ns, __ATOMIC_RELAXED) != 0;
}

/* A wakeup's wait, from where the scheduler has it in its hand: freezes the
   rings, once, if it is over the trigger's. */
void note_wakeup(ulong waited_ns, ulong now_ns, Task* task, ulong cpu);

}
}
