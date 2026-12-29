#include "cpu.h"
#include "simd.h"
#include "numa.h"
#include "interrupt.h"
#include "panic.h"
#include "preempt.h"
#include "klog.h"
#include "watchdog.h"
#include "softirq.h"
#include "profiler.h"
#include "timer.h"
#include "tracepoint.h"

#include <hal/irqchip.h>
#include <hal/mmu.h>
#include <hal/timer.h>

#include <kernel/time.h>
#include <mm/new.h>
#include <mm/page_table.h>

/* The network layer is Rust (src/crates/layers/net): a receive pass offered from the
   tick, which it takes only with rxpoll=on. */
extern "C" void rust_net_poll_rx();
#ifdef __x86_64__
extern "C" unsigned long rust_cpu_sharing();
#endif

namespace kernel
{

IPITask::IPITask()
    : function(nullptr)
    , ctx(nullptr)
    , completion(1)
{
}

IPITask::IPITask(Func func, void* ctx)
    : function(func)
    , ctx(ctx)
    , completion(1)
{
}

Cpu::Cpu()
    : index_(0)
    , state_(0)
    , idle_task_ptr_(nullptr)
    , ipi_tasks_closed_(false)
    , timer_one_shot_(false)
    , tick_due_(0)
    , timer_armed_at_(~0UL)
    , timer_walk_(false)
    , idle_long_run_(0)
    , idle_counts_{}
    , latency_held_(false)
{
    ipi_task_list_.init();
}

ulong Cpu::get_index()
{
    return index_;
}

void Cpu::idle()
{
    if (BUG_ON(!(get_state() & STATE_RUNNING)))
        return;

    if (BUG_ON(!hal::is_interrupt_enabled()))
        return;

    /* Free tasks that exited on this CPU (deferred out of the IRQs-off switch
       path); safe here because interrupts are enabled. */
    get_task_queue().reap_exited();

    /* The last resort from here until it wakes: an interrupt that finds
       something else to run switches to it and leaves this task in its
       place, rather than in the turns (Task::set_idling). Not before the
       reap, whose frees may wait for other CPUs. */
    Task* self = Task::try_get_current_task();
    if (self != nullptr)
        self->set_idling(true);

    /* Nothing to idle for while another task can run: given the CPU now,
       rather than slept on until the next interrupt does. Out of its idling
       -- woken, round the loop, at the reap -- the idle task is counted as
       any task (TaskQueue::count_idle), and an interrupt's decision leaves
       the CPU to the task it lands on unless another's deadline is sooner:
       one woken then, a slice's deadline as late as the idle task's, waited
       on the list while the idle task went back to idling -- until its slice
       ended on the timer, 3 ms on. A guest's vCPU woken just after another
       interrupt of its CPU's -- its disk's completion, a ring from another
       vCPU -- waited so: its guest's timer interrupts 1-3 ms late, and at a
       disk's queue depth of 32 every request. Looked at with the flag up,
       so that no window is left between the two: a task whose decision came
       before the flag is on the run list by now, counted here, and one
       whose decision comes after it finds the flag and is switched to. */
    if (get_task_queue().get_runnable_count() > 0)
    {
        if (self != nullptr)
            self->set_idling(false);
        yield_to_runnable();
        return;
    }

    /* A CPU about to halt, and a CPU back from it: the two ends of one idle,
       where `sched`'s wakeup histogram would show a long sleep as a wait
       for the CPU it never was. The enter opens it (TaskQueue::open_idle)
       and the first of three closes it: MWAIT's wake, read before the
       interrupt that ended it is taken (idle_mwait); the decision of that
       interrupt's that takes the CPU from this task (TaskQueue::switch_to);
       or the halt returning here. Between the two records the CPU runs
       nothing but the interrupt that woke it, so their distance is what an
       idle cost. An interrupt landing in the instructions between the
       enter and the halt that switches away ends the idle there; the halt
       this task makes when it is switched back to goes unrecorded. */
    if (unlikely(tp::on(tp::Id::IdleEnter)))
    {
        tp::emit_idle(tp::Id::IdleEnter, index_, self);
        get_task_queue().open_idle();
    }

    if (hal::idle_masked())
        idle_mwait(self);
    else
        cpu_halt();

    idle_ended(self);

    if (self != nullptr)
        self->set_idling(false);
}

/* An idle the trace opened over, if nothing closed it yet: its idle_exit. */
void Cpu::idle_ended(Task* self)
{
    TaskQueue& queue = get_task_queue();
    if (unlikely(queue.idle_is_open()) && queue.close_idle() && tp::on(tp::Id::IdleExit))
        tp::emit_idle(tp::Id::IdleExit, index_, self);
}

/* An idle by MWAIT, interrupts off throughout, so that how long it lasted
   is known exactly: the wake is read before the interrupt that ended it is
   taken, and whatever that interrupt then runs counts for nothing. Deep only
   once this CPU's last IDLE_LONG_RUN idles each lasted IDLE_DEEP_NS or more
   and its next timer is as far off -- what no timer predicts, a disk's
   completion or another CPU's IPI, would otherwise pay a deep C-state's
   exit at every wake: on a desktop part's C10, hundreds of microseconds.
   C1 otherwise, as a HLT. The timer's deadline is read with interrupts off:
   its own interrupt re-arms it on this CPU. */
void Cpu::idle_mwait(Task* self)
{
    ulong flags = hal::irq_save();
    ulong now = get_boot_time().get_value();
    ulong armed = timer_armed_at_;
    ulong ahead = (armed > now) ? armed - now : 0;
    hal::IdleDepth depth = hal::IdleDepth::C1;
    if (idle_long_run_ >= IDLE_LONG_RUN && ahead >= IDLE_DEEP_NS)
        depth = hal::IdleDepth::Deep;
    else if (!latency_held_ && ahead >= IDLE_MID_NS)
        depth = hal::IdleDepth::Mid;
    hal::cpu_idle_masked(depth);
    /* The wake, before the interrupt that ended it is taken: the idle's end
       exactly, if the trace opened it */
    idle_ended(self);
    ulong woke = get_boot_time().get_value();
    ulong kind = (depth == hal::IdleDepth::Deep) ? 2 : (depth == hal::IdleDepth::Mid) ? 1 : 0;
    idle_counts_.idles[kind]++;
    idle_counts_.ns[kind] += (woke > now) ? woke - now : 0;
    if (woke > now && woke - now >= IDLE_DEEP_NS)
    {
        if (idle_long_run_ < IDLE_LONG_RUN)
            idle_long_run_++;
    }
    else
    {
        idle_long_run_ = 0;
    }
    hal::irq_restore(flags);
}

Cpu::IdleCounts Cpu::get_idle_counts() const
{
    return idle_counts_;
}

void Cpu::set_latency_held(bool held)
{
    latency_held_ = held;
}

ulong Cpu::get_state()
{
    stdlib::AutoLock lock(lock_);
    return state_;
}

bool Cpu::is_parked()
{
    return (parked_.get() != 0) ? true : false;
}

void Cpu::set_running()
{
    stdlib::AutoLock lock(lock_);
    if (BUG_ON(state_ & STATE_RUNNING))
        return;

#ifdef __x86_64__
    sharing_ = rust_cpu_sharing();
#endif
    simd::publish(index_);
    state_ |= STATE_RUNNING;
    // A reader of STATE_RUNNING also sees this CPU in the atomic mask.
    CpuTable::get_instance().note_cpu_running(index_);
}

void Cpu::set_exiting()
{
    stdlib::AutoLock lock(lock_);
    state_ |= STATE_EXITING;
}

void Cpu::init(ulong index)
{
    stdlib::AutoLock lock(lock_);
    if (BUG_ON(state_ & STATE_INITED))
        return;

    index_ = index;
    state_ |= STATE_INITED;

    /* The CPU its scheduler records a task's home as (TaskQueue::index) */
    task_queue_.set_index(index);

    klog(0, "Cpu 0x%p %lu inited", this, index_);
}

void Cpu::reset()
{
    stdlib::AutoLock lock(lock_);

    BUG_ON(state_ == STATE_RUNNING);
    task_queue_.clear();

    if (idle_task_ptr_ != nullptr)
    {
        idle_task_ptr_->put();
        idle_task_ptr_ = nullptr;
    }
}

Cpu::~Cpu()
{
    reset();
}

CpuTable::CpuTable()
    : bsp_index_(0)
{
}

CpuTable::~CpuTable()
{
    reset();
}

bool CpuTable::insert_cpu(ulong index)
{
    stdlib::AutoLock lock(lock_);
    if (index >= stdlib::array_size(cpu_array_))
        return false;

    auto& cpu = cpu_array_[index];
    if (cpu.get_state() & Cpu::STATE_INITED)
        return false;

    cpu.init(index);
    return true;
}

Cpu& CpuTable::get_cpu(ulong index)
{
    BUG_ON(index >= stdlib::array_size(cpu_array_));
    Cpu& cpu = cpu_array_[index];
    return cpu;
}

ulong CpuTable::get_bsp_index()
{
    stdlib::AutoLock lock(lock_);
    return get_bsp_index_lock_held();
}

ulong CpuTable::get_bsp_index_lock_held()
{
    return bsp_index_;
}

ulong CpuTable::get_bsp_index_no_lock()
{
    return (ulong)bsp_index_cached_.get();
}

bool CpuTable::set_bsp_index(ulong index)
{
    stdlib::AutoLock lock(lock_);

    if (BUG_ON(index >= stdlib::array_size(cpu_array_)))
        return false;

    auto& cpu = cpu_array_[index];
    if (BUG_ON(!(cpu.get_state() & Cpu::STATE_INITED)))
        return false;

    cpu.set_running();
    bsp_index_ = index;
    bsp_index_cached_.set((long)index);
    return true;
}

ulong CpuTable::get_current_cpu_id()
{
    return hal::get_current_cpu_hw_id();
}

Cpu& CpuTable::get_current_cpu()
{
    return get_cpu(get_current_cpu_id());
}

/* How long the halt waits for a CPU to park */
static const ulong PARK_TIMEOUT_NS = 10 * consts::NANO_SECS_IN_SEC;

void CpuTable::exit_all_except_self()
{
    auto& self = get_current_cpu();

    CpuSet cpu_mask = get_running_cpus();
    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (cpu_mask.contains(i) && (i != self.get_index()))
        {
            auto& cpu = get_cpu(i);
            cpu.set_exiting();

            /* The halt frees stacks and clears every queue on return.
               A CPU still running on one makes that unsafe. */
            const stdlib::Time deadline = get_boot_time() + stdlib::Time(PARK_TIMEOUT_NS);
            while (!cpu.is_parked())
            {
                if (get_boot_time() >= deadline)
                {
                    PANIC("cpu %lu has not parked in %lu s: cannot tear down its queue and stack", i,
                        PARK_TIMEOUT_NS / consts::NANO_SECS_IN_SEC);
                }
                cpu.send_ipi_self();
                cpu_relax();
            }
        }
    }
}

