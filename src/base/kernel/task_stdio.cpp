#include "task_stdio.h"
#include "task.h"
#include "preempt.h"
#include "time.h"
#include <mm/new.h>

namespace kernel
{

static constexpr ulong TEND_NS = 10 * consts::NANO_SECS_IN_MS;
static constexpr ulong IDLE_MS = 1;

bool Task::run_stdio(const char* name, Func func, void* ctx, TaskSession& session, unsigned int& code)
{
    auto* task = mm::talloc<Task, 'stio'>(name);
    if (task == nullptr)
        return false;
    task->stdio_ = new (mm::NO_THROW) TaskStdio;
    if (task->stdio_ == nullptr || !task->start(func, ctx))
    {
        task->put();
        return false;
    }

    /* The SSH server has to know its own command before it can call
       sshd stop, which would otherwise wait for itself. */
    session.child(reinterpret_cast<ulong>(task));
    task->stdio_->serve(session);
    code = task->wait();
    session.child(0);
    task->put();
    return true;
}

TaskStdio::~TaskStdio()
{
    if (buf_ != nullptr)
        mm::free(buf_);
}

void TaskStdio::await_parent()
{
    child_.wait();
}

void TaskStdio::serve(TaskSession& session)
{
    stdlib::TerminalInfo term{};
    bool known = session.terminal(term);
    {
        stdlib::AutoLock guard(lock_);
        term_ = term;
        has_term_ = known;
    }
    child_.signal();

    bool open = true;
    for (;;)
    {
        u8 bytes[CHUNK_SIZE];
        ulong len = 0;
        bool error = false;
        ulong wanted;
        void* message;
        {
            stdlib::AutoLock guard(lock_);
            if (count_ != 0)
            {
                const auto& chunk = chunks_[head_];
                len = chunk.size;
                error = chunk.error;
                stdlib::mem_cpy(bytes, chunk.data, len);
                head_ = (head_ + 1) % CHUNKS;
                count_--;
            }
            else if (done_)
                return;
            wanted = wanted_;
            message = request_;
        }

        if (len != 0)
        {
            child_.signal();
            if (open)
            {
                session.output(bytes, len, error);
                /* A failed writer must also wake a producer which never
                   stops writing long enough for an idle timeout. */
                if (!session.idle(0))
                {
                    open = false;
                    {
                        stdlib::AutoLock guard(lock_);
                        gone_ = true;
                        has_term_ = false;
                    }
                    child_.signal();
                }
            }
            continue;
        }
        if (!open)
        {
            parent_.wait();
            continue;
        }
        if (message != nullptr)
        {
            session.service(message);
            {
                stdlib::AutoLock guard(lock_);
                request_ = nullptr;
            }
            child_.signal();
            continue;
        }
        if (wanted != 0)
        {
            /* The child requests more only after consuming the previous
               input. Keep the session's read outside the lock. */
            const long n = session.input(input_, wanted, TEND_NS);
            known = session.terminal(term);
            {
                stdlib::AutoLock guard(lock_);
                term_ = term;
                has_term_ = known;
                if (n != 0)
                {
                    wanted_ = 0;
                    eof_ = n < 0;
                    next_ = 0;
                    end_ = eof_ ? 0 : stdlib::min(static_cast<ulong>(n), wanted);
                }
            }
            if (n != 0)
                child_.signal();
            continue;
        }
        if (parent_.wait_for(TEND_NS))
            continue;

        open = session.idle(IDLE_MS);
        if (open)
            known = session.terminal(term);
        {
            stdlib::AutoLock guard(lock_);
            term_ = term;
            has_term_ = open && known;
            gone_ = !open;
        }
        if (!open)
            child_.signal();
    }
}

bool TaskStdio::send(const u8* data, ulong len, bool error)
{
    while (len != 0)
    {
        ulong n = 0;
        {
            stdlib::AutoLock guard(lock_);
            if (gone_)
                return false;
            Chunk* last = count_ == 0 ? nullptr : &chunks_[(head_ + count_ - 1) % CHUNKS];
            if (last == nullptr || last->error != error || last->size == CHUNK_SIZE)
            {
                last = nullptr;
                if (count_ < CHUNKS)
                {
                    last = &chunks_[(head_ + count_) % CHUNKS];
                    count_++;
                    last->size = 0;
                    last->error = error;
                }
            }
            if (last != nullptr)
            {
                n = stdlib::min(len, CHUNK_SIZE - last->size);
                stdlib::mem_cpy(last->data + last->size, data, n);
                last->size += n;
            }
        }
        if (n == 0)
        {
            child_.wait();
            continue;
        }
        parent_.signal();
        data += n;
        len -= n;
    }
    return true;
}

bool TaskStdio::write_stdout(const u8* data, ulong len)
{
    if (!preempt_can_block())
        return false;
    flush();
    return send(data, len, false);
}

bool TaskStdio::write_stderr(const u8* data, ulong len)
{
    if (!preempt_can_block())
        return false;
    flush();
    return send(data, len, true);
}

long TaskStdio::read_input(u8* buf, ulong len, unsigned long long timeout_ns)
{
    if (!preempt_can_block() || buf == nullptr)
        return -1;
    flush();
    const auto start = get_boot_time().get_value();
    for (;;)
    {
        unsigned long long elapsed;
        {
            stdlib::AutoLock guard(lock_);
            if (next_ != end_)
            {
                const ulong n = stdlib::min(len, end_ - next_);
                stdlib::mem_cpy(buf, input_ + next_, n);
                next_ += n;
                return static_cast<long>(n);
            }
            if (eof_ || gone_)
                return -1;
            elapsed = get_boot_time().get_value() - start;
            if (elapsed >= timeout_ns || len == 0)
            {
                wanted_ = 0;
                return 0;
            }
            wanted_ = stdlib::min(len, static_cast<ulong>(sizeof(input_)));
        }
        parent_.signal();
        child_.wait_for(stdlib::min(timeout_ns - elapsed, static_cast<unsigned long long>(TEND_NS)));
    }
}

bool TaskStdio::terminal(stdlib::TerminalInfo& info)
{
    if (!preempt_can_block())
        return false;
    stdlib::AutoLock guard(lock_);
    if (has_term_)
        info = term_;
    return has_term_;
}

bool TaskStdio::disconnected()
{
    stdlib::AutoLock guard(lock_);
    return gone_;
}

bool TaskStdio::request(void* message)
{
    if (!preempt_can_block() || message == nullptr)
        return false;
    flush();
    {
        stdlib::AutoLock guard(lock_);
        if (gone_)
            return false;
        request_ = message;
    }
    parent_.signal();
    for (;;)
    {
        {
            stdlib::AutoLock guard(lock_);
            if (request_ == nullptr)
                return true;
            if (gone_)
            {
                request_ = nullptr;
                return false;
            }
        }
        child_.wait();
    }
}

/* Handlers such as ps print while holding a spinlock. Allocate once
   before command lookup, and send only where sleeping is allowed. */
bool TaskStdio::buffer_output()
{
    if (buf_ == nullptr)
        buf_ = static_cast<u8*>(mm::alloc(BUFFER_SIZE, 'stio'));
    return buf_ != nullptr;
}

void TaskStdio::printf(const char* fmt, ...)
{
    va_list args;
    va_start(args, fmt);
    v_printf(fmt, args);
    va_end(args);
}

void TaskStdio::v_printf(const char* fmt, va_list args)
{
    char text[512];
    if (stdlib::vsn_printf(text, sizeof(text), fmt, args) >= 0)
        print_string(text);
}

void TaskStdio::print_string(const char* s)
{
    if (s != nullptr)
        write(s, stdlib::str_len(s));
}

void TaskStdio::write(const char* buf, size_t len)
{
    const auto* data = reinterpret_cast<const u8*>(buf);
    if (buf_ == nullptr)
    {
        if (!write_stdout(data, len))
            dropped_ += len;
        return;
    }
    bool line_end = false;
    for (ulong i = 0; i < len; ++i)
    {
        if (len_ == BUFFER_SIZE)
        {
            if (!preempt_can_block())
            {
                dropped_ += len - i;
                return;
            }
            flush();
        }
        if (len_ == 0)
            oldest_ = get_boot_time().get_value();
        buf_[len_++] = data[i];
        if (data[i] == '\n' || data[i] == '\r')
            line_end = true;
    }
    static constexpr ulong FLUSH_NS = 50 * consts::NANO_SECS_IN_MS;
    if (line_end && get_boot_time().get_value() - oldest_ >= FLUSH_NS && preempt_can_block())
        flush();
}

void TaskStdio::write_error(const char* buf, size_t len)
{
    if (!write_stderr(reinterpret_cast<const u8*>(buf), len))
        dropped_ += len;
}

void TaskStdio::flush()
{
    if (len_ != 0)
    {
        send(buf_, len_, false);
        len_ = 0;
    }
}

void TaskStdio::finish()
{
    flush();
    if (dropped_ != 0)
    {
        char note[128];
        stdlib::sn_printf(note, sizeof(note),
            "\n[%lu bytes of output dropped: printed with a lock held, past the %lu that can wait]\n",
            dropped_, BUFFER_SIZE);
        send(reinterpret_cast<const u8*>(note), stdlib::str_len(note), true);
    }
    {
        stdlib::AutoLock guard(lock_);
        done_ = true;
    }
    parent_.signal();
}

}
