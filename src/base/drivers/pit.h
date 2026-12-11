#pragma once

#include <include/types.h>
#include <kernel/atomic.h>
#include <kernel/interrupt.h>
#include <hal/context.h>
#include <hal/irq_stubs.h>
#include <lib/stdlib.h>

namespace kernel
{

class Pit final : public InterruptHandler
{
public:
    static Pit& get_instance()
    {
        static Pit instance;

        return instance;
    }

    virtual void on_interrupt_register(u8 irq, u8 vector) override;
    virtual InterruptHandlerFn get_handler_fn() override;

    void interrupt(Context* ctx);

    void setup();
    void start_clock();

    stdlib::Time get_time();

    void wait(const stdlib::Time& timeout);
    void wait(ulong nano_secs);

private:
    Pit();
    ~Pit();

    Pit(const Pit& other) = delete;
    Pit(Pit&& other) = delete;
    Pit& operator=(const Pit& other) = delete;
    Pit& operator=(Pit&& other) = delete;

    void program(u32 rate);

    int int_vector_;

    /* I/O ports */
    static const u16 CHANNEL0_PORT = 0x40;
    static const u16 CHANNEL2_PORT = 0x42;
    static const u16 MODE_PORT     = 0x43;

    /* Base oscillator frequency in Hz */
    static const u32 BASE_FREQUENCY = 1193182;

    /* Millisecond resolution when PIT is the only clock. */
    static const u32 CLOCK_HZ = 1000;

    /* Mode command: channel 0, lobyte/hibyte access, mode 2 (rate generator), binary */
    static const u8 MODE_CH0_RATE_GEN = 0x34;

    Atomic ticks_ns_;
    ulong period_ns_;
    u32 interrupts_per_tick_;
    u32 remaining_;
};

}