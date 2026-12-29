#include "task.h"
#include "task_stdio.h"
#include "stack_probe.h"
#include "klog.h"
#include <hal/cpu.h>
#include <hal/context.h>
#include <hal/barrier.h>
#include "sched.h"
#include "cpu.h"
#include "numa.h"
#include "sched.h"
#include "preempt.h"
#include "mutex.h"
#include "stack_trace.h"
#include "symtab.h"
#include "module.h"
#include "tracepoint.h"
#include <mm/new.h>
#include <mm/page_table.h>

namespace kernel
{

Task::Task()
    : run_state_(RUN_QUEUED)
    , wake_next_(nullptr)
    , queued_at_(0)
    , stall_reported_(false)
    , task_queue_(nullptr)
    , rsp_(0)
    , state_(0)
    , flags_(0)
    , sleep_until_(0)
    , wake_time_(0)
    , woke_at_deadline_(0)
    , switched_out_runnable_(false)
    , switched_in_at_(0)
    , prev_(nullptr)
    , magic_(TASK_MAGIC)
    , cpu_affinity_(~CpuSet{})
    , pid_(INVALID_OBJECT_ID)
    , stack_ptr_(nullptr)
    , stack_guard_(nullptr)
    , function_(nullptr)
    , ctx_(nullptr)
{
    ref_counter_.set(1);
    list_entry_.init();
    sleep_entry_.init();
    /* Zeroed whole, not just terminated: a record's name is the first
       bytes of it as they are (tracepoint.cpp's put_comm) */
    stdlib::mem_set(name_, 0, sizeof(name_));
}

Task::Task(const char* name)
    : Task()
{
    /* Cut as a format's output is, marked where it is cut */
    stdlib::sn_printf(name_, stdlib::array_size(name_), "%s", name);
    klog(TASK_LL, "task 0x%p %s", this, name_);
}

Task::~Task()
{
    BUG_ON(task_queue_ != nullptr);
    BUG_ON(stack_ptr_ != nullptr);
    delete stdio_;
    simd::destroy(simd_);
    BUG_ON(!sched_.entry.is_empty());
    BUG_ON(!sleep_entry_.is_empty());
    klog(TASK_LL, "task 0x%p %s dtor", this, name_);
    /* An atomic store: a plain one, right before the memory is freed, is one
       the compiler may drop as dead */
    __atomic_store_n(&magic_, TASK_DEAD_MAGIC, __ATOMIC_RELAXED);
}

void Task::release()
{
    BUG_ON(task_queue_ != nullptr);

    if (stack_ptr_ != nullptr)
    {
        klog(TASK_LL, "task 0x%p %s free stack 0x%lX",
            this, name_, (ulong)stack_ptr_);
        free_stack();
    }
}

bool Task::guard_stack()
{
    BUG_ON(stack_guard_ != nullptr);

    const ulong guard = (ulong)&stack_ptr_->guard[0];
    mm::Page* page = mm::PageTable::get_instance().unmap_page(guard);
    if (page == nullptr)
        return false;
    stack_guard_ = page;

    /* On every CPU, not this one alone: the block was somebody's before,
       and a CPU that still had the page in its TLB would run a stack
       through the guard as if it were not there */
    CpuTable::get_instance().invalidate_tlb_range(guard, 1);
    return true;
}

void Task::free_stack()
{
    /* Mapped again before the block goes back: the heap writes into a freed
       block's first words, and hands it out whole. unmap_page left the
       frame's count as the mapping had made it, so the count map_page adds
       is given back. */
    if (stack_guard_ != nullptr)
    {
        if (!mm::PageTable::get_instance().map_page((ulong)&stack_ptr_->guard[0], stack_guard_))
            PANIC("task %s: the page under its stack could not be mapped back", name_);
        stack_guard_->put();
        stack_guard_ = nullptr;
    }

    delete stack_ptr_;
    stack_ptr_ = nullptr;
}

void Task::get()
{
    BUG_ON(ref_counter_.get() <= 0);
    ref_counter_.inc();
}

void Task::put()
{
    BUG_ON(ref_counter_.get() <= 0);
    if (ref_counter_.dec_and_test())
    {
        release();
        delete this;
    }
}

void Task::set_stopping()
{
    flags_.set_bit(FLAG_STOPPING_BIT);
}

bool Task::is_stopping()
{
    return flags_.test_bit(FLAG_STOPPING_BIT);
}

void Task::set_idle()
{
    flags_.set_bit(FLAG_IDLE_BIT);
}

void Task::clear_idle()
{
    flags_.clear_bit(FLAG_IDLE_BIT);
}

bool Task::is_idle()
{
    return flags_.test_bit(FLAG_IDLE_BIT);
}

void Task::set_idling(bool idling)
{
    if (idling)
        flags_.set_bit(FLAG_IDLING_BIT);
    else
        flags_.clear_bit(FLAG_IDLING_BIT);
}

bool Task::is_idling()
{
    return flags_.test_bit(FLAG_IDLING_BIT);
}

/* The sleeper's half of the handshake every wait here makes: the state goes
   up first, and the task looks for its work only after -- a locked
   operation, sequentially consistent, so the look cannot be made before the
   state is seen by a waker, who publishes the work first and looks at the
   state after (Unblock). A wakeup landing anywhere in between is either
   found by the look or finds the task Blocking, and puts it back. */
void Task::block()
{
    /* The task itself, running: Queued, and nobody else moves it from there */
    long was = run_state_.cmpxchg(RUN_BLOCKING, RUN_QUEUED);
    BUG_ON(was != RUN_QUEUED);
}

/* The waker's half: whatever it finds, a locked operation -- a failed
   compare-and-swap included -- so that the work it published before is
   ordered before the look, which a plain read would not be on arm64.
   Blocking: the task never left its CPU, and the schedule() that would take
   it off finds it Queued and keeps it runnable. Sleeping: it left, and this
   call, having won it from any other waker and from its deadline, hands it
   back to its queue. Queued or Waking: someone was first, and nothing is
   left to do. A Sleeping task stays on the queue it slept on -- nothing
   moves one -- so the queue read here is the one it is waiting on. */
void Task::unblock()
{
    long was = run_state_.cmpxchg(RUN_QUEUED, RUN_BLOCKING);
    if (was != RUN_SLEEPING)
        return;

    if (run_state_.cmpxchg(RUN_WAKING, RUN_SLEEPING) != RUN_SLEEPING)
        return;

    woke_at_deadline_.set(0);
    wake_time_.set((long)get_boot_time().get_value());

    /* Woken by someone, recorded before the task is handed back: from
       push_wake on its CPU may run it -- and see it exit, or move it, and
       clear or change task_queue_ -- and a record after would come after the
       switch it caused. Waking, it is still this caller's alone. A
       deadline's own wakeup is recorded where the sleep list is walked
       (TaskQueue::wake_due). Who woke it is the task this runs on, if any --
       an interrupt's context has the task it landed on, and before the
       scheduler is up, none -- looked up only once the event is on. */
    if (unlikely(tp::on(tp::Id::SchedWakeup)))
    {
        Task* waker = preempt_is_on() ? Task::try_get_current_task() : nullptr;
        tp::emit_sched_wakeup(this, task_queue_->index(), false, waker, 0);
    }

    task_queue_->push_wake(this);
}

bool Task::is_blocked()
{
    long state = run_state_.get();
    return state == RUN_BLOCKING || state == RUN_SLEEPING;
}

void Task::exit()
{
    BUG_ON(this != get_current_task());

    exit_time_ = get_boot_time();

    /* Recorded while the pid is still its own: TaskTable hands the lowest
       free id to the next task started, on any CPU, and a record after the
       remove could come after that task's sched_new under the same pid */
    if (unlikely(tp::on(tp::Id::SchedExit)))
        tp::emit_sched_exit(this, CpuTable::get_instance().get_current_cpu_id());

    TaskTable::get_instance().remove(this);
    state_.set(STATE_EXITED);

    schedule();

    PANIC("Can't be here");
}

void Task::exec_callback()
{
    Task* curr = get_current_task();
    if (this != curr)
    {
        diagnose_get_current_task();
        klog(0, "exec_callback: this 0x%lX get_current_task 0x%lX rsp 0x%lX",
            (ulong)this, (ulong)curr, hal::get_sp());
        BUG_ON(true);
    }
    start_time_ = get_boot_time();
    if (stdio_ != nullptr)
        stdio_->await_parent();
    function_(ctx_);
    if (stdio_ != nullptr)
        stdio_->finish();
    exit();
}

void Task::exec(void *task)
{
    static_cast<Task *>(task)->exec_callback();
}

/* Waits that Wait has reported (get_join_report_count) */
static Atomic join_reports;

unsigned int Task::wait(ulong report_ns)
{
    const ulong start = get_boot_time().get_value();
    ulong report_at = report_ns;

    while (state_.get() != STATE_EXITED)
    {
        sleep(1 * consts::NANO_SECS_IN_MS);

        ulong waited = get_boot_time().get_value() - start;
        if (waited < report_at)
            continue;

        report_join(waited);
        report_at = waited + stdlib::min(waited, JOIN_REPORT_MAX_NS);
    }
    return exit_code();
}

long Task::get_join_report_count()
{
    return join_reports.get();
}

/* Locate, one at a time across the machine: what it leaves with each CPU it
   asks (TaskProbe) is the next asker's to reuse, and a report's lines stay
   together */
static Mutex& locate_lock()
{
    static Mutex lock;
    return lock;
}

static void task_probe_ipi(void* ctx, Context* ipi_ctx);

/* What Locate leaves with a CPU it asks whether it is running a task. One
   per CPU, made the first time that CPU is asked and kept for good: a CPU
   with interrupts off never takes the IPI, and Locate stops waiting for it,
   so the IPI queued there -- and the answer its handler writes -- has to
   outlive the call that queued it. On the asker's stack, a CPU that took
   it late would write into whatever that stack had become by then. Under
   locate_lock, but for the answer, which the handler writes before it brings
   the IPI's Completion back to 0. */
struct TaskProbe final
{
    TaskProbe()
        : ipi(task_probe_ipi, this)
        , want(nullptr)
        , found(false)
        , pc(0)
        , count(0)
        , frames{}
        , pending(false)
    {
        /* Nothing asked yet, which is the same as answered */
        ipi.completion.done();
    }

