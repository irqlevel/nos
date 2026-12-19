#pragma once

#include <lib/stdlib.h>

namespace kernel
{

/* Keep words in ascending logical CPU order on both sides of the module ABI. */
constexpr ulong MAX_CPUS = 256;

struct CpuSet
{
    static constexpr ulong WORD_BITS = sizeof(ulong) * 8;
    static constexpr ulong WORDS = MAX_CPUS / WORD_BITS;
    static_assert(WORD_BITS == 64 && MAX_CPUS % WORD_BITS == 0);

    ulong words[WORDS] = {};

    static constexpr CpuSet one(ulong cpu)
    {
        CpuSet set;
        if (cpu < MAX_CPUS)
            set.words[cpu / WORD_BITS] = 1UL << (cpu % WORD_BITS);
        return set;
    }

    constexpr bool contains(ulong cpu) const
    {
        return cpu < MAX_CPUS && (words[cpu / WORD_BITS] & (1UL << (cpu % WORD_BITS))) != 0;
    }

    constexpr explicit operator bool() const
    {
        for (auto word : words)
            if (word != 0)
                return true;
        return false;
    }

    constexpr bool operator==(const CpuSet& other) const
    {
        for (ulong i = 0; i < WORDS; i++)
            if (words[i] != other.words[i])
                return false;
        return true;
    }

    constexpr bool operator!=(const CpuSet& other) const { return !(*this == other); }

    constexpr CpuSet& operator|=(const CpuSet& other)
    {
        for (ulong i = 0; i < WORDS; i++)
            words[i] |= other.words[i];
        return *this;
    }

    constexpr CpuSet& operator&=(const CpuSet& other)
    {
        for (ulong i = 0; i < WORDS; i++)
            words[i] &= other.words[i];
        return *this;
    }

    constexpr CpuSet operator&(const CpuSet& other) const
    {
        CpuSet result = *this;
        result &= other;
        return result;
    }

    constexpr CpuSet operator~() const
    {
        CpuSet result;
        for (ulong i = 0; i < WORDS; i++)
            result.words[i] = ~words[i];
        return result;
    }

    /* Count set bits below end, including while APs are still coming up. */
    constexpr ulong count(ulong end = MAX_CPUS) const
    {
        ulong n = 0;
        for (ulong i = 0; i < WORDS && end != 0; i++)
        {
            if (end < WORD_BITS)
                return n + __builtin_popcountl(words[i] & ((1UL << end) - 1));
            n += __builtin_popcountl(words[i]);
            end -= WORD_BITS;
        }
        return n;
    }

    bool append_hex(u8 digit)
    {
        if (digit > 15 || (words[WORDS - 1] >> (WORD_BITS - 4)) != 0)
            return false;
        for (ulong i = WORDS - 1; i > 0; i--)
            words[i] = (words[i] << 4) | (words[i - 1] >> (WORD_BITS - 4));
        words[0] = (words[0] << 4) | digit;
        return true;
    }

    struct Text { char data[MAX_CPUS / 4 + 1]; };

    Text hex() const
    {
        Text text = {};
        ulong len = 0;
        for (ulong pos = MAX_CPUS; pos != 0; )
        {
            pos -= 4;
            ulong digit = (words[pos / WORD_BITS] >> (pos % WORD_BITS)) & 15;
            if (len != 0 || digit != 0 || pos == 0)
                text.data[len++] = "0123456789ABCDEF"[digit];
        }
        return text;
    }
};

}
