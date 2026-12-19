#pragma once

#include "cpu_set.h"

#include "stdlib.h"
#include "spin_lock.h"
#include "raw_spin_lock.h"
#include "wait_group.h"
#include "task.h"
#include "sched.h"
#include <hal/cpu.h>
#include <hal/irqchip.h>
#include <hal/context.h>

namespace kernel
{

namespace tp
{
class Irq;
}

/* The tick: every CPU's, 100 times a second on both architectures. The
   round robin, the watchdog, the profiler and the software timers run on
   it; a task asleep until a deadline does not wait for it (Cpu::LocalTimer*). */
const ulong TICK_HZ = 100;

struct IPITask
{
    using Func = void (*)(void* ctx, Context* ipi_ctx);

    IPITask();
    IPITask(Func func, void* ctx);

    Func function;
    void* ctx;
    WaitGroup completion;
    stdlib::ListEntry list_entry;
};

class Cpu final
{
public:
    Cpu();
    ~Cpu();

    void init(ulong index);

    void set_running();
    ulong sharing() const { return sharing_; }
    void set_exiting();

    ulong get_index();

    void idle();

    ulong get_state();

    /* True once park() has stopped this CPU for good -- the last thing it
       does, from a stack of its own -- after which the CPU that asked it to
       exit may free everything it ran on: the task it interrupted, that
       task's stack, at last the heap. Written once by the parking CPU and
       read without the lock: by the halt waiting for it
       (CpuTable::exit_all_except_self), by whatever would send it work, and by
       whichever CPU panics. */
    bool is_parked();

    /* The IPI's and the local timer's handlers, `irq` the interrupt's
       records (tp::Irq), ended before the reschedule each ends in. */
    void ipi(Context* ctx, tp::Irq& irq);
    void timer_tick(Context* ctx, tp::Irq& irq);

    /* This CPU's local timer, one-shot: armed for the earlier of its next
       tick, on a TICK_HZ grid, and the soonest deadline of a task asleep on
       it -- so a sleep() or an Event::wait_for() ends at its deadline, and
       not at the next tick after it. Each is called on this CPU only, with
       interrupts off.

       local_timer_start: the hardware set up one-shot by the arch, the grid
       begins and the first tick is armed. local_timer_fired: from the
       timer's interrupt, whether the tick is due -- the grid moved on if so
       -- with the timer armed again for the next one; the soonest deadline,
       if it is sooner, is the scheduler's to bring forward
       (local_timer_take_walk, TaskQueue::schedule). local_timer_wake: the timer
       brought forward to a deadline sooner than the one it has; nothing for
       0, for a later one, or where the timer is not one-shot.
       local_timer_tick: the next tick armed and nothing else, for a CPU whose
       queue may not be looked at -- a panic's. */
    void local_timer_start();
    bool local_timer_one_shot() const { return timer_one_shot_; }
    bool local_timer_fired(ulong now);
    bool local_timer_take_walk();
    void local_timer_wake(ulong deadline);
    void local_timer_tick();
    /* How far `now` is past the deadline the timer was last armed for: what
       its interrupt, taken at `now`, says of how late it came -- 0 when it is
       not one-shot or not armed, or for an interrupt ahead of it. Read by
       the interrupt before local_timer_fired arms the timer again. */
    ulong local_timer_late(ulong now) const;

    /* How long an idle has to be for the next to sleep deep, and its next
       timer as far off (idle_mwait): past the residency a deep C-state takes
       to pay for its entry and its exit, and short of a 100 Hz tick, so that
       a CPU idle between ticks sleeps deep. And how many such idles in a row
       it takes: one woken sooner -- by a disk, by an IPI -- starts the count
       again, in C1. */
    static const ulong IDLE_DEEP_NS = 2 * consts::NANO_SECS_IN_MS;
    static const ulong IDLE_LONG_RUN = 4;

    /* And short of that, the C-state between (hal::IdleDepth::Mid, a core's
       C6) once its next timer is this far off -- past the residency a C6
       takes to pay for itself, 0.6 ms on the EX44's parts -- on a CPU no
       guest's vCPU or disk holds (set_latency_held): an idle core out of the
       count of busy cores a busy core's turbo is figured from, so that the
       busy one runs at its own. With only C1 and the deepest, the EX44's
       busy vCPU's core ran at 4.55 GHz while idle P-cores' threads spent
       36-99% of the window in C1, where the same core under Linux ran at
       4.8 (round 23's `cpufreq`). */
    static const ulong IDLE_MID_NS = consts::NANO_SECS_IN_MS;

    /* Whether a guest's vCPU or disk holds this CPU (kernel_cpu_performance):
       its idles then never sleep in the C-state between, whose wake a guest
       would wait for at every halt it is woken from. Set by the CPU itself,
       in the IPI that sets its preference. */
    void set_latency_held(bool held);

