/* linker/bios.ld — BIOS MBR/GPT linker script for exo-boot
 *
 * Target: x86_64-unknown-none (or i686-unknown-none for 16-bit stage 1)
 * Linker: ld.lld (LLD in ELF mode) or GNU ld
 *
 * BIOS loading architecture:
 *
 *  [BIOS POST]
 *      │ Reads 512 bytes (MBR) from the first disk sector
 *      ↓
 *  [STAGE 1 — mbr.asm @ 0x7C00]  (max 440 usable bytes, 16-bit)
 *      │ Configures A20, locates stage 2 on disk, switches to 32-bit protected mode
 *      ↓
 *  [STAGE 2 — stage2.asm @ 0x1000]  (16-bit → 32-bit → 64-bit)
 *      │ Sets up GDT, minimal IDT, switches to 64-bit long mode
 *      │ Loads the exo-boot Rust binary into high memory
 *      ↓
 *  [EXOBOOT 64-bit Rust @ 0x100000]  (this file controls this mapping)
 *      │ Sets up identity + higher-half paging
 *      │ Reads the E820 memory map
 *      │ Loads the ELF kernel from disk
 *      ↓
 *  [KERNEL @ KASLR-randomized address]
 *
 * Physical memory layout at exo-boot → kernel handoff time:
 *
 *  0x000000 – 0x0003FF  : Real Mode IVT (preserved by BIOS)
 *  0x000400 – 0x0004FF  : BIOS Data Area
 *  0x000500 – 0x007BFF  : Free (stage 1 stack)
 *  0x007C00 – 0x007DFF  : MBR stage 1 (512 bytes)
 *  0x007E00 – 0x00FFFF  : Free (used by stage 2 for buffers)
 *  0x001000 – 0x0017FF  : Stage 2 (approx 2KB)
 *  0x080000 – 0x09FFFF  : EBDA (Extended BIOS Data Area) — DO NOT OVERWRITE
 *  0x0A0000 – 0x0BFFFF  : VGA framebuffer (MMIO)
 *  0x0C0000 – 0x0FFFFF  : BIOS ROM + Option ROMs
 *  0x100000 – ...        : High RAM — exo-boot Rust + stack + data
 */

OUTPUT_FORMAT("elf64-x86-64")
OUTPUT_ARCH(i386:x86-64)

ENTRY(_start)

/* Load address for the Rust part of exo-boot in high memory.
 * Stage 2 loads the ELF binary at this address before jumping into it. */
LOAD_ADDRESS = 0x100000;

SECTIONS
{
    /* ── Boot code and data ──────────────────────────────────────────────── */
    . = LOAD_ADDRESS;

    .text ALIGN(4096) :
    {
        /* Boot section — must be first for _start */
        KEEP(*(.text.boot))
        KEEP(*(.text.entry))
        *(.text .text.*)
    }

    .rodata ALIGN(4096) :
    {
        *(.rodata .rodata.*)
        /* Embedded font tables (font.rs) */
        *(.rodata.font)
        /* Embedded Ed25519 public key (verify.rs) */
        KEEP(*(.rodata.ed25519_pubkey))
    }

    .data ALIGN(4096) :
    {
        *(.data .data.*)
        /* Initialized data for the config parser */
        *(.data.config)
    }

    /* BSS section — zero-initialized by the boot runtime */
    .bss ALIGN(4096) :
    {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        __bss_end = .;
    }

    /* Initial stack for exo-boot (before kernel) — 16 KB */
    .boot_stack ALIGN(4096) (NOLOAD) :
    {
        __stack_bottom = .;
        . += 0x4000;   /* 16 KB */
        __stack_top = .;
    }

    /* ── Symbols exported for Rust code ──────────────────────────────────── */
    __exoboot_start  = ADDR(.text);
    __exoboot_end    = .;
    __exoboot_size   = __exoboot_end - __exoboot_start;

    /* ── Sections to discard ─────────────────────────────────────────────── */
    /DISCARD/ :
    {
        *(.comment)
        *(.note*)
        *(.eh_frame*)
        *(.debug*)
        *(.gnu.attributes)
    }
}

/* Safety assertions: the bootloader must fit within 1 MB starting at 0x100000
 * to avoid overflowing into the EBDA region during boot. */
ASSERT(. < 0x200000, "exo-boot dépasse 1MB — réduire la taille ou ajuster LOAD_ADDRESS");
ASSERT(__stack_top <= 0x300000, "Stack déborde au-delà de 3MB — impossible");