    IPITask ipi;
    Task* want;
    bool found;
    ulong pc;
    size_t count;
    ulong frames[Task::WHERE_FRAMES];
    /* Sent, and not answered when Locate stopped waiting */
    bool pending;

    static const ulong TAG = 'TPrb';
};

static TaskProbe* task_probes[MAX_CPUS];

/* The IPI, on the CPU asked: whether the task it landed on -- the one whose
   stack the handler runs on, since neither arch switches stacks for an
   interrupt taken in the kernel -- is the task wanted, and if it is, where
   it was */
static void task_probe_ipi(void* ctx, Context* ipi_ctx)
{
    auto* probe = static_cast<TaskProbe*>(ctx);
    probe->found = (Task::try_get_current_task() == probe->want);
    if (!probe->found)
        return;

    probe->pc = ipi_ctx->get_ret_rip();
    probe->count = StackTrace::capture_from_sp(ipi_ctx->get_frame_pointer(),
        ipi_ctx->get_orig_rsp(), probe->frames, stdlib::array_size(probe->frames));
}

/* Asks every other CPU running whether it is running task, and waits up to
   answer_ns for the answers. True when one was -- where says which,
   and where it was -- and when none was but some CPU did not answer: the
   task is on one of those, as far as anything can tell. False when every
   CPU answered no: it has left its CPU since it was seen on one. */
static bool locate_running(Task* task, Task::Where& where, ulong answer_ns)
{
    auto& cpus = CpuTable::get_instance();
    CpuSet ask = cpus.get_running_cpus_no_lock() & ~(CpuSet::one(cpus.get_current_cpu_id()));
    CpuSet asked;
    CpuSet silent;

    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (!ask.contains(i))
            continue;

        if (task_probes[i] == nullptr)
            task_probes[i] = mm::talloc<TaskProbe, TaskProbe::TAG>();

        TaskProbe* probe = task_probes[i];
        if (probe == nullptr)
            continue;

        if (probe->pending)
        {
            if (probe->ipi.completion.get_counter() != 0)
            {
                /* Still has not taken the one asked before */
                silent |= CpuSet::one(i);
                continue;
            }
            probe->pending = false;
        }

        probe->want = task;
        probe->found = false;
        probe->pc = 0;
        probe->count = 0;
        probe->ipi.completion.add(1);
        cpus.get_cpu(i).queue_ipi_task_async(probe->ipi);
        asked |= CpuSet::one(i);
    }