    /* What this CPU's idles by MWAIT were since boot (idle_mwait): how many
       of them, and how long in all, in C1 (0), in the C-state between (1)
       and in its deepest (2) -- what it asked for, which the CPU may have
       taken shallower. The CPU's own, written with interrupts off; read on
       it, also with them off (`cpufreq`). */
    static const ulong IDLE_KINDS = 3;
    struct IdleCounts
    {
        ulong idles[IDLE_KINDS];
        ulong ns[IDLE_KINDS];
    };
    IdleCounts get_idle_counts() const;

    static const ulong STATE_INITED = 0x1;
    static const ulong STATE_RUNNING = 0x2;
    static const ulong STATE_EXITING = 0x4;

    bool run(Task::Func func, void *ctx);

    /* The task Run() made for this CPU: the BSP's runs bp_startup and then
       the shutdown watch, an AP's its idle loop */
    Task* get_idle_task() { return idle_task_ptr_; }

    void send_ipi_self();

    void queue_ipi_task(IPITask& task);
    void queue_ipi_task_async(IPITask& task);

    TaskQueue& get_task_queue();

    void reset();

private:
    Cpu(const Cpu& other) = delete;
    Cpu(Cpu&& other) = delete;
    Cpu& operator=(const Cpu& other) = delete;
    Cpu& operator=(Cpu&& other) = delete;

    void on_panic();
    void __attribute__((noreturn)) park();
    static void __attribute__((noreturn)) park_on_own_stack(void* ctx);
    ulong process_ipi_tasks(Context* ctx);
    void drain_and_close_ipi_tasks(Context* ctx);

    ulong index_;
    /* APIC bit widths from this CPU, written before STATE_RUNNING.
       Width 32 means no cache information. */
    ulong sharing_ = 32UL << 32;
    ulong state_;
    SpinLock lock_;
    Task* idle_task_ptr_;
    TaskQueue task_queue_;
    Atomic ipi_conter_;

    RawSpinLock ipi_task_lock_;
    stdlib::ListEntry ipi_task_list_;
    bool ipi_tasks_closed_; /* set on exit: queuers self-complete instead of waiting */

    /* Set by park(), last; see is_parked */
    Atomic parked_;

    void idle_mwait(Task* self);
    void idle_ended(Task* self);

    void local_timer_arm(ulong when, ulong now);

    /* The local timer (LocalTimer*): one-shot here, the next tick's due
       time, when the timer is armed to fire (~0 when it is not), and that
       it fired since the scheduler last looked for the soonest deadline.
       This CPU's alone, with interrupts off. */
    bool timer_one_shot_;
    ulong tick_due_;
    ulong timer_armed_at_;
    bool timer_walk_;
    /* How many idles in a row lasted IDLE_DEEP_NS or more, up to
       IDLE_LONG_RUN: what idle_mwait goes deep by. This CPU's alone, with
       interrupts off. */
    ulong idle_long_run_;
    IdleCounts idle_counts_;
    bool latency_held_;

    /* Ticks are a period apart; an interrupt this close before the next
       is that tick, rather than one more interrupt a moment later. */
    static constexpr ulong TICK_PERIOD_NS = consts::NANO_SECS_IN_SEC / TICK_HZ;
    static constexpr ulong TICK_SLACK_NS = 20 * consts::NANO_SECS_IN_USEC;
    /* The nearest the timer is armed: one already due fires at once. */
    static constexpr ulong TIMER_MIN_NS = consts::NANO_SECS_IN_USEC;

    static const ulong TAG = 'Cpu ';
};

/* Inclusive logical CPU sets. An unknown L3 is an empty set. */
struct CpuPeers
{
    CpuSet threads;
    CpuSet l3;
    CpuSet node;

    /* The closest CPUs on another core, or this core as a last resort. */
    CpuSet preferred() const
    {
        if (CpuSet near = l3 & node & ~threads)
            return near;
        if (CpuSet local = node & ~threads)
            return local;
        return node;
    }
};

/* For tasks that opt in. Among equally loaded queues take a free
   physical core before an SMT slot, and leave the producer's core
   alone if possible. Within either group, prefer shared L3 then NUMA. */
struct QueueChoice
{
    ulong cpu = MAX_CPUS;
    long load = 0;
    long count = 0;
    unsigned rank = 0;

    static unsigned priority(const CpuPeers& source, ulong i, bool shared)
    {
        if (source.threads.contains(i))
            return 6;
        unsigned distance = !source.node.contains(i) ? 2 : (source.l3.contains(i) ? 0 : 1);
        return (shared ? 3 : 0) + distance;
    }

