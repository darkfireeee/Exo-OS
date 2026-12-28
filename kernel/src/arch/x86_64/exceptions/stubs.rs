#![allow(unused_imports, dead_code)]
use core::concat;

// ── ASM Macros for Interrupt Stubs ───────────────────────────────────────────

macro_rules! define_exception_handler_errcode {
    ($name:ident, $rust_handler:ident) => {
        define_exception_handler_errcode!($name, $rust_handler, enter_with_kernel_lock);
    };
    ($name:ident, $rust_handler:ident, $enter:ident) => {
        core::arch::global_asm!(
            ".section .text.entry, \"ax\"",
            concat!(".global ", stringify!($name)),
            concat!(".type ", stringify!($name), ", @function"),
            concat!(stringify!($name), ":"),
            // On handler entry, the CPU pushed (from low to high):
            // [rsp+ 0] = error_code
            // [rsp+ 8] = RIP
            // [rsp+16] = CS  ← RPL bits [1:0] = ring level
            // [rsp+24] = RFLAGS
            // [rsp+32] = RSP  (if Ring 3 → Ring 0 switch)
            // [rsp+40] = SS   (if Ring 3 → Ring 0 switch)
            "test qword ptr [rsp + 16], 3", // CS & 3 != 0 ⇒ Ring 3
            "jz   6f",                      // ZF=1 ⇒ Ring 0 (kernel)
            "swapgs",
            "mov  gs:[0x50], rax", // preserve rax during CR3 switch
            "mov  rax, gs:[0x40]", // kpti_kernel_cr3
            "test rax, rax",
            "jz   3f",
            "mov  cr3, rax",
            "3:",
            "mov  rax, gs:[0x50]",
            "jmp  1f",
            // From the kernel: it may have been about to come in, or to go back, with the data (GS) or the addresses (CR3)
            // that are not its own.
            "6:",
            "push rax",
            "push rcx",
            "push rdx",
            "mov  ecx, 0xC0000101", // GS base: that of the kernel is in the upper half, that of a program never
            "rdmsr",
            "test edx, edx",
            "js   7f",
            "swapgs",
            "7:",
            "mov  rax, cr3",
            "cmp  rax, gs:[0x48]", // kpti_user_cr3
            "jne  8f",
            "mov  rax, gs:[0x40]", // kpti_kernel_cr3
            "test rax, rax",
            "jz   8f",
            "mov  cr3, rax",
            "8:",
            "pop  rdx",
            "pop  rcx",
            "pop  rax",
            "1:",
            // Save callee-saved + scratch registers
            "push rax",
            "push rbx",
            "push rcx",
            "push rdx",
            "push rsi",
            "push rdi",
            "push rbp",
            "push r8",
            "push r9",
            "push r10",
            "push r11",
            "push r12",
            "push r13",
            "push r14",
            "push r15",
            // The kernel copies forwards, whatever a program has chosen (`std`), and so does what may be interrupted in a
            // `memmove`: `iretq` puts the direction back.
            "cld",
            // ExceptionFrame* in rdi. The CPU may enter here with a stack
            // alignment differing from SysV ABI requirements; align the Rust
            // call stack without moving the frame that the handler receives.
            // Before the frame, where to go back if this work is given up: a `Landing`.
            "push 0",
            "push qword ptr gs:[0x38]",
            "push qword ptr gs:[0x30]",
            "push qword ptr gs:[0x58]",
            "push qword ptr gs:[0x60]",
            "mov  gs:[0x60], rsp",
            "mov  rdi, rsp",
            "mov  r12, rsp",
            "and  rsp, -16",
            // r13 is kept by the handler, and by any switch of task that it makes.
            concat!("call ", stringify!($enter)),
            "mov  r13d, eax",
            "lea  rdi, [r12 + 40]",
            concat!("call ", stringify!($rust_handler)),
            "test r13b, r13b",
            "jz   5f",
            "call kernel_lock_leave",
            "5:",
            "mov  rsp, r12",
            "pop  qword ptr gs:[0x60]",
            "add  rsp, 32",
            // Restore registers
            "pop  r15",
            "pop  r14",
            "pop  r13",
            "pop  r12",
            "pop  r11",
            "pop  r10",
            "pop  r9",
            "pop  r8",
            "pop  rbp",
            "pop  rdi",
            "pop  rsi",
            "pop  rdx",
            "pop  rcx",
            "pop  rbx",
            "pop  rax",
            // Pop error_code
            "add  rsp, 8",
            // After add rsp,8: [rsp+0]=RIP, [rsp+8]=CS, [rsp+16]=RFLAGS
            // Check CS RPL for exit SWAPGS
            "test qword ptr [rsp + 8], 3", // CS & 3 != 0 ⇒ return Ring 3
            "jz   2f",
            "mov  gs:[0x50], rax",
            "mov  rax, gs:[0x48]", // kpti_user_cr3
            "test rax, rax",
            "jz   4f",
            "mov  cr3, rax",
            "4:",
            "mov  rax, gs:[0x50]",
            "swapgs",
            "2:",
            "iretq",
            ".section .text",
        );
    };
}