    const ulong deadline = get_boot_time().get_value() + answer_ns;
    bool found = false;

    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (!asked.contains(i))
            continue;

        TaskProbe* probe = task_probes[i];
        while (probe->ipi.completion.get_counter() != 0 &&
               get_boot_time().get_value() < deadline)
        {
            sleep(consts::NANO_SECS_IN_MS);
        }

        if (probe->ipi.completion.get_counter() != 0)
        {
            probe->pending = true;
            silent |= CpuSet::one(i);
            continue;
        }

        if (probe->found && !found)
        {
            found = true;
            where.what = Task::Where::Running;
            where.cpu = i;
            where.pc = probe->pc;
            where.count = probe->count;
            stdlib::mem_cpy(where.frames, probe->frames, probe->count * sizeof(ulong));
        }
    }

    if (found)
        return true;

    if (!silent)
        return false;

    where.what = Task::Where::Silent;
    where.silent_cpus = silent;
    return true;
}

bool Task::locate_switched(Where& where)
{
    if (stack_ptr_ == nullptr)
        return false;

    /* A seqlock's read, with the task's own switches for the sequence: what
       is read off its stack between the two looks is what its last switch
       left there only if no switch in or out came between them. Switched
       back in and still running, its State says so; switched in and out
       again, its count does. The stack stays mapped through all of it --
       the caller holds a reference, and Release frees it on the last -- and
       a stale stack pointer or frame chain is kept inside it by the bounds,
       so a look that loses the race names wrong frames and is thrown away,
       and never faults. */
    long switches = context_switches_.get();
    /* From above the guard page, which is not there to read */
    ulong base = (ulong)&stack_ptr_->stack_bottom[0];
    ulong limit = (ulong)&stack_ptr_->stack_top[0];
    ulong sp = __atomic_load_n(&rsp_, __ATOMIC_RELAXED);

    size_t count = StackTrace::capture_from(hal::task_saved_frame_pointer(sp, base, limit),
        base, limit, where.frames, WHERE_FRAMES);

    hal::smp_rmb();
    if (state_.get() != STATE_WAITING || context_switches_.get() != switches)
        return false;

    where.what = Where::Switched;
    where.blocked = is_blocked();
    where.asleep = where.blocked && sleep_until_.get() != 0;
    where.waking = (run_state_.get() == RUN_WAKING);
    where.count = count;
    return true;
}

void Task::locate_locked(Where& where, ulong answer_ns)
{
    where.what = Where::Unknown;
    where.blocked = false;
    where.asleep = false;
    where.waking = false;
    where.cpu = 0;
    where.pc = 0;
    where.silent_cpus = {};
    where.answer_ns = answer_ns;
    where.count = 0;

    if (this == try_get_current_task())
    {
        where.what = Where::Running;
        where.cpu = CpuTable::get_instance().get_current_cpu_id();
        where.count = StackTrace::capture(where.frames, WHERE_FRAMES);
        return;
    }

    for (ulong attempt = 0; attempt < LOCATE_ATTEMPTS; attempt++)
    {
        long state = state_.get();
        if (state == STATE_EXITED)
        {
            where.what = Where::Exited;
            return;
        }

        if (state == STATE_WAITING)
        {
            if (locate_switched(where))
                return;
        }
        else if (state == STATE_RUNNING)
        {
            if (locate_running(this, where, answer_ns))
                return;
        }
        else
        {
            /* Not started */
            return;
        }
    }
}

void Task::locate(Where& where, ulong answer_ns)
{
    stdlib::AutoLock lock(locate_lock());
    locate_locked(where, answer_ns);
}