void CpuTable::send_panic_ipi(ulong exclude_index)
{
    CpuSet cpu_mask = get_running_cpus_no_lock();
    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (!cpu_mask.contains(i) || i == exclude_index)
            continue;

        /* Parked: stopped already, on a stack of its own */
        if (cpu_array_[i].is_parked())
            continue;

        hal::send_ipi(i, IPI_VECTOR);
    }
}

void CpuTable::send_ipi_all()
{
    CpuSet cpu_mask = get_running_cpus();
    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (cpu_mask.contains(i))
        {
            auto& cpu = get_cpu(i);

            cpu.send_ipi_self();
        }
    }
}

void Cpu::on_panic()
{
    interrupt_disable();
    for (;;)
    {
        cpu_relax();
    }
}

/* What a parked CPU stands on (Cpu::park): a stack of its own, static, which
   nothing frees -- so that whatever a parked CPU still runs, it touches
   nothing the halt takes down. That is its last two calls and the halt; on
   x86 also an NMI or a machine check, which end HLT with interrupts off,
   push their frames onto the stack the CPU is on, and may panic there. A
   panic is what the size is for: one made to run on this stack (stack_probe,
   on a build for the purpose) went 1800 bytes deep on arm64 and 1880 on
   x86, and 5176 on arm64 with the netconsole sending its report. */