    void consider(ulong i, long runnable, long tasks, unsigned distance)
    {
        if (cpu == MAX_CPUS || runnable < load || (runnable == load &&
            (distance < rank || (distance == rank && tasks < count))))
        {
            cpu = i;
            load = runnable;
            count = tasks;
            rank = distance;
        }
    }
};

class CpuTable final
{
public:
    static CpuTable& get_instance()
    {
        static CpuTable instance;
        return instance;
    }

    bool insert_cpu(ulong index);

    Cpu& get_cpu(ulong index);

    bool start_all();

    ulong get_bsp_index();
    bool set_bsp_index(ulong index);

    /* Lock-free BSP index for IRQ context (e.g. the tick IPI) */
    ulong get_bsp_index_no_lock();

    ulong get_current_cpu_id();

    Cpu& get_current_cpu();

    static const u8 IPI_VECTOR = hal::IPI_VECTOR;

    /* The local APIC timer's own vector, below the IPI's. */
    static const u8 TIMER_VECTOR = 0xFD;

    /* True once every CPU is ticking off its own local timer; until then the
       tick arrives as a broadcast IPI from whichever CPU owns the HPET. */
    bool has_per_cpu_timer();
    void set_per_cpu_timer();

    void send_ipi(ulong index);

    CpuSet get_running_cpus();

    /* The CPUs the firmware named and this kernel took (insert_cpu), running
       or not yet: a bit each, by index */
    CpuSet get_present_cpus();

    /* Mirror of the above, readable without taking Lock. The watchdog reads
       it from every CPU's tick, and taking the table lock there would be both
       the contention the reader exists to remove and a spinlock acquired
       from an interrupt with interrupts off -- the shape that wedges
       machines. Published by note_cpu_running as each CPU comes up.
       Nothing clears STATE_RUNNING today, so no bit goes back down. */
    CpuSet get_running_cpus_no_lock();

    void build_peers();
    const CpuPeers* peers(ulong cpu)
    {
        if (cpu >= MAX_CPUS || !peers_ready_.get() || !peers_[cpu].threads)
            return nullptr;
        return &peers_[cpu];
    }

    void note_cpu_running(ulong index);

    void exit_all_except_self();

    /* The panic's: every other CPU running sent the IPI its Cpu::ipi answers
       by stopping (on_panic) -- with no lock taken. The panic's NMI stops a
       CPU where it stands and for good, and one stopped inside
       Cpu::send_ipi_self or get_running_cpus holds a Cpu's lock or this
       table's: taken here, as they used to be, they were a panic that spun
       on them before its netconsole and disk-log flushes and its reset --
       a report that never left the machine. So the mirror of the running
       CPUs, and the irq chip's own IPI. */
    void send_panic_ipi(ulong exclude_index);

    void send_ipi_all();

    void invalidate_tlb_all();
    void invalidate_tlb_address(ulong virt_addr);
    void invalidate_tlb_range(ulong virt_addr, ulong count);

    /* Every other running CPU interrupted, and waited for until each has
       taken the interrupt: whatever it was in the middle of with interrupts
       off when this was called, it has finished. What frees memory that code
       running with interrupts off may still be using -- a tracepoint's ring
       (kernel/tracepoint.cpp) once another has taken its place. Task
       context; a panic naming the CPUs that never answered after ten
       seconds, as a TLB shootdown's is, with `what` it was for. */
    void synchronize(const char* what);

    void reset();

private:
    CpuTable();
    ~CpuTable();
    CpuTable(const CpuTable& other) = delete;
    CpuTable(CpuTable&& other) = delete;
    CpuTable& operator=(const CpuTable& other) = delete;
    CpuTable& operator=(CpuTable&& other) = delete;

    ulong get_bsp_index_lock_held();
    /* The running CPUs but this one and the parked: the caller held to its
       CPU (BUG_ON), or "this one" stops meaning the CPU it was. */
    CpuSet get_remote_cpu_mask();
    /* A shootdown's first half: this CPU's TLB flushed -- of `count` pages
       from virt_addr, or of everything -- and the CPUs left for the second. */
    CpuSet flush_local_tlb(ulong virt_addr, ulong count, bool all);
    void send_tlb_ipi(CpuSet cpu_mask, IPITask tasks[MAX_CPUS]);

    SpinLock lock_;
    Cpu cpu_array_[MAX_CPUS];
    CpuPeers peers_[MAX_CPUS];
    Atomic peers_ready_;

    ulong bsp_index_;
    /* Mirror of bsp_index_ readable without taking Lock */
    Atomic bsp_index_cached_;

    /* Mirror of the running-CPU set, read on the tick path */
    Atomic running_mask_cached_[CpuSet::WORDS];


    /* Read on the tick path from every CPU; written once, at boot. */
    volatile bool per_cpu_timer_;
};

static inline Cpu& get_cpu()
{
    return CpuTable::get_instance().get_current_cpu();
}

}