/// Generates an exception entry stub WITHOUT error code (pushes synthetic 0)
///
/// After "push 0" (synthetic error_code), the stack layout is identical to the errcode case:
/// [rsp+ 0] = 0  (synthetic error)
/// [rsp+ 8] = RIP
/// [rsp+16] = CS  ← same offsets as errcode case
macro_rules! define_exception_handler_no_errcode {
    ($name:ident, $rust_handler:ident) => {
        define_exception_handler_no_errcode!($name, $rust_handler, enter_with_kernel_lock);
    };
    ($name:ident, $rust_handler:ident, $enter:ident) => {
        core::arch::global_asm!(
            ".section .text.entry, \"ax\"",
            concat!(".global ", stringify!($name)),
            concat!(".type ", stringify!($name), ", @function"),
            concat!(stringify!($name), ":"),
            // Push 0 as synthetic error_code
            "push 0",
            // [rsp+ 0]=0, [rsp+ 8]=RIP, [rsp+16]=CS, [rsp+24]=RFLAGS ...
            "test qword ptr [rsp + 16], 3", // CS & 3 != 0 ⇒ Ring 3
            "jz   6f",
            "swapgs",
            "mov  gs:[0x50], rax", // preserve rax during CR3 switch
            "mov  rax, gs:[0x40]", // kpti_kernel_cr3
            "test rax, rax",
            "jz   3f",
            "mov  cr3, rax",
            "3:",
            "mov  rax, gs:[0x50]",
            "jmp  1f",
            // As above.
            "6:",
            "push rax",
            "push rcx",
            "push rdx",
            "mov  ecx, 0xC0000101", // GS base: that of the kernel is in the upper half, that of a program never
            "rdmsr",
            "test edx, edx",
            "js   7f",
            "swapgs",
            "7:",
            "mov  rax, cr3",
            "cmp  rax, gs:[0x48]", // kpti_user_cr3
            "jne  8f",
            "mov  rax, gs:[0x40]", // kpti_kernel_cr3
            "test rax, rax",
            "jz   8f",
            "mov  cr3, rax",
            "8:",
            "pop  rdx",
            "pop  rcx",
            "pop  rax",
            "1:",
            "push rax",
            "push rbx",
            "push rcx",
            "push rdx",
            "push rsi",
            "push rdi",
            "push rbp",
            "push r8",
            "push r9",
            "push r10",
            "push r11",
            "push r12",
            "push r13",
            "push r14",
            "push r15",
            "cld", // as above
            // Before the frame, where to go back if this work is given up: a `Landing`.
            "push 0",
            "push qword ptr gs:[0x38]",
            "push qword ptr gs:[0x30]",
            "push qword ptr gs:[0x58]",
            "push qword ptr gs:[0x60]",
            "mov  gs:[0x60], rsp",
            "mov  rdi, rsp",
            "mov  r12, rsp",
            "and  rsp, -16",
            // r13 is kept by the handler, and by any switch of task that it makes.
            concat!("call ", stringify!($enter)),
            "mov  r13d, eax",
            "lea  rdi, [r12 + 40]",
            concat!("call ", stringify!($rust_handler)),
            "test r13b, r13b",
            "jz   5f",
            "call kernel_lock_leave",
            "5:",
            "mov  rsp, r12",
            "pop  qword ptr gs:[0x60]",
            "add  rsp, 32",
            "pop  r15",
            "pop  r14",
            "pop  r13",
            "pop  r12",
            "pop  r11",
            "pop  r10",
            "pop  r9",
            "pop  r8",
            "pop  rbp",
            "pop  rdi",
            "pop  rsi",
            "pop  rdx",
            "pop  rcx",
            "pop  rbx",
            "pop  rax",
            "add  rsp, 8",
            // After add rsp,8: [rsp+0]=RIP, [rsp+8]=CS
            "test qword ptr [rsp + 8], 3", // CS RPL bits
            "jz   2f",
            "mov  gs:[0x50], rax",
            "mov  rax, gs:[0x48]", // kpti_user_cr3
            "test rax, rax",
            "jz   4f",
            "mov  cr3, rax",
            "4:",
            "mov  rax, gs:[0x50]",
            "swapgs",
            "2:",
            "iretq",
            ".section .text",
        );
    };
}

