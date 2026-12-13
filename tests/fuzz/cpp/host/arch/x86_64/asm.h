#pragma once

// Port I/O for the host UART model, including on an arm64 host.
#include <hal/cpu.h>
#include <hal/irq_stubs.h>

extern "C" u8 inb(u16 port);
extern "C" void outb(u16 port, u8 data);