static const ulong PARK_STACK_SIZE = 4 * consts::PAGE_SIZE;
static char park_stack[MAX_CPUS][PARK_STACK_SIZE] __attribute__((aligned(16)));

/* Where an exiting CPU ends, for good. Once it is parked (is_parked) the CPU
   that asked goes on to free the tasks, their stacks and at last the heap --
   the stack this one was interrupted on among them -- so from that moment
   this CPU must touch none of it, for as long as the machine runs.

   It used to say so on that stack and stay there. One halt is not enough to
   stay put: arm64's WFI may complete at any moment -- a pending interrupt
   ends it even while masked, and under HVF every AP was out of it within
   milliseconds -- and x86's HLT ends at an NMI, whose frame goes onto the
   stack the CPU is on. The halt was a loop around cpu_halt(), a call, whose frame
   record went onto that stack at every wakeup: the data abort a parked AP
   printed now and then on arm64, in the middle of the boot CPU's static
   destructors. And the word that it had exited was written under this CPU's
   lock, whose release went on, past the moment the other CPU could see the
   word, to write the preemption count of the task it had interrupted.

   So it leaves that stack first, for its own, says it is parked from there
   -- an atomic store and not this CPU's lock, which off a task's stack would
   look for the current task and panic -- and halts in a loop that touches no
   memory at all. */
void Cpu::park()
{
    interrupt_disable();

    hal::run_on_stack((ulong)&park_stack[index_][PARK_STACK_SIZE], park_on_own_stack, this);
}

void Cpu::park_on_own_stack(void* ctx)
{
    auto cpu = static_cast<Cpu*>(ctx);

    cpu->parked_.set(1);

    hal::halt_forever();
}

static void tlb_flush_func(void* ctx, Context* ipi_ctx)
{
    (void)ctx;
    (void)ipi_ctx;
    mm::PageTable::invalidate_local_tlb();
}

struct TlbRangeCtx
{
    ulong virt_addr;
    ulong count;
};

static void tlb_flush_range_func(void* ctx, Context* ipi_ctx)
{
    (void)ipi_ctx;
    auto* rc = (TlbRangeCtx*)ctx;
    mm::PageTable::invalidate_local_tlb_range(rc->virt_addr, rc->count);
}