void Task::Where::describe(char* buf, size_t size)
{
    char symbol[SymbolTable::DESCRIBE_MAX];

    switch (what)
    {
    case Exited:
        stdlib::sn_printf(buf, size, "exited");
        break;
    case Switched:
        stdlib::sn_printf(buf, size, "%s",
            asleep ? "asleep" : (blocked ? "blocked" :
            (waking ? "woken, and not yet back on its cpu's run list" : "runnable, waiting for a cpu")));
        break;
    case Running:
        if (pc != 0 && SymbolTable::get_instance().describe(pc, symbol, sizeof(symbol)))
            stdlib::sn_printf(buf, size, "running on cpu %lu at %s", cpu, symbol);
        else if (pc != 0)
            stdlib::sn_printf(buf, size, "running on cpu %lu at 0x%lX", cpu, pc);
        else
            stdlib::sn_printf(buf, size, "running on cpu %lu", cpu);
        break;
    case Silent:
        stdlib::sn_printf(buf, size, "on a cpu that would not answer: cpus 0x%s took no interrupt in %lu ms",
            silent_cpus.hex().data, answer_ns / consts::NANO_SECS_IN_MS);
        break;
    case Unknown:
    default:
        stdlib::sn_printf(buf, size, "not started, or never still long enough to be read");
        break;
    }
}

void Task::report_join(ulong waited_ns)
{
    join_reports.inc();

    stdlib::AutoLock lock(locate_lock());

    Where where;
    locate_locked(where, LOCATE_ANSWER_NS);

    char what[2 * SymbolTable::DESCRIBE_MAX];
    where.describe(what, sizeof(what));

    Task* waiter = try_get_current_task();
    klog(0, "join: %s (pid %lu) has waited %lu ms for %s (pid %lu) to exit, and it is %s",
        (waiter != nullptr) ? waiter->get_name() : "?",
        (waiter != nullptr) ? waiter->pid_ : INVALID_OBJECT_ID,
        waited_ns / consts::NANO_SECS_IN_MS, get_name(), pid_, what);

    auto& symtab = SymbolTable::get_instance();
    char frame[SymbolTable::DESCRIBE_MAX];
    for (size_t i = 0; i < where.count; i++)
    {
        if (symtab.describe_return(where.frames[i], frame, sizeof(frame)))
            klog(0, "join:   [%lu] 0x%lX %s", (ulong)i, where.frames[i], frame);
        else
            klog(0, "join:   [%lu] 0x%lX", (ulong)i, where.frames[i]);
    }
}

bool Task::prepare_start(Func func, void* ctx)
{
    BUG_ON(stack_ptr_ != nullptr);
    BUG_ON(function_ != nullptr);

    stack_ptr_ = mm::talloc<Stack, TAG>(this);
    if (stack_ptr_ == nullptr)
    {
        return false;
    }

    /* Before the task runs, so what survives the fill is exactly what it
       never touched. */
    stack_probe::poison(&stack_ptr_->stack_bottom[0], sizeof(stack_ptr_->stack_bottom));

    klog(TASK_LL, "task 0x%p %s stack 0x%lX top 0x%lX",
        this, name_, (ulong)stack_ptr_, (ulong)&stack_ptr_->stack_top[0]);

    if (!guard_stack())
    {
        klog(0, "task %s: the page under its stack could not be unmapped", name_);
        free_stack();
        return false;
    }

    function_ = func;
    ctx_ = ctx;
    if (!TaskTable::get_instance().insert(this, func))
    {
        function_ = nullptr;
        ctx_ = nullptr;
        free_stack();
        return false;
    }

    return true;
}

simd::Start Task::start_simd(Func func, void* ctx, hal::SimdProfile profile, CpuSet affinity)
{
    BUG_ON(simd_ != nullptr || task_queue_ != nullptr);
    auto result = simd::create(profile, affinity, simd_);
    if (result != simd::Start::Ok)
        return result;
    set_cpu_affinity(affinity);
    return start(func, ctx) ? simd::Start::Ok : simd::Start::NoMemory;
}

bool Task::start(Func func, void* ctx, ulong near_cpu)
{
    near_cpu_ = near_cpu;
    /* Where it will go, before anything is taken for it: with no CPU of its
       affinity running there is nowhere, and found out after prepare_start
       -- as it used to be -- the stack, the pid and the task table's two
       references stayed taken for good, the caller's put() of a start that
       failed never being the last. */
    auto task_queue = select_next_task_queue();
    if (task_queue == nullptr)
        return false;

    if (!prepare_start(func, ctx))
        return false;

    rsp_ = hal::build_task_frame((ulong)&stack_ptr_->stack_top[0],
        (ulong)&Task::exec, (ulong)this);

    start_time_ = get_boot_time();
    state_.set(STATE_WAITING);

    /* The first queue it lives on, recorded before the insert: from there it
       can run -- an interrupt the insert's unlock lets in may switch to it on
       this very CPU -- and a record after could come after its first
       switch, or its exit. */
    if (unlikely(tp::on(tp::Id::SchedNew)))
        tp::emit_sched_new(this, task_queue->index());
    const ulong cpu = task_queue->index();
    task_queue->insert(this);

    /* Another CPU's queue: that CPU is told. Halted with nothing to run, it
       looks at its queue again only at its next interrupt, and a task
       started there waited out a tick before its first instruction; a task
       woken there has always been announced by its waker (Event::signal).
       This CPU's own is looked at when this task next lets go of it, or at
       its next interrupt. `this` is not touched again: from the insert on
       the task may run, exit and be let go of. */
    if (cpu != CpuTable::get_instance().get_current_cpu_id())
        CpuTable::get_instance().get_cpu(cpu).send_ipi_self();
    return true;
}

