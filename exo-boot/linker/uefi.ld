/* linker/uefi.ld — UEFI PE32+ linker script for exo-boot
 *
 * Target: x86_64-unknown-uefi
 * Linker: lld-link (LLD in PE/COFF mode)
 *
 * This script is referenced via `build.rs` passing:
 *   cargo:rustc-link-arg=-T<path>/linker/uefi.ld
 *
 * For the UEFI target, lld-link automatically handles:
 *   - The PE32+ header (MZ + PE signature)
 *   - The .text, .data, .rdata, .bss sections in COFF format
 *   - The EFI_APPLICATION subsystem (subsystem = 10)
 *
 * NOTE: Unlike BIOS, the x86_64-unknown-uefi target directly produces
 * a PE32+ binary executable by UEFI firmware. No full GNU ld linker
 * script is needed — lld-link defaults are correct.
 *
 * IMPORTANT RULES (DOC10/BOOT-02..07):
 *   - Load address: decided by UEFI (AllocatePages) → not fixed here
 *   - KASLR: kernel address randomized by exo-boot, NOT the bootloader itself
 *   - ExitBootServices MUST be called before handoff
 *
 * Entry configuration passed via build.rs (or .cargo/config.toml):
 *   /entry:efi_main             — standard UEFI entry point
 *   /subsystem:efi_application  — EFI image type
 *
 * Section ordering optimized to minimize TLB pressure at boot:
 *   .text    → executable code (R-X)
 *   .rdata   → read-only data, GUID tables (R--)
 *   .data    → mutable initialized data   (RW-)
 *   .bss     → zero-initialized BSS       (RW-)
 *   .reloc   → PE relocation table (required for Secure Boot)
 */

/* For lld-link in EFI mode, this file serves primarily as documentation.
 * The real arguments are in build.rs:
 *   cargo_link_arg("/entry:efi_main");
 *   cargo_link_arg("/subsystem:efi_application,1.0");
 *
 * IMPORTANT: The .reloc section MUST be present for Secure Boot to
 * properly verify the signature. lld generates it automatically for PIE.
 */