// ASM stubs for all exceptions
define_exception_handler_no_errcode!(exc_divide_error_handler, do_divide_error, enter_after_a_fault);
define_exception_handler_no_errcode!(exc_debug_handler, do_debug);
// Nothing holds an NMI back: it can come between the entry of a system call and its `swapgs`, or its
// change of CR3. The saved CS then says "kernel" while GS and CR3 are still those of the program: this
// entry looks at the registers themselves, and puts back what it has found.
core::arch::global_asm!(
    ".section .text.entry, \"ax\"",
    ".global exc_nmi_handler",
    ".type exc_nmi_handler, @function",
    "exc_nmi_handler:",
    "push 0",
    "push rax",
    "push rbx",
    "push rcx",
    "push rdx",
    "push rsi",
    "push rdi",
    "push rbp",
    "push r8",
    "push r9",
    "push r10",
    "push r11",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "cld", // as above
    "mov  r12, rsp",
    "xor  r13d, r13d",
    "mov  ecx, {gs_base}",
    "rdmsr",
    "test edx, edx", // the data of the kernel are in the upper half, those of a program never
    "js   1f",
    "swapgs",
    "mov  r13d, 1",
    "1:",
    "mov  r14, cr3",
    "mov  r15, gs:[0x40]", // kpti_kernel_cr3, 0 if the program has the same tables
    "test r15, r15",
    "jz   2f",
    "mov  cr3, r15",
    "2:",
    "mov  rdi, rsp",
    "and  rsp, -16",
    "call do_nmi",
    "mov  rsp, r12",
    "test r15, r15",
    "jz   3f",
    "mov  cr3, r14",
    "3:",
    "test r13d, r13d",
    "jz   4f",
    "swapgs",
    "4:",
    "pop  r15",
    "pop  r14",
    "pop  r13",
    "pop  r12",
    "pop  r11",
    "pop  r10",
    "pop  r9",
    "pop  r8",
    "pop  rbp",
    "pop  rdi",
    "pop  rsi",
    "pop  rdx",
    "pop  rcx",
    "pop  rbx",
    "pop  rax",
    "add  rsp, 8",
    "iretq",
    ".section .text",
    gs_base = const crate::arch::x86_64::cpu::msr::MSR_GS_BASE,
);
define_exception_handler_no_errcode!(exc_breakpoint_handler, do_breakpoint);
define_exception_handler_no_errcode!(exc_overflow_handler, do_overflow, enter_after_a_fault);
define_exception_handler_no_errcode!(exc_bound_range_handler, do_bound_range, enter_after_a_fault);
define_exception_handler_no_errcode!(exc_invalid_opcode_handler, do_invalid_opcode, enter_after_a_fault);
define_exception_handler_no_errcode!(exc_device_not_avail_handler, do_device_not_avail, enter_after_a_fault);
define_exception_handler_errcode!(exc_double_fault_handler, do_double_fault, enter_without_kernel_lock);
define_exception_handler_errcode!(exc_invalid_tss_handler, do_invalid_tss, enter_after_a_fault);
define_exception_handler_errcode!(exc_segment_not_present_handler, do_segment_not_present, enter_after_a_fault);
define_exception_handler_errcode!(exc_stack_fault_handler, do_stack_fault, enter_after_a_fault);
define_exception_handler_errcode!(exc_general_protection_handler, do_general_protection, enter_after_a_fault);
// It takes the lock itself: most of its work does not need it.
define_exception_handler_errcode!(exc_page_fault_handler, do_page_fault, enter_without_kernel_lock);
define_exception_handler_no_errcode!(exc_x87_fp_handler, do_x87_fp, enter_after_a_fault);
define_exception_handler_errcode!(exc_alignment_check_handler, do_alignment_check, enter_after_a_fault);
define_exception_handler_no_errcode!(exc_machine_check_handler, do_machine_check, enter_without_kernel_lock);
define_exception_handler_no_errcode!(exc_simd_fp_handler, do_simd_fp, enter_after_a_fault);
define_exception_handler_no_errcode!(exc_virtualization_handler, do_virtualization, enter_after_a_fault);
define_exception_handler_errcode!(exc_ctrl_protection_handler, do_ctrl_protection, enter_after_a_fault);