bool Task::run(class TaskQueue& task_queue, Func func, void* ctx)
{
    if (!prepare_start(func, ctx))
        return false;

    start_time_ = get_boot_time();
    run_start_time_ = get_boot_time();
    switched_in_at_ = run_start_time_.get_value();
    state_.set(STATE_RUNNING);

    /* The first queue it lives on, before the insert (Task::start) */
    if (unlikely(tp::on(tp::Id::SchedNew)))
        tp::emit_sched_new(this, task_queue.index());

    task_queue.insert(this);

    /* Never returns: Run is only used for the idle/boot task bodies */
    hal::run_on_stack((ulong)&stack_ptr_->stack_top[0], function_, ctx_);
}

Task* Task::get_current_task()
{
    /* Derive the task from RSP by rounding down to STACK_SIZE boundary.
       Returns nullptr if the stack doesn't look valid (e.g. during switch_complete
       before the new stack is fully set up, or on a non-task stack).
       NOTE: no klog() calls here — Trace takes a lock which calls
       preempt_disable -> get_current_task, causing infinite recursion. */
    ulong rsp = hal::get_sp();
    struct Stack* stack_ptr = reinterpret_cast<struct Stack *>(rsp & (~(STACK_SIZE - 1)));
    if (BUG_ON(stack_ptr->magic1 != STACK_MAGIC1))
        return nullptr;

    if (BUG_ON(stack_ptr->magic2 != STACK_MAGIC2))
        return nullptr;

    if (BUG_ON(rsp < (ulong)&stack_ptr->stack_bottom[0]))
        return nullptr;

    if (BUG_ON(rsp > (ulong)&stack_ptr->stack_top[0]))
        return nullptr;

    Task* task = stack_ptr->task;
    if (BUG_ON(task->magic_ != TASK_MAGIC))
        return nullptr;

    return task;
}

Task* Task::try_get_current_task()
{
    /*
     * Same as get_current_task but without BUG_ON — returns nullptr
     * on any invalid state. Safe to call from panic context.
     */
    ulong rsp = hal::get_sp();
    struct Stack* stack_ptr = reinterpret_cast<struct Stack *>(rsp & (~(STACK_SIZE - 1)));
    if (stack_ptr->magic1 != STACK_MAGIC1 || stack_ptr->magic2 != STACK_MAGIC2)
        return nullptr;

    if (rsp < (ulong)&stack_ptr->stack_bottom[0])
        return nullptr;

    if (rsp > (ulong)&stack_ptr->stack_top[0])
        return nullptr;

    Task* task = stack_ptr->task;
    if (task == nullptr || task->magic_ != TASK_MAGIC)
        return nullptr;

    return task;
}

void Task::diagnose_get_current_task()
{
    /* Safe to call from contexts where Trace is allowed (e.g. Schedule).
       Re-checks the same conditions as get_current_task but logs the failure. */
    ulong rsp = hal::get_sp();
    struct Stack* stack_ptr = reinterpret_cast<struct Stack *>(rsp & (~(STACK_SIZE - 1)));

    klog(0, "DiagTask: rsp 0x%lX base 0x%lX", rsp, (ulong)stack_ptr);
    klog(0, "DiagTask: Magic1 0x%lX expect 0x%lX", stack_ptr->magic1, STACK_MAGIC1);
    klog(0, "DiagTask: Magic2 0x%lX expect 0x%lX", stack_ptr->magic2, STACK_MAGIC2);
    klog(0, "DiagTask: stack_bottom 0x%lX stack_top 0x%lX",
        (ulong)&stack_ptr->stack_bottom[0],
        (ulong)&stack_ptr->stack_top[0]);

    if (stack_ptr->magic1 == STACK_MAGIC1 && stack_ptr->magic2 == STACK_MAGIC2)
    {
        Task* task = stack_ptr->task;
        klog(0, "DiagTask: Task 0x%lX TASK_MAGIC 0x%lX expect 0x%lX",
            (ulong)task, task->magic_, TASK_MAGIC);
    }
}

void Task::set_name(const char *fmt, ...)
{
    stdlib::mem_set(name_, 0, sizeof(name_));

    va_list args;
    va_start(args, fmt);
    stdlib::vsn_printf(name_, stdlib::array_size(name_), fmt, args);
    va_end(args);
}

ulong Task::get_runtime_ns()
{
    stdlib::AutoLock lock(lock_);
    ulong ns = runtime_.get_value();
    if (state_.get() == STATE_RUNNING)
    {
        const ulong now = get_boot_time().get_value();
        const ulong since = run_start_time_.get_value();
        if (now > since)
            ns += now - since;
    }
    return ns;
}

void Task::update_runtime()
{
    auto now = get_boot_time();
    runtime_ += (now - run_start_time_);
    run_start_time_ = now;
}

/* Sequentially consistent: set_task_affinity interrupts the task's CPU
   after this, for a decision that is to see it */
void Task::set_cpu_affinity(CpuSet affinity)
{
    if (simd_ != nullptr && BUG_ON(!affinity || (affinity & ~simd::eligible(simd_))))
        return;
    ulong flags = affinity_lock_.lock_irq_save();
    cpu_affinity_ = affinity;
    affinity_lock_.unlock_irq_restore(flags);
}

CpuSet Task::get_cpu_affinity()
{
    ulong flags = affinity_lock_.lock_irq_save();
    CpuSet mask = cpu_affinity_;
    affinity_lock_.unlock_irq_restore(flags);
    return mask;
}

void Task::pin_to_cpu(ulong cpu)
{
    BUG_ON(cpu >= MAX_CPUS);
    set_cpu_affinity(CpuSet::one(cpu));
    flags_.set_bit(FLAG_PINNED_BIT);
}

