// Let a timer refill the transmitter between an unlocked LSR read and
// the driver's next lock. A second FIFO written then loses those bytes.
#include "host.h"
#include <drivers/serial.h>
#include <kernel/tracepoint.h>
#include <arch/x86_64/asm.h>
#include "fuzz.h"
#include "kernel.h"

#include <string>

namespace
{

constexpr u16 COM1 = 0x3F8;
constexpr u16 STATUS = COM1 + 5;
constexpr u16 SCRATCH = COM1 + 7;
constexpr u16 IIR = COM1 + 2;
constexpr u8 TX_EMPTY = 0x20;
constexpr size_t DEPTH = 16;
size_t used;
bool inject;
bool configured;
u8 scratch;
std::string transmitted;

void reset()
{
    used = 0;
    inject = false;
    transmitted.clear();
}

void run(fuzz::Input& in)
{
    auto& uart = kernel::Serial::get_instance();
    if (!configured)
    {
        uart.start_tx_interrupt();
        configured = true;
    }
    // At least two full FIFOs remain after the first synchronous pump.
    std::string line(3 * DEPTH + in.u8(), 'a');
    for (char& c : line)
        c = static_cast<char>('a' + in.below(26));
    uart.print_string(line.c_str());
    INVARIANT(used == DEPTH, "initial pump filled %zu bytes of %zu", used, line.size());
    inject = true;
    uart.flush();
    INVARIANT(!inject, "no timer in the wait window");
    INVARIANT(transmitted == line, "serial data lost or reordered");
}

}

extern "C" void outb(u16 port, u8 data)
{
    if (port == SCRATCH)
        scratch = data;
    if (port == COM1 && configured)
    {
        INVARIANT(used < DEPTH, "write to full UART FIFO");
        used++;
        transmitted.push_back(static_cast<char>(data));
    }
}

extern "C" u8 inb(u16 port)
{
    if (port == SCRATCH)
        return scratch;
    if (port == IIR)
        return 0xC1; // FIFO present, no interrupt pending
    if (port != STATUS)
        return 0;
    if (fuzz::held_spin_locks())
        return used ? 0 : TX_EMPTY;

    // Time advances during an unlocked wait. The return value is the
    // status seen before the timer ran.
    used = 0;
    if (inject)
    {
        inject = false;
        auto& uart = kernel::Serial::get_instance();
        uart.on_tick(uart);
        INVARIANT(used == DEPTH, "timer sent %zu bytes, total %zu", used, transmitted.size());
    }
    return TX_EMPTY;
}

extern "C" void cpu_relax() {}
extern "C" void serial_interrupt_stub() {}
void kernel::InterruptStats::inc(InterruptSource) {}
namespace kernel::tp
{
u8 enabled[COUNT] = {};
void Irq::begin(u32, IrqKind) {}
void Irq::finish()
{
    fuzz::finding(__FILE__, __LINE__, "unexpected IRQ trace %u/%u pid %u stamp %llu",
        vector_, (unsigned)kind_, pid_, (unsigned long long)stamp_);
}
}

const fuzz::Target fuzz::THE_TARGET = {"serial", reset, run, 256, 2000};