// IRQ and IPI
// These take it themselves, if there is something to do.
define_exception_handler_no_errcode!(irq_timer_handler, do_irq_timer, enter_without_kernel_lock);
define_exception_handler_no_errcode!(irq_1_handler, do_irq_1);
define_exception_handler_no_errcode!(irq_2_handler, do_irq_2);
define_exception_handler_no_errcode!(irq_3_handler, do_irq_3);
define_exception_handler_no_errcode!(irq_4_handler, do_irq_4);
define_exception_handler_no_errcode!(irq_5_handler, do_irq_5);
define_exception_handler_no_errcode!(irq_6_handler, do_irq_6);
define_exception_handler_no_errcode!(irq_7_handler, do_irq_7);
define_exception_handler_no_errcode!(irq_8_handler, do_irq_8);
define_exception_handler_no_errcode!(irq_9_handler, do_irq_9);
define_exception_handler_no_errcode!(irq_10_handler, do_irq_10);
define_exception_handler_no_errcode!(irq_11_handler, do_irq_11);
define_exception_handler_no_errcode!(irq_12_handler, do_irq_12);
define_exception_handler_no_errcode!(irq_13_handler, do_irq_13);
define_exception_handler_no_errcode!(irq_14_handler, do_irq_14);
define_exception_handler_no_errcode!(irq_15_handler, do_irq_15);
define_exception_handler_no_errcode!(irq_spurious_handler, do_irq_spurious, enter_without_kernel_lock);
define_exception_handler_no_errcode!(ipi_wakeup_handler, do_ipi_wakeup, enter_without_kernel_lock);
define_exception_handler_no_errcode!(ipi_reschedule_handler, do_ipi_reschedule, enter_without_kernel_lock);
define_exception_handler_no_errcode!(ipi_tlb_shootdown_handler, do_ipi_tlb_shootdown, enter_without_kernel_lock);
define_exception_handler_no_errcode!(ipi_cpu_hotplug_handler, do_ipi_cpu_hotplug, enter_without_kernel_lock);
define_exception_handler_no_errcode!(ipi_panic_handler, do_ipi_panic, enter_without_kernel_lock);
define_exception_handler_no_errcode!(exophoenix_freeze_handler, do_exophoenix_freeze, enter_without_kernel_lock);
define_exception_handler_no_errcode!(exophoenix_pmc_handler, do_exophoenix_pmc, enter_without_kernel_lock);
define_exception_handler_no_errcode!(exophoenix_tlb_handler, do_exophoenix_tlb, enter_without_kernel_lock);