bool Task::is_pinned()
{
    return flags_.test_bit(FLAG_PINNED_BIT);
}

/* Only a hinted task pays for checking occupancy of both threads of
   a core. Count the runnable task on its own queue for migration, but
   discount it when comparing the other work it would have to share. */
static TaskQueue* select_near(const CpuPeers& source, CpuSet allowed, TaskQueue* current)
{
    auto& cpus = CpuTable::get_instance();
    CpuSet online = cpus.get_running_cpus_no_lock();
    CpuSet busy;
    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (!online.contains(i))
            continue;
        auto& q = cpus.get_cpu(i).get_task_queue();
        if (q.get_runnable_count() > (&q == current ? 1 : 0))
            busy |= CpuSet::one(i);
    }

    QueueChoice best;
    unsigned here_rank = 0;
    long here = 0;
    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (!allowed.contains(i))
            continue;
        auto& q = cpus.get_cpu(i).get_task_queue();
        const auto* peers = cpus.peers(i);
        const bool shared = peers && (peers->threads & ~CpuSet::one(i) & busy);
        unsigned rank = QueueChoice::priority(source, i, shared);
        long load = q.get_runnable_count();
        if (&q == current)
        {
            here_rank = rank;
            here = load;
            if (load > 0)
                load--;
        }
        best.consider(i, load, q.get_task_count(), rank);
    }
    if (best.cpu == MAX_CPUS)
        return nullptr;
    auto* to = &cpus.get_cpu(best.cpu).get_task_queue();
    if (!current || !allowed.contains(current->index()))
        return to;
    if (current == to)
        return nullptr;

    /* Recover locality when a closer core becomes idle. Otherwise keep
       the usual hysteresis, including the cost of a cross-node move. */
    if (best.load == 0 && best.rank < here_rank)
        return to;
    auto& numa = Numa::get_instance();
    bool remote = numa.get_cpu_node(current->index()) != numa.get_cpu_node(best.cpu);
    long threshold = Task::MIGRATE_THRESHOLD + (remote ? Task::NUMA_MIGRATE_EXTRA : 0);
    return best.load + threshold <= here ? to : nullptr;
}

TaskQueue* Task::select_next_task_queue()
{
    /* The mirror, not the locked walk: this runs on every context switch,
       and get_running_cpus takes the table lock and then each of the CPUs'
       own locks to read one flag apiece. Nothing ever clears STATE_RUNNING,
       so the two answers agree once a CPU has published itself. */
    CpuSet affinity = get_cpu_affinity();
    CpuSet cpu_mask = CpuTable::get_instance().get_running_cpus_no_lock() & affinity;
    if (!cpu_mask)
        return nullptr;

    /* Read once: remove() clears it, and the caller may be about to. */
    class TaskQueue* current = task_queue_;
    if (near_cpu_ < MAX_CPUS)
    {
        if (const auto* source = CpuTable::get_instance().peers(near_cpu_))
            return select_near(*source, cpu_mask, current);
    }

    /* The node it is on: its queue's CPU's, or for a first placing the
       placing CPU's, where its creator or its waker runs. The lightest queue
       of that node is weighed beside the lightest of all; on a machine of one
       node they are the same queue, and this is what it always was. */
    auto& numa = Numa::get_instance();
    const bool numa_on = numa.get_node_count() > 1;
    const ulong home = numa_on ?
        numa.get_cpu_node(current != nullptr ? current->index() : CpuTable::get_instance().get_current_cpu_id()) : 0;

    class TaskQueue* best = nullptr;
    long best_load = 0;
    long best_count = 0;
    class TaskQueue* local = nullptr;
    long local_load = 0;
    long local_count = 0;

    for (ulong i = 0; i < MAX_CPUS; i++)
    {
        if (!cpu_mask.contains(i))
            continue;

        /* What could run there is what a task placed there competes with:
           tasks asleep on a CPU cost it nothing. They used to be counted
           like any other, and a CPU home to a dozen sleepers looked busier
           than one with two tasks spinning. Of two CPUs as busy, the one
           home to fewer tasks, so that new ones -- most of which sleep --
           spread out rather than all go where the first CPU is. */
        auto& cand = CpuTable::get_instance().get_cpu(i).get_task_queue();
        long load = cand.get_runnable_count();
        long count = cand.get_task_count();

        /* The queue this task is already on competes like any other. It used
           to be skipped outright, which meant every task was moved to another
           CPU on every context switch -- not balancing, just motion, and it
           threw away whatever the task had warm in that core's caches. */
        if (best == nullptr || load < best_load || (load == best_load && count < best_count))
        {
            best = &cand;
            best_load = load;
            best_count = count;
        }
        if (!numa_on || numa.get_cpu_node(i) == home)
        {
            if (local == nullptr || load < local_load || (load == local_load && count < local_count))
            {
                local = &cand;
                local_load = load;
                local_count = count;
            }
        }
    }

    if (best == nullptr)
        return nullptr;
    /* None of its node's CPUs is one its affinity allows: the others are
       all there is */
    if (local == nullptr)
    {
        local = best;
        local_load = best_load;
    }

    /* Placing a task for the first time: there is nowhere to stay -- its
       node's lightest, unless another node's is lighter still. */
    if (current == nullptr)
        return (local_load <= best_load) ? local : best;

    /* On a CPU its affinity no longer has (set_task_affinity): it goes, to
       the lightest it has, of its node unless another's is lighter, whatever
       the loads -- with the rule below a task taken off a CPU kept coming
       back to it while its own queue was the lighter one. */
    if (!(affinity.contains(current->index())))
        return (local_load <= best_load) ? local : best;

    /* This task is runnable and still counted on its own queue, so moving
       it takes one off that side and puts one on the other: a difference of
       one would only be reversed on the next switch, and the task would
       trade places forever. Move for two -- within its node; to another,
       for NUMA_MIGRATE_EXTRA more. */
    const long here = current->get_runnable_count();
    if (local != current && local_load + MIGRATE_THRESHOLD <= here)
        return local;
    if (best != local && best != current && best_load + MIGRATE_THRESHOLD + NUMA_MIGRATE_EXTRA <= here)
        return best;
    return nullptr;
}