/* Build a running-CPU mask excluding the local CPU and exited CPUs. Which
   CPU is the local one means something only while the caller cannot be
   moved off it: a shootdown that asked after a move left out the CPU it
   moved to, whose TLB nobody flushed (flush_local_tlb). So the caller is
   held to its CPU, or this is a panic at its first call, whatever the
   timing. */
CpuSet CpuTable::get_remote_cpu_mask()
{
    BUG_ON(preempt_can_move());

    ulong local_id = get_current_cpu_id();
    CpuSet cpu_mask = get_running_cpus() & ~(CpuSet::one(local_id));

    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (cpu_mask.contains(i) && cpu_array_[i].is_parked())
            cpu_mask &= ~(CpuSet::one(i));
    }

    return cpu_mask;
}

void CpuTable::send_tlb_ipi(CpuSet cpu_mask, IPITask tasks[MAX_CPUS])
{
    /* A shootdown that never completes means some CPU cannot take the IPI,
       and in this kernel that has exactly one cause: it is spinning on a
       lock with interrupts off -- usually a lock this CPU is holding while
       it frees the page it is shooting down. Waiting for it forever produces
       a machine that stops dead with no fault to report and, if the lock is
       in the network path, no way to report it either. Ten seconds is far
       past any legitimate round of IPIs; name the CPUs that never answered
       and panic, which at least prints and can be read afterwards. */
    static const ulong ACK_TIMEOUT_NS = 10 * consts::NANO_SECS_IN_SEC;

    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (cpu_mask.contains(i))
            cpu_array_[i].queue_ipi_task_async(tasks[i]);
    }

    stdlib::Time deadline = get_boot_time() + stdlib::Time(ACK_TIMEOUT_NS);
    CpuSet silent;

    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (!cpu_mask.contains(i))
        {
            tasks[i].completion.done();
            continue;
        }

        while (tasks[i].completion.get_counter() != 0)
        {
            if (get_boot_time() >= deadline)
            {
                silent |= (CpuSet::one(i));
                break;
            }

            /* yield_to_runnable, not Schedule: the ack comes from the remote
               CPU's IPI handler, which has no reason to interrupt this one.
               Handing this CPU to the idle task therefore halts it until its
               own next tick, and a shootdown that the other CPUs answered in
               microseconds took a whole one -- on the path every mm::free
               with a mapping to drop goes down (see WaitGroup::wait). */
            yield_to_runnable();
        }
    }

    if (silent)
        PANIC("TLB shootdown: cpus 0x%s never acknowledged (asked 0x%s)",
            silent.hex().data, cpu_mask.hex().data);
}

namespace
{

void synchronize_func(void* ctx, Context* ipi_ctx)
{
    (void)ctx;
    (void)ipi_ctx;
}

}

void CpuTable::synchronize(const char* what)
{
    static const ulong ACK_TIMEOUT_NS = 10 * consts::NANO_SECS_IN_SEC;

    /* Held to this CPU for the mask, as get_remote_cpu_mask asks -- though
       a move would do no harm here: the CPU left out is running this task
       when it is left out, so it is in the middle of nothing else. */
    Task* pinned = preempt_disable_task();
    CpuSet cpu_mask = get_remote_cpu_mask();
    preempt_enable_task(pinned);
    if (!cpu_mask)
        return;

    // Two CPUs waiting with interrupts masked could never answer each other.
    if (!preempt_can_block())
        PANIC("%s: cannot synchronize CPUs in a nonblocking context", what);

    IPITask tasks[MAX_CPUS];
    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (!cpu_mask.contains(i))
        {
            /* A task's completion starts at 1, and a WaitGroup that goes
               with its count above 0 is a BUG: done, for one never sent. */
            tasks[i].completion.done();
            continue;
        }
        tasks[i].function = synchronize_func;
        cpu_array_[i].queue_ipi_task_async(tasks[i]);
    }

    stdlib::Time deadline = get_boot_time() + stdlib::Time(ACK_TIMEOUT_NS);
    CpuSet silent;
    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (!cpu_mask.contains(i))
            continue;
        while (tasks[i].completion.get_counter() != 0)
        {
            if (get_boot_time() >= deadline)
            {
                silent |= (CpuSet::one(i));
                break;
            }
            /* yield_to_runnable, as the shootdown's wait is, for the same
               reason: the answer comes from the other CPU's handler. */
            yield_to_runnable();
        }
    }

    /* Every task's answer had: none of them is the other CPU's any more,
       and they go with this frame. */
    if (silent)
        PANIC("%s: cpus 0x%s never took the interrupt (asked 0x%s)", what, silent.hex().data, cpu_mask.hex().data);
}

