/* Exo-OS Kernel Linker Script */
/* Target: x86_64 bare-metal (multiboot2 + UEFI) */

ENTRY(_start)

SECTIONS
{
    /* The kernel starts at 1 MB (standard multiboot physical address). It is linked where it is loaded, and
     * moves itself: see kernel/src/arch/x86_64/boot/high_half.rs. */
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
        /* What runs with the page tables of a program, on the way in and out of the kernel: the only code
         * of the kernel that these tables have (kpti_split.rs). */
        __entry_text_start = .;
        *(.text.entry)
        . = ALIGN(4K);
        __entry_text_end = .;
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

    /* ── Constants that hold addresses: they change once, when the kernel moves ── */
    . = ALIGN(4K);
    .data.rel.ro :
    {
        *(.data.rel.ro .data.rel.ro.*)
        *(.got .got.*)
        *(.got.plt .got.plt.*)
    }
    .relr.dyn : ALIGN(8)
    {
        __relr_start = .;
        *(.relr.dyn)
        __relr_end = .;
    }
    .rela.dyn : { *(.rela.dyn) }
    .dynamic : { *(.dynamic) }
    .dynsym : { *(.dynsym) }
    .gnu.hash : { *(.gnu.hash) }
    .hash : { *(.hash) }
    .dynstr : { *(.dynstr) }
    __relro_end = .;

    /* ── Initialized data ── */
    . = ALIGN(4K);
    __data_start = .;
    _data_start = .;
    .data :
    {
        /* What the start of the kernel decides once, and that nothing changes after: watched as the code is (vote.rs). */
        . = ALIGN(8);
        __settled_start = .;
        *(.data.settled)
        . = ALIGN(8);
        __settled_end = .;
        . = ALIGN(8);
        __settled_tables_start = .;
        *(.data.settled_tables)
        . = ALIGN(8);
        __settled_tables_end = .;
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
    /* The spare kernel (kernel/src/exophoenix/spare.rs): what it has stays when it takes the place of this one. */
    .spare (NOLOAD) :
    {
        *(.bss.spare)
    }
    . = ALIGN(4K);
    __empty_start = .;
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

    /* ── Numbers for the 32-bit code, that runs where the kernel is loaded ── */
    _boot_pml4_at = ABSOLUTE(_boot_pml4);
    _boot_pdpt_at = ABSOLUTE(_boot_pdpt);
    _boot_pd_at = ABSOLUTE(_boot_pd);
    _boot_pd_high_at = ABSOLUTE(_boot_pd_high);
    _boot_gdt_at = ABSOLUTE(_boot_gdt);
    _boot_gdtr_at = ABSOLUTE(_boot_gdtr);
    _mb2_saved_magic_at = ABSOLUTE(_mb2_saved_magic);
    _mb2_saved_info_at = ABSOLUTE(_mb2_saved_info);
    _exo_boot_stack_top_at = ABSOLUTE(_exo_boot_stack_top);
    _start64_at = ABSOLUTE(_start64);

    /* ── Discarded sections ── */
    /DISCARD/ :
    {
        *(.comment)
        *(.note*)
        *(.eh_frame*)
    }
}

ASSERT(__kernel_end <= 0x08000000, "ERROR: the kernel exceeds KERNEL_IMAGE_MAX_SIZE (128 MiB)");
ASSERT(SIZEOF(.rela.dyn) == 0, "ERROR: a pointer that .relr.dyn cannot name: it is not aligned, or refers to nothing in the kernel");
ASSERT(__data_end <= 0x00900000, "ERROR: .text + .rodata + .data exceed what the spare kernel has room for (IMAGE in spare.rs)");
ASSERT(__data_end <= 0x01000000, "ERROR: .text + .rodata + .data exceed SSR_PHYS_BASE (0x01000000)");
