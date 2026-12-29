#pragma once

#include "cpu_set.h"
#include "simd.h"

#include <lib/stdlib.h>
#include <lib/list_entry.h>
#include <lib/printer.h>

#include "atomic.h"
#include "forward.h"
#include "spin_lock.h"
#include "panic.h"
#include "object_table.h"
#include "eevdf.h"

namespace kernel
{

namespace mm
{
struct Page;
}

/* Task name buffer, shared by Task and by TaskTable::CpuSample. */
static const size_t TASK_NAME_LEN = 32;

class TaskStdio;
class TaskSession;

class Task final : public Object
{
public:

    /* 64 KB. Eight pages were enough until the kernel grew a TLS client:
       verifying a certificate chain walks candidate issuers recursively and
       goes several times deeper than anything else a task does, and a task
       stack that overflows takes the machine down with it. */
    static const ulong STACK_SIZE = 16 * consts::PAGE_SIZE;
    /* The lowest page of the block, which is no part of the stack: not
       mapped for as long as the task has the stack (guard_stack), so that a
       stack that runs out runs into a fault, there and then -- x86's double
       fault on its own stack, arm64's entry onto the CPU's overflow stack --
       and not into the block below it. It used to run on, over its own
       header and into whatever the heap had put under it, to be found out
       later, or never. A frame larger than the page can still step over
       it. */
    static const ulong STACK_GUARD_SIZE = consts::PAGE_SIZE;
    /* What a task has of the block: all of it but the guard page and the
       three words at its top */
    static const ulong STACK_USABLE = STACK_SIZE - STACK_GUARD_SIZE - 3 * sizeof(ulong);
    static const ulong STACK_MAGIC1 = 0xBCDEBCDE;
    static const ulong STACK_MAGIC2 = 0xCBDECBDE;

    static const ulong TASK_MAGIC = 0xCBDECBEF;
    /* What a task's magic is once it is destroyed: a task looked at after it
       is gone -- by whatever kept a pointer to it, such as a signal() of an
       event it waited on -- says so while its memory is not yet another's */
    static const ulong TASK_DEAD_MAGIC = 0xDEADCBEF;

    struct Stack final
    {
        Stack(Task* task)
            : task(task)
            , magic1(STACK_MAGIC1)
            , magic2(STACK_MAGIC2)
        {
        }

        ~Stack()
        {
            BUG_ON(magic1 != STACK_MAGIC1);
            BUG_ON(magic2 != STACK_MAGIC2);
            magic1 = 0;
            magic2 = 0;
            task = nullptr;
        }

        /* The task and the magics are at the block's top, above the
           stack, where the guard page below cannot be in their way: the
           block is found from any stack pointer in it, by its alignment,
           and they from the block. */
        u8 guard[STACK_GUARD_SIZE];
        u8 stack_bottom[STACK_USABLE];
        u8 stack_top[0];
        Task* task;
        ulong magic1;
        ulong magic2;

    private:
        Stack(const Stack& other) = delete;
        Stack(Stack&& other) = delete;
        Stack& operator=(const Stack& other) = delete;
        Stack& operator=(Stack&& other) = delete;
    } __attribute__((packed));

    static_assert(sizeof(Stack) == STACK_SIZE, "Invalid size");

    /* Whether addr is in the lowest page of a block of a stack's size and
       alignment -- the guard page, if the block is a task's stack. Arithmetic
       alone: nothing is read, so a fault's report may ask it of any
       address. */
    static bool in_stack_guard(ulong addr)
    {
        return (addr & (STACK_SIZE - 1)) < STACK_GUARD_SIZE;
    }

    using Func = void (*)(void *ctx);

    Task();

    /* A task named name, as it is. Not a format: a task is made through
       TAlloc, and a format handed on through a template reaches the
       constructor as a variable no compiler can check against its
       arguments -- "idle%u" was given a ulong that way, which nothing
       saw. A name to be formatted is made with sn_printf first, where the
       check is. */
    explicit Task(const char* name);

    bool run(class TaskQueue& task_queue, Func func, void* ctx);

    /* The caller services session until the child's final write, then joins.
       Returns false only before the child has started. */
    static bool run_stdio(const char* name, Func func, void* ctx, TaskSession& session, unsigned int& code);
    /* Child end, for use by this task alone. Null on an ordinary start(). */
    TaskStdio* stdio() { return stdio_; }
    /* Does this task, or any task synchronously servicing its streams,
       have this identity? The argument is compared, never dereferenced. */
    static bool in_stdio_chain(ulong id);