/* Preemption is off from the flush to the mask, so the CPU the mask leaves
   out is the CPU just flushed. A task moved to another CPU in between had
   the mask leave out the CPU it moved to, whose TLB nobody flushed, and ask
   the one already flushed -- and a range flushed half on one CPU and half on
   the next left both with half of it. On x86 that kept a translation of a
   freed heap block on a CPU that went on reading and writing the block's
   old frame through it, once the VA was handed out again with a frame of
   its own: a page of somebody else's (an ipc ping in some thousands of
   1 MiB came back with a page of another one's, between two hosts under
   KVM). arm64's TLBI broadcasts, so there is no mask; held to the CPU, its
   DSB completes the TLBI of the CPU that issued it. */
CpuSet CpuTable::flush_local_tlb(ulong virt_addr, ulong count, bool all)
{
    Task* pinned = preempt_disable_task();
    if (all)
        mm::PageTable::invalidate_local_tlb();
    else
        mm::PageTable::invalidate_local_tlb_range(virt_addr, count);
    const CpuSet cpu_mask = hal::tlb_shootdown_needs_ipi() ? get_remote_cpu_mask() : CpuSet{};
    preempt_enable_task(pinned);
    return cpu_mask;
}

void CpuTable::invalidate_tlb_all()
{
    CpuSet cpu_mask = flush_local_tlb(0, 0, true);
    if (!cpu_mask)
        return;

    IPITask tasks[MAX_CPUS];

    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (cpu_mask.contains(i))
            tasks[i].function = tlb_flush_func;
    }

    send_tlb_ipi(cpu_mask, tasks);
}

void CpuTable::invalidate_tlb_address(ulong virt_addr)
{
    CpuSet cpu_mask = flush_local_tlb(virt_addr, 1, false);
    if (!cpu_mask)
        return;

    TlbRangeCtx rc;
    rc.virt_addr = virt_addr;
    rc.count = 1;

    IPITask tasks[MAX_CPUS];

    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (cpu_mask.contains(i))
        {
            tasks[i].function = tlb_flush_range_func;
            tasks[i].ctx = &rc;
        }
    }

    send_tlb_ipi(cpu_mask, tasks);
}

void CpuTable::invalidate_tlb_range(ulong virt_addr, ulong count)
{
    CpuSet cpu_mask = flush_local_tlb(virt_addr, count, false);
    if (!cpu_mask)
        return;

    TlbRangeCtx rc;
    rc.virt_addr = virt_addr;
    rc.count = count;

    IPITask tasks[MAX_CPUS];

    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (cpu_mask.contains(i))
        {
            tasks[i].function = tlb_flush_range_func;
            tasks[i].ctx = &rc;
        }
    }

    send_tlb_ipi(cpu_mask, tasks);
}

void Cpu::ipi(Context* ctx, tp::Irq& irq)
{
    ipi_conter_.inc();

    ulong queued = process_ipi_tasks(ctx);

    /* An interrupt another CPU sent: the work it found, which is what says
       whether this CPU was interrupted for nothing (a wakeup already taken)
       or for a TLB shootdown’s answer. */
    if (unlikely(tp::on(tp::Id::SchedIpi)))
        tp::emit_sched_ipi(index_, queued);

    if (Panicker::get_instance().is_active())
    {
        on_panic();
        return;
    }

    bool exit;
    {
        stdlib::AutoLock lock(lock_);
        exit = (state_ & STATE_EXITING) ? true : false;
    }

    if (exit)
    {
        klog(0, "Cpu %lu exited, state 0x%lX, IPI count %lu",
            index_, state_, ipi_conter_.get());

        /* Complete any IPI tasks queued during the exit transition and refuse
           future ones, so a CPU that queued work to us never waits forever. */
        drain_and_close_ipi_tasks(ctx);

        park();
    }

    /* The periodic work moved to this CPU's own timer (Cpu::timer_tick).
       While that timer is running the IPI carries only queued work; on a
       machine where it could not be calibrated, the tick still arrives here
       as a broadcast from whichever CPU owns the HPET. */
    if (!CpuTable::get_instance().has_per_cpu_timer())
    {
        Watchdog::get_instance().check();

        if (index_ == CpuTable::get_instance().get_bsp_index_no_lock())
            TimerTable::get_instance().process_timers();
    }

    hal::irq_eoi(CpuTable::IPI_VECTOR);

    /* The handler done: its irq_exit before the reschedule, which may switch
       to another task and come back to this one only later */
    irq.end();

    /* Not schedule(): a task this lands on while it can still run keeps the
       CPU -- see Preempt */
    preempt();
}

/* The local timer, one-shot. It used to tick periodically and nothing else,
   and a task asleep until a deadline -- sleep(), Event::wait_for() -- ran at
   the first tick after it: a halted guest's vCPU waits for its guest's next
   timer edge that way, and a guest's `usleep 1000` took 10 ms on the EX44.
   Now the timer fires at the earlier of the next tick and the soonest such
   deadline on this CPU, and the scheduler's walk that follows runs the
   sleeper. The tick keeps its grid and its work; a deadline's interrupt only
   reschedules. */
