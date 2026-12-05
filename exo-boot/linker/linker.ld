/* Exo-OS Kernel Linker Script */
/* Target: x86_64 bare-metal (multiboot2 + UEFI) */

ENTRY(_start)

SECTIONS
{
    /* The kernel starts at 1 MB (standard multiboot physical address) */
    . = 1M;

    /* ── Multiboot2 header (must be within the first 32 KiB) ── */
    .boot :
    {
        KEEP(*(.multiboot2))
        KEEP(*(.multiboot))
        KEEP(*(.text.boot))
    }

    /* ── SMP trampoline: copied to 0x6000 for APs ── */
    . = ALIGN(4K);
    .trampoline ALIGN(4K) :
    {
        __trampoline_start = .;
        KEEP(*(.trampoline))
        __trampoline_end = .;
    }

    /* ── Executable text section ── */
    . = ALIGN(4K);
    __text_start = .;
    _text_start = .;
    .text :
    {
        *(.text .text.*)
    }
    __text_end = .;
    _text_end = .;

    /* ── Read-only data ── */
    . = ALIGN(4K);
    __rodata_start = .;
    _rodata_start = .;
    .rodata :
    {
        *(.rodata .rodata.*)
    }
    __rodata_end = .;
    _rodata_end = .;

    /* ── Initialized data ── */
    . = ALIGN(4K);
    __data_start = .;
    _data_start = .;
    .data :
    {
        *(.got .got.*)
        *(.got.plt .got.plt.*)
        *(.data .data.*)
    }
    __data_end = .;
    _data_end = .;

    /* ── Reserved SSR v7 physical window at 0x0100_0000..0x0101_0000 (64 KiB) ──
     * Ensures no kernel .rodata, .data, or .bss section overlaps
     * SSR_PHYS_BASE (0x0100_0000).
     */
    . = 0x01010000;

    /* Embedded Ring1 / Kernel A payloads: loaded after SSR (excluded from .rodata hash). */
    . = ALIGN(4K);
    __boot_payloads_start = .;
    .boot_payloads :
    {
        KEEP(*(.boot_payloads .boot_payloads.*))
    }
    __boot_payloads_end = .;

    /* ── Uninitialized data ── */
    . = ALIGN(4K);
    __bss_start = .;
    _bss_start = .;
    .bss :
    {
        *(COMMON)
        *(.bss .bss.*)
    }
    __bss_end = .;
    _bss_end = .;

    /* ── BSP boot/idle stack — must remain covered by __kernel_end ── */
    . = ALIGN(4K);
    .boot_stack :
    {
        KEEP(*(.boot_stack .boot_stack.*))
    }

    /* ── Kernel end ── */
    . = ALIGN(4K);
    __kernel_end = .;

    /* ── Discarded sections ── */
    /DISCARD/ :
    {
        *(.comment)
        *(.note*)
        *(.eh_frame*)
    }
}

ASSERT(__data_end <= 0x01000000, "ERROR: .text + .rodata + .data exceed SSR_PHYS_BASE (0x01000000)");