    static Task* get_current_task();
    static Task* try_get_current_task();
    static void diagnose_get_current_task();

    virtual void get() override;
    virtual void put() override;

    // Diagnostic snapshot. Only an owned reference keeps a task alive.
    long reference_count() { return ref_counter_.get(); }

    /* near_cpu is a preference only, immutable after publication. */
    bool start(Func func, void* ctx, ulong near_cpu = MAX_CPUS);
    simd::Start start_simd(Func func, void* ctx, hal::SimdProfile profile, CpuSet affinity);
    simd::Context* simd_context() const { return simd_; }
    ulong preferred_cpu() const { return near_cpu_; }

    /* Waits for the task to exit, and says so when that takes long: once
       report_ns have passed -- who waits, for which task, for how long, and
       where that task is (Locate) -- and again each time the wait has
       doubled, or JOIN_REPORT_MAX_NS on, whichever is sooner. It never gives
       up: a task that has not exited is still using whatever its waiter is
       about to free. A join that never ends is a stop, an unload or a
       shutdown that never ends, and one that says nothing is the worst
       outcome there is: the report is the TLB shootdown's naming of the
       CPUs that never answered, for the tasks every stop path waits on. */
    unsigned int wait(ulong report_ns = JOIN_REPORT_NS);

    /* Written only by the task itself. A task which simply returns
       succeeds. Every holder of a reference gets the same result. */
    void set_exit_code(unsigned int code) { __atomic_store_n(&exit_code_, code, __ATOMIC_RELEASE); }
    unsigned int exit_code() const { return __atomic_load_n(&exit_code_, __ATOMIC_ACQUIRE); }

    static const ulong JOIN_REPORT_NS = 10 * consts::NANO_SECS_IN_SEC;
    static const ulong JOIN_REPORT_MAX_NS = 300 * consts::NANO_SECS_IN_SEC;

    /* Waits that Wait has reported, since boot */
    static long get_join_report_count();

    static const size_t WHERE_FRAMES = 16;

    /* Where a task is, as Locate found it */
    struct Where
    {
        enum Kind : ulong
        {
            /* Not started, or never still long enough to be read */
            Unknown,
            Exited,
            /* Off every CPU: blocked, asleep, or runnable and waiting for
               one. Frames as its switch left them. */
            Switched,
            /* On Cpu, where the interrupt that asked it landed: at Pc,
               Frames from there. The asker's own task too, Pc 0. */
            Running,
            /* Not off its CPU, and silent_cpus took no interrupt in
               answer_ns to say whether it is on theirs: interrupts off
               there, which is where such a task usually is. */
            Silent,
        };

        Kind what;
        bool blocked;
        bool asleep;
        /* Woken (RUN_WAKING), and not yet put back on its queue's run list:
           a moment's state, and a task found in it for long is a wakeup
           its CPU has not taken */
        bool waking;
        ulong cpu;
        ulong pc;
        CpuSet silent_cpus;
        ulong answer_ns;
        size_t count;
        ulong frames[WHERE_FRAMES];

        /* What, in words, into buf: "asleep", "running on cpu 3 at
           Spin+0x1c", ... */
        void describe(char* buf, size_t size);
    };

    /* Where this task is, now: its return addresses, innermost first, and
       for a task on a CPU which one and where it was. A task off its CPU is
       read off its stack, and held to not having run while it was read; one
       on a CPU is asked, by an IPI to every other CPU, whose answers are
       waited for up to LOCATE_ANSWER_NS -- a CPU with interrupts off takes no
       IPI, and is named instead. From task context, since it waits; one at
       a time across the machine. */
    void locate(Where& where, ulong answer_ns = LOCATE_ANSWER_NS);

    static const ulong LOCATE_ANSWER_NS = 1 * consts::NANO_SECS_IN_SEC;

    void set_stopping();
    bool is_stopping();

    /* Whether the function the task was started on is in [lo, hi): a
       module's image, which is not to be freed under it */
    bool entry_in(ulong lo, ulong hi);