void Cpu::local_timer_start()
{
    ulong flags = hal::irq_save();
    ulong now = get_boot_time().get_value();

    timer_one_shot_ = true;
    tick_due_ = now + TICK_PERIOD_NS;
    local_timer_arm(tick_due_, now);

    hal::irq_restore(flags);
}

void Cpu::local_timer_arm(ulong when, ulong now)
{
    ulong delta = (when > now) ? when - now : 0;

    /* Never further than a tick and its slack, whatever `when` says: a
       clock that stepped back would otherwise leave the CPU without a tick. */
    delta = stdlib::max(delta, TIMER_MIN_NS);
    delta = stdlib::min(delta, TICK_PERIOD_NS + TICK_SLACK_NS);

    timer_armed_at_ = now + delta;
    hal::local_timer_arm(delta);
}

bool Cpu::local_timer_fired(ulong now)
{
    if (!timer_one_shot_)
        return true;

    bool tick = (now + TICK_SLACK_NS >= tick_due_);
    if (tick)
    {
        /* On the grid; a tick missed -- interrupts off a long while -- is
           not made up, the next one a period from now */
        tick_due_ += TICK_PERIOD_NS;
        if (tick_due_ <= now)
            tick_due_ = now + TICK_PERIOD_NS;
    }

    /* The tick, for now: a sleeper's deadline sooner than it is brought
       forward by the walk the reschedule after this makes, under the queue
       lock it takes anyway (TaskQueue::schedule) -- not from here, with
       interrupts off and whatever this CPU was doing interrupted. */
    local_timer_arm(tick_due_, now);
    timer_walk_ = true;

    return tick;
}

bool Cpu::local_timer_take_walk()
{
    bool walk = timer_walk_;
    timer_walk_ = false;
    return walk;
}

void Cpu::local_timer_wake(ulong deadline)
{
    if (!timer_one_shot_ || deadline == 0 || deadline >= timer_armed_at_)
        return;

    local_timer_arm(deadline, get_boot_time().get_value());
}

ulong Cpu::local_timer_late(ulong now) const
{
    /* timer_armed_at_ is ~0 while the timer is not armed: no deadline, and
       nothing to be late for */
    if (!timer_one_shot_ || now <= timer_armed_at_)
        return 0;
    return now - timer_armed_at_;
}

void Cpu::local_timer_tick()
{
    if (!timer_one_shot_)
        return;

    ulong now = get_boot_time().get_value();
    if (tick_due_ <= now)
        tick_due_ = now + TICK_PERIOD_NS;
    local_timer_arm(tick_due_, now);
}

/* This CPU's own tick. One interrupt per CPU delivered by its own local
   APIC, instead of one interrupt on one CPU followed by an IPI to every
   other -- which cost a fan of ICR writes per tick and, worse, made the
   machine's entire sense of time depend on one CPU still answering
   interrupts. A CPU that wedges now stops only its own tick, and the others
   go on ticking and notice. One-shot, and also for a sleeper's deadline
   (local_timer_start): such an interrupt only reschedules. */
void Cpu::timer_tick(Context* ctx, tp::Irq& irq)
{
    if (Panicker::get_instance().is_active())
    {
        /* Ticking on, as the periodic timer did, without the walk: the
           queue's lock may be the panicking CPU's */
        local_timer_tick();
        hal::irq_eoi(CpuTable::TIMER_VECTOR);
        return;
    }

    ulong now = get_boot_time().get_value();

    /* How late it came, for its irq_exit: past the deadline it was armed
       for, read before local_timer_fired arms it again */
    if (unlikely(irq.timed()))
        irq.late(local_timer_late(now));

    if (!local_timer_fired(now))
    {
        InterruptStats::inc(IrqTimerWake);
        hal::irq_eoi(CpuTable::TIMER_VECTOR);
        irq.end();
        preempt();
        return;
    }

    InterruptStats::inc(IrqLapicTimer);

    Watchdog::get_instance().check();

    Profiler::get_instance().tick(ctx);

    /* Software timers stay on one CPU: they are a handful of periodic
       callbacks, not a per-CPU wheel, and running them everywhere would
       just fire each one N times. */
    if (index_ == CpuTable::get_instance().get_bsp_index_no_lock())
    {
        TimerTable::get_instance().process_timers();

        /* And offer the receive path a look, whether or not a NIC asked.
           The network layer takes it only with rxpoll=on -- the switch is
           in its poll, DeviceTable::poll_rx, not here. */
        rust_net_poll_rx();
    }

    /* Repairs a wakeup that went missing, and nothing else -- see
       SoftIrq::tick_kick. Before the reschedule below, so the kick has an
       effect on this very tick. */
    SoftIrq::get_instance().tick_kick(index_);

    hal::irq_eoi(CpuTable::TIMER_VECTOR);

    /* Its irq_exit before the reschedule, as the IPI's */
    irq.end();

    /* Round-robin among the runnable, and never the idle task over a task
       that can still run -- see Preempt */
    preempt();
}