TaskTable::TaskTable()
{
}

TaskTable::~TaskTable()
{
    for (size_t i = 0; i < stdlib::array_size(task_list_); i++)
    {
        stdlib::ListEntry task_list;

        {
            stdlib::AutoLock lock(lock_[i]);
            task_list.move_tail_list(&task_list_[i]);
        }

        while (!task_list.is_empty())
        {
            Task* task = CONTAINING_RECORD(task_list.remove_head(), Task, table_list_entry_);
            task->table_list_entry_.init();
            task->put();
        }
    }
}

bool TaskTable::insert(Task *task, Task::Func func)
{
    size_t i = stdlib::hash_ptr(task) % stdlib::array_size(task_list_);
    stdlib::AutoLock lock(lock_[i]);

    if (ModuleTable::get_instance().unloading_at(reinterpret_cast<ulong>(func)))
        return false;

    if (!task_object_table_.insert(task, task->pid_))
        return false;

    task->get();
    BUG_ON(!task->table_list_entry_.is_empty());
    task_list_[i].insert_tail(&task->table_list_entry_);

    return true;
}

void TaskTable::remove(Task *task)
{
    {
        size_t i = stdlib::hash_ptr(task) % stdlib::array_size(task_list_);

        task_object_table_.remove(task->pid_);

        stdlib::AutoLock lock(lock_[i]);

        BUG_ON(task->table_list_entry_.is_empty());
        task->table_list_entry_.remove_init();
    }

    task->put();
}

Task* TaskTable::lookup(ulong pid)
{
    return reinterpret_cast<Task*>(task_object_table_.lookup(pid));
}

size_t TaskTable::sample_cpu(CpuSample* out, size_t max)
{
    size_t n = 0;

    for (size_t i = 0; i < stdlib::array_size(task_list_) && n < max; i++)
    {
        stdlib::AutoLock lock(lock_[i]);

        size_t walked = 0;
        for (auto curr_entry = task_list_[i].flink;
            curr_entry != &task_list_[i] && n < max;
            curr_entry = curr_entry->flink)
        {
            if (++walked > MAX_TASKS_PER_LIST)
            {
                klog(0, "sample_cpu: task list %lu does not end after %lu entries",
                    (ulong)i, (ulong)MAX_TASKS_PER_LIST);
                break;
            }

            Task* task = CONTAINING_RECORD(curr_entry, Task, table_list_entry_);

            out[n].pid = task->pid_;
            out[n].runtime_ns = task->get_runtime_ns();
            stdlib::mem_cpy(out[n].name, task->get_name(), sizeof(out[n].name));
            out[n].name[sizeof(out[n].name) - 1] = '\0';
            n++;
        }
    }

    return n;
}

bool Task::entry_in(ulong lo, ulong hi)
{
    const ulong entry = reinterpret_cast<ulong>(function_);
    return entry >= lo && entry < hi;
}

size_t TaskTable::stop_running_in(ulong lo, ulong hi, Task** tasks, size_t max)
{
    size_t n = 0;
    size_t named = 0;
    for (size_t i = 0; i < stdlib::array_size(task_list_); i++)
    {
        stdlib::AutoLock lock(lock_[i]);

        size_t walked = 0;
        for (auto curr_entry = task_list_[i].flink;
            curr_entry != &task_list_[i];
            curr_entry = curr_entry->flink)
        {
            if (++walked > MAX_TASKS_PER_LIST)
            {
                klog(0, "running_in: task list %lu does not end after %lu entries",
                    (ulong)i, (ulong)MAX_TASKS_PER_LIST);
                break;
            }

            Task* task = CONTAINING_RECORD(curr_entry, Task, table_list_entry_);
            if (task->state_.get() == Task::STATE_EXITED || !task->entry_in(lo, hi))
                continue;
            if (!task->is_stopping())
            {
                task->set_stopping();
                if (named < max)
                {
                    task->get();
                    tasks[named++] = task;
                }
            }
            n++;
        }
    }

    return n;
}

/* What a module left running as it went (ModuleTable::take_down): a task
   started on code in [lo, hi) -- the module's image, about to be freed --
   whose handle it forgot, or kept in a static its exit did not empty. Its
   timers and handlers are swept (sweep_module_slots); a task went on
   running code in pages freed under it, a fault far from its cause. Each
   is said, asked to stop as kcore's own stop asks (set_stopping), and
   waited for a while: true when none is left, false when one still runs
   there -- whose image the caller then keeps rather than free. Called as
   an unload is, from a task, with no lock held. */
