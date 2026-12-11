#include "klog.h"
#include "dmesg.h"
#include "parameters.h"

#include <hal/console.h>

/* The disk log is Rust (src/crates/layers/block/src/disklog.rs). */
extern "C" {
void rust_netconsole_log(const char* line, unsigned long len);
void rust_disklog_log(const char* line);
}

namespace kernel
{

Klog::Klog()
    : level_(0)
    , console_suppressed_(false)
{
}

void Klog::set_level(int level)
{
    __atomic_store_n(&level_, level, __ATOMIC_RELAXED);
}

int Klog::get_level()
{
    return __atomic_load_n(&level_, __ATOMIC_RELAXED);
}

void Klog::set_console_suppressed(bool suppressed)
{
    __atomic_store_n(&console_suppressed_, suppressed, __ATOMIC_RELAXED);
}

bool Klog::is_console_suppressed()
{
    return __atomic_load_n(&console_suppressed_, __ATOMIC_RELAXED);
}

Klog::~Klog()
{
}

void Klog::output(const char *fmt, ...)
{
    char msg[LINE_SIZE];

    va_list args;
    va_start(args, fmt);
    int size = stdlib::vsn_printf(msg, sizeof(msg), fmt, args);
    va_end(args);

    /* A line longer than the buffer comes out truncated, with "..." where it
       was cut (vsn_printf), and is printed: dropping it lost exactly the
       reports worth reading, a Rust panic's message among them. Only a
       format string this code got wrong still returns -1, and even then
       whatever was formatted before it is printed if there is any. */
    if (size < 0 && msg[0] == '\0')
        return;
    /* Every line here ends with a newline (klog(), kernel_klog): one cut
       short ends its line still, rather than have the next run on after it
       -- as a disk image's release line once ran into the shell's prompt. */
    stdlib::end_cut_line(msg, sizeof(msg), size);

    Dmesg::get_instance().print_string(msg);

    /* Capture is a memcpy into a ring buffer -- the send happens later, on the
       netconsole task, so this stays safe in IRQ context. */
    rust_netconsole_log(msg, stdlib::str_len(msg));

    /* And to the disk area, if one was prepared. Unlike the netconsole this
       writes now, synchronously: it exists for the boot that stops before
       there is a task to drain anything. */
    rust_disklog_log(msg);

    if (!is_console_suppressed())
    {
        hal::console_write(msg);
    }
}

}