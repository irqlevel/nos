#include "pit.h"
#include <arch/x86_64/asm.h>
#include <hal/cpu.h>
#include <hal/irqchip.h>

#include <kernel/cpu.h>
#include <kernel/interrupt.h>
#include <kernel/tracepoint.h>

namespace kernel
{

Pit::Pit()
    : int_vector_(-1)
    , period_ns_(0)
    , interrupts_per_tick_(1)
    , remaining_(1)
{
}

Pit::~Pit()
{
}

void Pit::setup()
{
    program(TICK_HZ);
}

void Pit::start_clock()
{
    /* A one-shot local timer can wake a task long before the next
       scheduler tick. Give the clock its own rate even without a TSC. */
    static_assert(CLOCK_HZ % TICK_HZ == 0);
    program(CLOCK_HZ);
}

void Pit::program(u32 rate)
{
    /* BSP only, before the APs start. Keep accumulated time and change
       the period and divider together with the hardware. */
    const u16 reload = (BASE_FREQUENCY + rate / 2) / rate;
    const ulong flags = hal::irq_save();
    period_ns_ = ((ulong)reload * consts::NANO_SECS_IN_SEC + BASE_FREQUENCY / 2) / BASE_FREQUENCY;
    interrupts_per_tick_ = rate / TICK_HZ;
    remaining_ = interrupts_per_tick_;
    outb(MODE_PORT, MODE_CH0_RATE_GEN);
    outb(CHANNEL0_PORT, stdlib::low_part(reload));
    outb(CHANNEL0_PORT, stdlib::high_part(reload));
    hal::irq_restore(flags);
}

void Pit::on_interrupt_register(u8 irq, u8 vector)
{
    (void)irq;
    int_vector_ = vector;
}

InterruptHandlerFn Pit::get_handler_fn()
{
    return pit_interrupt_stub;
}

void Pit::interrupt(Context* ctx)
{
    (void)ctx;
    /* Its records (tp::Irq), the handler done as this returns */
    tp::Irq irq;
    if (unlikely(tp::Irq::on()))
        irq.begin((u32)int_vector_, tp::IrqKind::Pit);

    ticks_ns_.add((long)period_ns_);
    if (--remaining_ == 0)
    {
        remaining_ = interrupts_per_tick_;
        if (!CpuTable::get_instance().has_per_cpu_timer())
            CpuTable::get_instance().send_ipi_all();
    }
    hal::irq_eoi(int_vector_);
}

stdlib::Time Pit::get_time()
{
    return stdlib::Time((ulong)ticks_ns_.get());
}

extern "C" void pit_interrupt(Context* ctx)
{
    InterruptStats::inc(IrqPit);
    Pit::get_instance().interrupt(ctx);
}

void Pit::wait(const stdlib::Time& timeout)
{
    stdlib::Time expired = get_time() + timeout;

    while (get_time() < expired)
    {
        cpu_relax();
    }
}

void Pit::wait(ulong nano_secs)
{
    stdlib::Time timeout(nano_secs);

    wait(timeout);
}

}