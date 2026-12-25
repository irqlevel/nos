#pragma once

#include "event.h"
#include "mutex.h"
#include <lib/printer.h>

namespace kernel
{

/* Only the caller of Task::run_stdio touches the session. No channel lock
   is held across a callback, even when it runs another command. */
class TaskSession
{
public:
    virtual void output(const u8* data, ulong len, bool error) = 0;
    virtual long input(u8*, ulong, unsigned long long) { return -1; }
    virtual bool terminal(stdlib::TerminalInfo&) { return false; }
    virtual bool idle(ulong) { return true; }
    virtual void child(ulong) {}
    virtual void service(void*) {}
};

/* The task owns both ends until its last reference is released. Only the
   child uses this printer. Its command buffer lets a handler print with
   interrupts off. Direct stream access is for contexts that can sleep. */
class TaskStdio final : public stdlib::Printer
{
public:
    bool write_stdout(const u8* data, ulong len);
    bool write_stderr(const u8* data, ulong len);
    virtual long read_input(u8* buf, ulong len, unsigned long long timeout_ns) override;
    virtual bool terminal(stdlib::TerminalInfo& info) override;
    bool disconnected();

    /* Synchronous loan to this task's own session. The caller and its
       session must agree on the type. The child sleeps until returned. */
    bool request(void* message);

    bool buffer_output();
    virtual PRINTF_FORMAT(2, 3) void printf(const char* fmt, ...) override;
    virtual PRINTF_FORMAT(2, 0) void v_printf(const char* fmt, va_list args) override;
    virtual void print_string(const char* text) override;
    virtual void write(const char* buf, size_t len) override;
    virtual void write_error(const char* buf, size_t len) override;
    virtual void backspace() override {}

private:
    friend class Task;
    TaskStdio() = default;
    ~TaskStdio();
    TaskStdio(const TaskStdio&) = delete;
    TaskStdio& operator=(const TaskStdio&) = delete;

    void await_parent();
    void serve(TaskSession& session);
    void finish();
    bool send(const u8* data, ulong len, bool error);
    void flush();

    /* Output shares a bounded queue. Tag each chunk so a parent combining
       stderr with stdout always sees the child's write order. */
    static constexpr ulong CHUNKS = 8;
    static constexpr ulong CHUNK_SIZE = 2048;
    struct Chunk
    {
        u8 data[CHUNK_SIZE];
        ulong size;
        bool error;
    };

    Event parent_;
    Event child_;
    Mutex lock_;
    Chunk chunks_[CHUNKS];
    ulong head_ = 0;
    ulong count_ = 0;
    u8 input_[4096]{};
    ulong next_ = 0;
    ulong end_ = 0;
    ulong wanted_ = 0;
    bool eof_ = false;
    bool gone_ = false;
    bool done_ = false;
    bool has_term_ = false;
    stdlib::TerminalInfo term_{};
    void* request_ = nullptr;

    /* Only the child uses these, and only shell commands need the buffer. */
    static constexpr ulong BUFFER_SIZE = 64 * 1024;
    u8* buf_ = nullptr;
    ulong len_ = 0;
    ulong dropped_ = 0;
    unsigned long long oldest_ = 0;
};

}