    PRINTF_FORMAT(2, 3) void set_name(const char *fmt, ...);
    /* Its name, zero past its end to TASK_NAME_LEN */
    const char* get_name()
    {
        return name_;
    }

    /* Its time on a CPU so far, the stretch it is on one now included --
       which a task that keeps its CPU, the idle task above all, has not
       been charged yet: under its lock, which every update_runtime() is
       made under */
    ulong get_runtime_ns();

    /* Bytes of this task's stack that the poison scan still finds intact --
       the part it has never reached. 0 when it has no stack yet. */
    ulong get_stack_free();

    void update_runtime();

    /* The CPUs it may run on, a bit each. The IRQ-safe lock protects all words.
       set_task_affinity changes it under a task that runs, and the
       scheduler reads it on the task's CPU at every decision and every
       move. */
    void set_cpu_affinity(CpuSet affinity);
    CpuSet get_cpu_affinity();

    /* Bound to one CPU for what it is -- that CPU's idle task, its softirq
       task, a measurement made on it (trace bench, sched probe): its
       affinity that CPU's alone, from before it starts, and nothing but the
       code that made it changes it -- set_task_affinity, the shell's
       `sched affinity`, refuses it. A task made to run where it was placed
       -- a guest's vCPU, a disk's task -- is not, and may be moved. */
    void pin_to_cpu(ulong cpu);
    bool is_pinned();

    /* How much lighter another CPU's queue has to be before a running task
       is moved to it. Two, because the task is still counted where it is.
       Not for a task on a CPU its affinity has no longer: it goes,
       whatever the loads. */
    static const long MIGRATE_THRESHOLD = 2;

    /* How much more a move to another NUMA node takes (kernel/numa.h): the
       task leaves its memory behind -- its stack, what it allocated, each
       a page from the node it ran on -- every access from then on across
       the link between the sockets, so a CPU of its own node is moved to for
       the difference above, and one of another for one more */
    static const long NUMA_MIGRATE_EXTRA = 1;

    /* The queue this task should be on: the lightest one its affinity
       allows, or nullptr to say it is already on the right one. */
    void set_idle();
    /* Back to an ordinary task: scheduled in its turn, not only when
       nothing else on its queue can run (see TaskQueue::release_idle) */
    void clear_idle();
    bool is_idle();

    /* The idle task is the last resort only while it idles -- inside
       Cpu::idle, about to halt or halted. Running anything else -- the
       boot, its self-tests, the shutdown -- it is a task like any other and
       takes its turn: it used to be the last resort whatever it ran, and a
       task the boot started on the boot CPU that never blocked kept the
       boot itself off that CPU for as long as it ran. Set and cleared by
       the idle task itself, read by its own CPU's scheduler. */
    void set_idling(bool idling);
    bool is_idling();

    /* A task that has asked not to be scheduled until someone wakes it.
       Block() is called by the task itself, immediately before the schedule()
       that switches it out; unblock() may be called from any CPU and from
       hard IRQ context. Both are locked operations on one word, run_state_,
       and take no lock: an unblock() that finds the task already off its
       CPU puts it back on its queue's run list by way of that queue's wake
       stack (TaskQueue::push_wake), which takes none either. */
    void block();
    void unblock();
    bool is_blocked();

    /* Where a task is with its queue -- run_state_'s values. Queued: it can
       run, and is on its queue's run list or on the CPU. Blocking: it has
       called Block() and is still on its CPU -- its schedule() has not taken
       it off. Sleeping: that schedule() has, and it is on no list but the
       sleep list, if it is asleep until a deadline. Waking: an unblock()
       found it Sleeping and is handing it back (TaskQueue::push_wake). Each
       move is a compare-and-swap, so of an unblock() and the schedule() that
       takes the task off, or of a deadline and an unblock(), exactly one
       wins: Blocking -> Queued is the waker's, Blocking -> Sleeping its
       CPU's, Sleeping -> Waking a waker's, Sleeping -> Queued the deadline's,
       Waking -> Queued its CPU's, as it puts it on the run list. */
    static const long RUN_QUEUED = 0;
    static const long RUN_BLOCKING = 1;
    static const long RUN_SLEEPING = 2;
    static const long RUN_WAKING = 3;

    TaskQueue* select_next_task_queue();

    static const long STATE_WAITING = 1;
    static const long STATE_RUNNING = 2;
    static const long STATE_EXITED = 3;