bool sweep_module_tasks(ulong lo, ulong hi, const char* name)
{
    /* Report a bounded number of tasks, but ask every task in each scan. */
    static const size_t ASKED_MAX = 8;
    static const ulong WAIT_NS = 10 * consts::NANO_SECS_IN_SEC;
    static const ulong POLL_NS = 10 * consts::NANO_SECS_IN_MS;

    auto& table = TaskTable::get_instance();
    const stdlib::Time deadline = get_boot_time() + stdlib::Time(WAIT_NS);

    for (;;)
    {
        Task* tasks[ASKED_MAX] = {};
        const size_t left = table.stop_running_in(lo, hi, tasks, ASKED_MAX);
        for (Task* task : tasks)
        {
            if (task == nullptr)
                break;
            klog(0, "module: %s left task %lu (%s) running: asked to stop", name, task->pid_, task->get_name());
            task->put();
        }
        if (left == 0)
            return true;
        if (get_boot_time() >= deadline)
        {
            klog(0, "module: %s still unloading: %lu tasks running after a %lu s wait",
                name, (ulong)left, WAIT_NS / consts::NANO_SECS_IN_SEC);
            return false;
        }

        sleep(POLL_NS);
    }
}

size_t TaskTable::snapshot(TaskSnapshot* out, size_t max)
{
    if (out == nullptr)
        return 0;

    size_t n = 0;
    /* A list that does not end, said once its lock is down */
    size_t runaway = stdlib::array_size(task_list_);

    for (size_t i = 0; i < stdlib::array_size(task_list_) && n < max; i++)
    {
        stdlib::AutoLock lock(lock_[i]);

        size_t walked = 0;
        for (auto curr_entry = task_list_[i].flink;
            curr_entry != &task_list_[i] && n < max;
            curr_entry = curr_entry->flink)
        {
            if (++walked > MAX_TASKS_PER_LIST)
            {
                runaway = i;
                break;
            }

            Task* task = CONTAINING_RECORD(curr_entry, Task, table_list_entry_);
            u32 flags = 0;
            if (task->flags_.test_bit(Task::FLAG_STOPPING_BIT))
                flags |= SNAPSHOT_STOPPING;
            if (task->flags_.test_bit(Task::FLAG_IDLE_BIT))
                flags |= SNAPSHOT_IDLE;
            if (task->is_blocked())
                flags |= SNAPSHOT_BLOCKED;
            if (task->flags_.test_bit(Task::FLAG_IDLING_BIT))
                flags |= SNAPSHOT_IDLING;

            out[n].pid = task->pid_;
            out[n].runtime_ns = task->get_runtime_ns();
            out[n].context_switches = (u64)task->context_switches_.get();
            out[n].state = (u32)task->state_.get();
            out[n].flags = flags;
            stdlib::mem_cpy(out[n].name, task->get_name(), sizeof(out[n].name));
            out[n].name[sizeof(out[n].name) - 1] = '\0';
            n++;
        }

        if (runaway != stdlib::array_size(task_list_))
            break;
    }

    if (runaway != stdlib::array_size(task_list_))
    {
        klog(0, "snapshot: task list %lu does not end after %lu entries",
            (ulong)runaway, (ulong)MAX_TASKS_PER_LIST);
    }
    return n;
}

ulong Task::get_stack_free()
{
    if (stack_ptr_ == nullptr)
        return 0;

    return stack_probe::untouched(&stack_ptr_->stack_bottom[0],
        sizeof(stack_ptr_->stack_bottom));
}

void TaskTable::stacks(stdlib::Printer& printer, ulong& worst_free)
{
    for (size_t i = 0; i < stdlib::array_size(task_list_); i++)
    {
        stdlib::AutoLock lock(lock_[i]);

        size_t walked = 0;
        for (auto curr_entry = task_list_[i].flink;
            curr_entry != &task_list_[i];
            curr_entry = curr_entry->flink)
        {
            if (++walked > MAX_TASKS_PER_LIST)
            {
                printer.printf("task list %lu does not end after %lu entries\n",
                    (ulong)i, (ulong)MAX_TASKS_PER_LIST);
                break;
            }

            Task* task = CONTAINING_RECORD(curr_entry, Task, table_list_entry_);
            ulong free = task->get_stack_free();
            if (free == 0)
                continue;

            printer.printf("task %lu %lu %lu %s\n", task->pid_,
                (ulong)Task::STACK_USABLE - free, (ulong)Task::STACK_USABLE, task->get_name());

            if (free < worst_free)
                worst_free = free;
        }
    }
}

void TaskTable::ps(stdlib::Printer& printer)
{
    printer.printf("pid state flags runtime ctxswitches name\n");

    for (size_t i = 0; i < stdlib::array_size(task_list_); i++)
    {
        stdlib::AutoLock lock(lock_[i]);

        size_t walked = 0;
        for (auto curr_entry = task_list_[i].flink;
            curr_entry != &task_list_[i];
            curr_entry = curr_entry->flink)
        {
            if (++walked > MAX_TASKS_PER_LIST)
            {
                printer.printf("task list %lu does not end after %lu entries\n",
                    (ulong)i, (ulong)MAX_TASKS_PER_LIST);
                klog(0, "Ps: task list %lu does not end after %lu entries",
                    (ulong)i, (ulong)MAX_TASKS_PER_LIST);
                break;
            }

            Task* task = CONTAINING_RECORD(curr_entry, Task, table_list_entry_);
            ulong flags = (ulong)task->flags_.get();
            if (task->is_blocked())
                flags |= 1UL << Task::FLAG_BLOCKED_BIT;
            stdlib::Time runtime(task->get_runtime_ns());
            printer.printf("%lu %lu 0x%lX %lu.%06lu %lu %s\n",
                task->pid_, task->state_.get(), flags, runtime.get_secs(),
                runtime.get_usecs(), task->context_switches_.get(), task->get_name());
        }
    }
}

}