void Cpu::queue_ipi_task_async(IPITask& task)
{
    ulong flags = ipi_task_lock_.lock_irq_save();
    bool closed = ipi_tasks_closed_;
    if (!closed)
        ipi_task_list_.insert_tail(&task.list_entry);
    ipi_task_lock_.unlock_irq_restore(flags);

    if (closed)
    {
        /* Target CPU has stopped processing IPI tasks (exiting/exited); the
           task will never run there, so complete it now to unblock the waiter
           instead of leaving it queued forever. */
        task.completion.done();
        return;
    }

    send_ipi_self();
}

void Cpu::queue_ipi_task(IPITask& task)
{
    /* How long before a task not yet run is said to be so, and again */
    static const ulong REPORT_NS = 10 * consts::NANO_SECS_IN_SEC;

    queue_ipi_task_async(task);

    /* Waited for however long it takes -- the task is the caller's, on its
       stack and on this CPU's list, and cannot be left there -- but not in
       silence: a CPU that never runs it has its interrupts off for good,
       and the waiter used to say nothing of what it was waiting for. */
    stdlib::Time report_at = get_boot_time() + stdlib::Time(REPORT_NS);
    while (task.completion.get_counter() != 0)
    {
        if (get_boot_time() >= report_at)
        {
            klog(0, "cpu %lu has not run an IPI task (0x%p) in %lu s: still waited for", index_, task.function,
                REPORT_NS / consts::NANO_SECS_IN_SEC);
            report_at = get_boot_time() + stdlib::Time(REPORT_NS);
        }
        /* As send_tlb_ipi waits: the answer comes from the other CPU */
        yield_to_runnable();
    }
}

ulong Cpu::process_ipi_tasks(Context* ctx)
{
    stdlib::ListEntry local_list;
    local_list.init();

    ulong flags = ipi_task_lock_.lock_irq_save();
    local_list.move_tail_list(&ipi_task_list_);
    ipi_task_lock_.unlock_irq_restore(flags);

    ulong count = 0;
    while (!local_list.is_empty())
    {
        auto* entry = local_list.remove_head();
        IPITask* task = CONTAINING_RECORD(entry, IPITask, list_entry);
        task->function(task->ctx, ctx);
        task->completion.done();
        count++;
    }
    return count;
}

void Cpu::drain_and_close_ipi_tasks(Context* ctx)
{
    stdlib::ListEntry local_list;
    local_list.init();

    /* Close the queue and take everything still on it under the same lock, so
       a concurrent queue_ipi_task_async either lands here (and is completed below)
       or observes the closed flag and self-completes -- never both, never
       neither. */
    ulong flags = ipi_task_lock_.lock_irq_save();
    ipi_tasks_closed_ = true;
    local_list.move_tail_list(&ipi_task_list_);
    ipi_task_lock_.unlock_irq_restore(flags);

    while (!local_list.is_empty())
    {
        auto* entry = local_list.remove_head();
        IPITask* task = CONTAINING_RECORD(entry, IPITask, list_entry);
        task->function(task->ctx, ctx);
        task->completion.done();
    }
}

TaskQueue& Cpu::get_task_queue()
{
    return task_queue_;
}

/* The IPI: x86's from its IDT stub, arm64's from arm_irq_entry -- its
   records here for both, ended by Cpu::ipi before its reschedule. */
extern "C" void ip_interrupt(Context* ctx)
{
    tp::Irq irq;
    if (unlikely(tp::Irq::on()))
        irq.begin(CpuTable::IPI_VECTOR, tp::IrqKind::Ipi);

    InterruptStats::inc(IrqIPI);
    auto& cpu = CpuTable::get_instance().get_current_cpu();
    cpu.ipi(ctx, irq);
}

/* A posted interrupt's notification that found its vCPU out of its guest
   (hal::POSTED_VECTOR): the vCPU folds what was posted for it into its APIC
   before it next enters, so there is nothing to do but end the interrupt. */
extern "C" void posted_interrupt(Context* ctx)
{
    (void)ctx;
    tp::Irq irq;
    if (unlikely(tp::Irq::on()))
        irq.begin(hal::POSTED_VECTOR, tp::IrqKind::Posted);

    InterruptStats::inc(IrqPosted);
    hal::irq_eoi(hal::POSTED_VECTOR);
}

/* x86's local timer (arm64's is GenericTimer::local_tick) */
extern "C" void lapic_timer_interrupt(Context* ctx)
{
    tp::Irq irq;
    if (unlikely(tp::Irq::on()))
        irq.begin(CpuTable::TIMER_VECTOR, tp::IrqKind::Timer);

    auto& cpu = CpuTable::get_instance().get_current_cpu();
    cpu.timer_tick(ctx, irq);
}

void Cpu::send_ipi_self()
{
    stdlib::AutoLock lock(lock_);

    if (BUG_ON(!(state_ & Cpu::STATE_RUNNING)))
        return;

    if (is_parked())
        return;

    hal::send_ipi(index_, CpuTable::IPI_VECTOR);
}