    static const long FLAG_STOPPING_BIT = 1;

    /* The CPU's idle task. Marked so the scheduler can treat it as the last
       resort it is, rather than as one more task to take a turn. */
    static const long FLAG_IDLE_BIT = 2;

    /* The idle task inside Cpu::idle (set_idling) */
    static const long FLAG_IDLING_BIT = 4;

    /* Shown in ps's flags while the task is blocked, as it always was; what
       says so is run_state_ */
    static const long FLAG_BLOCKED_BIT = 3;

    /* Bound to its CPU (pin_to_cpu) */
    static const long FLAG_PINNED_BIT = 5;

public:
    /* On its queue's list of every task it is home to, or the exited list */
    stdlib::ListEntry list_entry_;
    stdlib::ListEntry table_list_entry_;

    /* What its queue's EEVDF knows of it -- its weight, slice, virtual
       runtime, deadline and lag -- and its place on the queue's run list
       (Sched.Entry) while it can run and is off the CPU; and its place on
       the sleep list while asleep until a deadline. All under the queue's
       lock; set from elsewhere through set_task_nice and set_task_slice. */
    SchedEntity sched_;
    stdlib::ListEntry sleep_entry_;

    /* RUN_QUEUED, RUN_BLOCKING, RUN_SLEEPING or RUN_WAKING (above) */
    Atomic run_state_;

    /* The next on the wake stack it is on (TaskQueue::push_wake): the
       waker's to write before the push publishes it, its queue's CPU's to
       read once it has taken the stack */
    Task* wake_next_;

    /* When it went on the run list, and whether a wait that long has been
       reported (TaskQueue::check_stalls): under the queue's lock */
    ulong queued_at_;
    bool stall_reported_;

    TaskQueue* task_queue_;
    SpinLock lock_;
    Atomic preempt_disable_counter_;
    /* A reschedule that came while preempt_disable_counter_ was up: the tick's,
       or the one an IPI asks for on behalf of a task just woken. The task
       keeps the CPU, as it must, and the reschedule is made the moment the
       count is back to zero (preempt_enable), where it used to be dropped. */
    Atomic preempt_pending_;
    Atomic context_switches_;
    ulong rsp_;

    Atomic state_;
    Atomic flags_;
    /* The boot time, in nanoseconds, at which a task blocked in sleep() is
       to run again: the scheduler's walk on its CPU notices that the time
       has come (TaskQueue::SelectNext) -- the tick's walk at the latest --
       and runs it, and the task unblocks itself. 0 while it is not asleep. */
    Atomic sleep_until_;

    /* When an unblock() last took the flag down: the start of the wait for
       the CPU that SchedStats measures at the switch in. Written by the
       waker, from any CPU and any context. */
    Atomic wake_time_;

    /* 1 when the last wake was its deadline's coming (TaskQueue::wake_due),
       0 when it was someone's unblock(): what a late wakeup's report says
       of it (TaskQueue::LateWake). Written beside wake_time_. */
    Atomic woke_at_deadline_;

    /* It left the CPU able to run -- displaced, not blocked: the wait until
       it runs again is a delay, not a wakeup's (SchedStats). Under Lock. */
    bool switched_out_runnable_;

    stdlib::Time run_start_time_;
    /* When it last got a CPU, in ns since boot: set by the switch to it
       (TaskQueue::switch_to) -- by Task::run for a task that starts on its
       own stack -- and read when it next leaves, for sched_block's ran_ns.
       Not run_start_time_, which update_runtime moves on at every decision
       that leaves it the CPU. Its CPU's alone: written and read under that
       queue's lock, or before anything can find the task. */
    ulong switched_in_at_;
    /* Written under lock_ (update_runtime), and read through
       get_runtime_ns, which takes it: a read from another CPU without it
       races the scheduler's write */
    stdlib::Time runtime_;
    stdlib::Time start_time_;
    stdlib::Time exit_time_;

    Task* prev_;
    ulong magic_;
    RawSpinLock affinity_lock_;
    CpuSet cpu_affinity_;
    ulong near_cpu_ = MAX_CPUS;
    ulong pid_;

private:
    Task(const Task& other) = delete;
    Task(Task&& other) = delete;
    Task& operator=(const Task& other) = delete;
    Task& operator=(Task&& other) = delete;
    simd::Context* simd_ = nullptr;
    ~Task();

