/* Static Linux guest test. See plans/simd.md for the recipe.
   /simd-guest legacy|avx512|amx 0|1
   Pin to one vCPU. Only CPU 0 requests tile permission. Each dot on
   stdout means another batch of exits preserved that process's pattern. */
.text
.global _start
_start:
    cmpq $3, (%rsp)
    jne bad
    mov 16(%rsp), %rbp
    mov 24(%rsp), %rax
    movzbl (%rax), %ecx
    sub $48, %ecx
    cmp $1, %ecx
    ja bad
    mov $1, %r13d
    shl %cl, %r13d
    push %r13
    mov %rsp, %rdx
    xor %edi, %edi
    mov $8, %esi
    mov $203, %eax                   /* sched_setaffinity */
    syscall
    test %rax, %rax
    jne bad
    xor %r14d, %r14d
    movzbl (%rbp), %r12d
    cmp $108, %r12d                  /* legacy */
    je vectors
    cmpb $109, 1(%rbp)               /* amx */
    jne wide
    cmp $1, %r13d
    jne wide
    mov $158, %eax                   /* arch_prctl(ARCH_REQ_XCOMP_PERM, XTILEDATA) */
    mov $0x1023, %edi
    mov $18, %esi
    syscall
    test %rax, %rax
    jne bad
    inc %r14d
    ldtilecfg cfg(%rip)
    lea ones(%rip), %rdi
    mov $64, %esi
    tileloadd (%rdi,%rsi), %tmm1
    tileloadd (%rdi,%rsi), %tmm2
    tilezero %tmm0
    tdpbssd %tmm2, %tmm1, %tmm0
wide:
    kmovw %r13d, %k7
    vpbroadcastd %r13d, %zmm31
    vpbroadcastd %r13d, %zmm0
    jmp start_loop
vectors:
    vmovd %r13d, %xmm0
    vpshufd $0, %xmm0, %xmm0
    vinsertf128 $1, %xmm0, %ymm0, %ymm0
start_loop:
    mov $128, %r15d
again:
    xor %eax, %eax
    cpuid                            /* unconditional VM exit */
    cmp $108, %r12d
    je check_ymm
    kmovw %k7, %eax
    cmp %r13d, %eax
    jne bad
    vmovdqu32 %zmm31, buf(%rip)
    vmovdqu32 %zmm0, buf+64(%rip)
    mov $32, %ecx
    jmp check
check_ymm:
    vmovdqu %ymm0, buf(%rip)
    mov $8, %ecx
check:
    lea buf(%rip), %rdi
    mov %r13d, %eax
    repe scasl
    jne bad
    test %r14d, %r14d
    jz next
    lea buf(%rip), %rdi
    mov $64, %esi
    tilestored %tmm0, (%rdi,%rsi)
    mov $64, %eax                    /* dot of 64 signed ones */
    mov $256, %ecx
    repe scasl
    jne bad
next:
    dec %r15d
    jne again
    mov $1, %eax
    mov $1, %edi
    lea dot(%rip), %rsi
    mov $1, %edx
    syscall
    cmp $1, %rax
    je start_loop
bad:
    mov $60, %eax
    mov $1, %edi
    syscall
.section .rodata
.balign 64
cfg:
    .byte 1
    .zero 15
    .short 64,64,64
    .zero 26
    .byte 16,16,16
    .zero 13
ones:
    .fill 1024,1,1
dot:
    .byte 46
.bss
.balign 64
buf:
    .skip 1024
.section .note.GNU-stack,"",@progbits