void CpuTable::send_ipi(ulong index)
{
    stdlib::AutoLock lock(lock_);

    if (BUG_ON(index >= stdlib::array_size(cpu_array_)))
        return;

    auto& cpu = cpu_array_[index];
    cpu.send_ipi_self();
}

bool CpuTable::has_per_cpu_timer()
{
    return per_cpu_timer_;
}

void CpuTable::set_per_cpu_timer()
{
    per_cpu_timer_ = true;
}

CpuSet CpuTable::get_running_cpus_no_lock()
{
    CpuSet result;
    for (ulong i = 0; i < CpuSet::WORDS; i++)
        result.words[i] = (ulong)running_mask_cached_[i].get();
    return result;
}

/* Compare hardware IDs only at boot. In particular CPU i and i+1
   need not share a core, and hardware IDs may be sparse. */
static bool share_domain(u32 a, u32 b, u32 width_a, u32 width_b)
{
    return width_a == width_b && width_a < 32 && (a >> width_a) == (b >> width_a);
}

/* Once, on the BSP after the last AP has published its widths. The
   masks stay immutable, so the scheduler need not take the table lock. */
void CpuTable::build_peers()
{
    BUG_ON(peers_ready_.get());
    CpuSet online = get_running_cpus();
    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (!online.contains(i))
            continue;
        auto& p = peers_[i];
        const ulong a = cpu_array_[i].sharing();
        const u32 id = hal::cpu_topology_id(i);
        auto& numa = Numa::get_instance();
        p.node = online & numa.get_node_cpus(numa.get_cpu_node(i));
        p.threads = CpuSet::one(i);
        for (ulong j = 0; j < MAX_CPUS; j++)
        {
            if (!online.contains(j))
                continue;
            const ulong b = cpu_array_[j].sharing();
            const u32 other = hal::cpu_topology_id(j);
            if (share_domain(id, other, (u32)a, (u32)b))
                p.threads |= CpuSet::one(j);
            if (share_domain(id, other, a >> 32, b >> 32))
                p.l3 |= CpuSet::one(j);
        }
    }
    peers_ready_.set(1);
}

void CpuTable::note_cpu_running(ulong index)
{
    if (index >= MAX_CPUS)
        return;

    running_mask_cached_[index / CpuSet::WORD_BITS].set_bit(index % CpuSet::WORD_BITS);
}

CpuSet CpuTable::get_present_cpus()
{
    stdlib::AutoLock lock(lock_);

    CpuSet result;
    for (ulong i = 0; i < stdlib::array_size(cpu_array_); i++)
    {
        if (cpu_array_[i].get_state() & Cpu::STATE_INITED)
            result |= CpuSet::one(i);
    }
    return result;
}

CpuSet CpuTable::get_running_cpus()
{
    stdlib::AutoLock lock(lock_);

    CpuSet result;
    for (ulong i = 0; i < stdlib::array_size(cpu_array_); i++)
    {
        auto& cpu = cpu_array_[i];
        if (cpu.get_state() & Cpu::STATE_RUNNING)
            result |= CpuSet::one(i);
    }

    // A CPU scanned earlier may already have published its bit. Never
    // overwrite the atomic mask with this point-in-time scan.
    return result;
}

void CpuTable::reset()
{
    /* An exited task's last reference is dropped by its CPU's idle loop
       (TaskQueue::reap_exited), and once the halt has begun no CPU idles
       again: the others are parked and this one is on its way out. Dropped
       here instead, or everything that exited since each CPU last idled
       leaks -- the soft IRQ tasks among them, stopped moments before the
       halt. Before the table lock: freeing a task frees its stack, and the
       TLB shootdown for that reads the running CPUs under this lock. */
    for (ulong i = 0; i < stdlib::array_size(cpu_array_); i++)
        cpu_array_[i].get_task_queue().reap_exited();

    {
        stdlib::AutoLock lock(lock_);

        for (ulong i = 0; i < stdlib::array_size(cpu_array_); i++)
        {
            auto& cpu = cpu_array_[i];
            cpu.reset();
        }
    }

    /* And what each queue's clear() left for it, for the same reason off
       the table's lock and each Cpu's: the references the queues' home
       lists held (TaskQueue::clear) */
    for (ulong i = 0; i < stdlib::array_size(cpu_array_); i++)
        cpu_array_[i].get_task_queue().reap_exited();
}

bool Cpu::run(Task::Func func, void *ctx)
{
    char name[TASK_NAME_LEN];
    stdlib::sn_printf(name, sizeof(name), "idle%lu", index_);
    idle_task_ptr_ = mm::talloc<Task, TAG>(name);
    if (idle_task_ptr_ == nullptr)
    {
        return false;
    }

    idle_task_ptr_->pin_to_cpu(index_);
    idle_task_ptr_->set_idle();

    return idle_task_ptr_->run(task_queue_, func, ctx);
}

}