    void release();
    void exit();
    unsigned int exit_code_ = 0;
    TaskStdio* stdio_ = nullptr;
    void exec_callback();
    static void exec(void *task);

    bool prepare_start(Func func, void* ctx);

    /* Wait's report, after waited_ns */
    void report_join(ulong waited_ns);

    /* Locate, under its lock; and its case of a task off its CPU, false if
       the task ran while being read */
    void locate_locked(Where& where, ulong answer_ns);
    bool locate_switched(Where& where);

    /* Looks a task Locate finds in neither place keeps getting: off its
       CPU when asked on one, on one when read off its stack */
    static const ulong LOCATE_ATTEMPTS = 4;

    Stack* stack_ptr_;
    /* The frame behind the stack's guard page while that page is not
       mapped: put back before the block is freed (free_stack) */
    mm::Page* stack_guard_;

    /* The guard page taken out of the address space, on every CPU; false
       when it could not be */
    bool guard_stack();
    /* The stack given back to the heap, whole again */
    void free_stack();

    Func function_;
    void* ctx_;
    Atomic ref_counter_;

    char name_[TASK_NAME_LEN];

    static const ulong TAG = 'Task';
};

class TaskTable final
{
public:
    static TaskTable& get_instance()
    {
        static TaskTable instance;
        return instance;
    }

    bool insert(Task *task, Task::Func func);
    void remove(Task *task);

    Task* lookup(ulong pid);

    void ps(stdlib::Printer& printer);

    /* High-water marks of every task stack, worst free tracked in worst_free. */
    void stacks(stdlib::Printer& printer, ulong& worst_free);

    /* One task's accumulated CPU time, copied out under the bucket lock so
       the sample stays readable after the task itself is gone -- `top` takes
       two of these a moment apart and subtracts. */
    struct CpuSample
    {
        ulong pid;
        ulong runtime_ns;
        char name[TASK_NAME_LEN];
    };

    size_t sample_cpu(CpuSample* out, size_t max);

    /* A task as the management bus lists it (`system.tasks`), copied out
       under the bucket lock into the caller's array -- nothing allocated --
       as ps reads it: its state, what its flags say, its time on a CPU and
       how often it was switched to. The C ABI's, kernel_task_snapshot's:
       ffi::system::TaskInfo is its Rust */
    struct TaskSnapshot
    {
        u64 pid;
        u64 runtime_ns;
        u64 context_switches;
        /* 1 waiting, 2 running, 3 exited: Task's STATE_* */
        u32 state;
        /* SNAPSHOT_* */
        u32 flags;
        char name[TASK_NAME_LEN];
    };

    static const u32 SNAPSHOT_STOPPING = 1;
    static const u32 SNAPSHOT_IDLE = 2;
    static const u32 SNAPSHOT_BLOCKED = 4;
    static const u32 SNAPSHOT_IDLING = 8;

    size_t snapshot(TaskSnapshot* out, size_t max);

    /* Request stop for all tasks whose entry point is in the module image.
       Return the number still present and take references to up to max newly
       stopped tasks for reporting. The caller releases those references. */
    size_t stop_running_in(ulong lo, ulong hi, Task** tasks, size_t max);

private:
    TaskTable(const TaskTable& other) = delete;
    TaskTable(TaskTable&& other) = delete;
    TaskTable& operator=(const TaskTable& other) = delete;
    TaskTable& operator=(TaskTable&& other) = delete;

    TaskTable();
    ~TaskTable();

    static const size_t TASK_LIST_COUNT = 512;

    /* Ps walks each bucket holding that bucket's lock with interrupts off. A
       damaged list -- a cycle, a half-written link -- turns that walk into an
       infinite loop on a CPU nobody can interrupt, holding a lock the
       scheduler wants, and the machine stops without a panic and without a
       reset. There is no legitimate way for one of 512 buckets to hold this
       many tasks, so passing it means the list is broken; say so and stop,
       which leaves a diagnosis instead of a brick. */
    static const size_t MAX_TASKS_PER_LIST = 4096;

    SpinLock lock_[TASK_LIST_COUNT];
    stdlib::ListEntry task_list_[TASK_LIST_COUNT];

    ObjectTable task_object_table_;
};

}