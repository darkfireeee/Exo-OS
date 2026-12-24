//! main.rs — Entry point for the Exo-OS bootloader.
//!
//! THIS FILE is the pivot between the two boot paths:
//!   - UEFI  (x86_64-unknown-uefi)   `efi_main()` called by the firmware
//!   - BIOS  (x86_64-unknown-none)   `exoboot_main_bios()` called by stage2.asm
//!
//! UEFI initialization sequence (DOC10/BOOT-*):
//!   1.  Initialize uefi-services (allocator, minimal logger)
//!   2.  Read exo-boot.cfg via EFI_FILE_PROTOCOL (FAT32/ESP)
//!   3.  Initialize the GOP framebuffer (display logo + progress bar)
//!   5.  Load and verify the Ed25519 signature of the ELF kernel
//!   6.  Collect 64 bytes of entropy via EFI_RNG_PROTOCOL (KASLR + CSPRNG)
//!   7.  Parse and check the ELF, claim its load address
//!   8.  Allocate BootInfo and construct the initial page tables
//!   9.  Construct BootInfo (formal bootloader-kernel contract, RULE BOOT-03)
//!  10.  ExitBootServices — POINT OF NO RETURN (RULE BOOT-06)
//!  11.  Convert the final memory map
//!  12.  Leave the firmware's GDT and page tables, load the kernel, jump to _start_uefi

#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::missing_safety_doc)]

//  Modules

pub mod bios;
pub mod config;
pub mod display;
// Real GPT/MBR parsing (shared parser `exo-partition`) — UEFI path only
// (real Block I/O + allocator). Locates ExoFS partitions by type-GUID.
#[cfg(feature = "uefi-boot")]
pub mod disk;
pub mod kernel_loader;
pub mod memory;
// Panic handler: in UEFI mode, uefi_services provides it.
// This module is compiled in both cases for display utility functions.
pub mod panic;

#[cfg(feature = "uefi-boot")]
extern crate alloc;

#[cfg(feature = "uefi-boot")]
pub mod uefi;

//  UEFI PATH

#[cfg(feature = "uefi-boot")]
use ::uefi::entry;
#[cfg(feature = "uefi-boot")]
use ::uefi::{Handle, Status};
#[cfg(feature = "uefi-boot")]
use ::uefi::table::{Boot, SystemTable};

/// UEFI entry point — signature mandated by the UEFI 2.x spec.
#[cfg(feature = "uefi-boot")]
#[entry]
fn efi_main(
    image_handle: Handle,
    mut system_table: SystemTable<Boot>,
) -> Status {
    // Step 1: Initialize uefi-services (global allocator + ConOut logger)
    uefi_services::init(&mut system_table).expect("uefi-services init impossible");

    let boot_services = system_table.boot_services();

    // Step 2: Configuration
    let cfg = config::load_config_uefi(boot_services, image_handle);
    if cfg.serial_debug {
        display::enable_serial();
    }

    // Step 3: GOP Framebuffer
    let framebuffer = uefi::protocols::graphics::init_gop(boot_services)
        .unwrap_or_else(|_| display::framebuffer::Framebuffer::absent());
    display::init_display_from_gop(
        framebuffer.phys_addr, framebuffer.width, framebuffer.height,
        framebuffer.stride, framebuffer.format, framebuffer.size_bytes,
    );
    boot_println!("Exo-Boot v0.1.0  UEFI {}x{}", framebuffer.width, framebuffer.height);

    // Step 3b: GPT diagnostic (NON-fatal). Locates ExoFS partitions by
    // type-GUID via the SHARED `exo-partition` parser (same code as the kernel),
    // over read-only EFI_BLOCK_IO.
    let discovered_layout = disk::gpt::scan_boot_disk(boot_services, image_handle);
    match discovered_layout {
        Some(layout) => boot_println!(
            "GPT: ESP@{:?} ExoFS-ROOT@{:?} ({} sect) ExoFS-DATA@{:?}",
            layout.esp_lba,
            layout.root_lba,
            layout.root_sectors,
            layout.data_lba
        ),
        None => boot_println!("GPT: pas de partition ExoFS reconnue (boot via ESP/FAT)"),
    }

    // Step 3c: The kernel cannot read a USB stick: its root volume goes to memory.
    let root_in_memory = discovered_layout.filter(|layout| layout.is_usb).and_then(|layout| {
        boot_println!("Demarrage depuis une cle USB: chargement de la racine en memoire...");
        disk::gpt::load_root(boot_services, image_handle, &layout)
            .inspect_err(|why| boot_println!("AVERTISSEMENT: {}", why))
            .ok()
    });

    // Step 5: Load kernel + verify signature (RULE BOOT-02)
    let kernel_data = uefi::protocols::file::load_file(
        boot_services, image_handle, cfg.kernel_path.as_str(),
    ).expect("Impossible de charger le kernel depuis l'ESP");
    boot_println!("Kernel: {} bytes", kernel_data.len());

    // RULE BOOT-02 — FAIL-CLOSED kernel signature verification (exo-verity).
    // Policy = secure_boot_required (config) OR UEFI Secure Boot enforcing.
    //   Verified   → OK; Tampered → ALWAYS rejected; Unsigned/NoVerifierKey →
    //   rejected if strict, otherwise warning (dev). Ed25519 crypto verification +
    //   verify_strict ALWAYS runs (no more fail-open stub).
    let uefi_sb_enforcing =
        uefi::secure_boot::query_secure_boot_status(&system_table).is_enforcing();
    let boot_warning = kernel_loader::verify::enforce_or_panic(
        kernel_data.as_bytes(),
        cfg.secure_boot_required,
        uefi_sb_enforcing,
    );
    match boot_warning {
        None => boot_println!("Signature kernel: verifiee (Ed25519)"),
        Some(warn) => boot_println!("AVERTISSEMENT: {}", warn),
    }
    let security_version = kernel_loader::verify::security_version(kernel_data.as_bytes());
    if let Some(version) = security_version {
        match uefi::nvram::refuse_older_kernel(&system_table, version) {
            Ok(None) => boot_println!("Version de securite du noyau: {}", version),
            Ok(Some(warn)) => boot_println!("AVERTISSEMENT: {}", warn),
            Err(known) => panic!(
                "BOOT-02 : noyau trop ancien (version de securite {version}, deja vue : {known}) — demarrage REFUSE"
            ),
        }
    }
    boot_println!("Secure Boot UEFI: {}", if uefi_sb_enforcing { "actif" } else { "inactif" });

    // Step 6: Entropy (RULE BOOT-05: 64 bytes)
    let entropy = uefi::protocols::rng::collect_entropy(boot_services, 64)
        .expect("EFI_RNG_PROTOCOL indisponible");

    // Step 7: choose the load address and check the image. Nothing may fail after step 10.
    let kernel_phys_dest = {
        use ::uefi::table::boot::{AllocateType, MemoryType};
        let elf = kernel_loader::elf::ElfKernel::parse(kernel_data.as_bytes())
            .expect("Kernel ELF64 invalide");
        if elf.is_pie {
            let load_pages = ((elf.load_size() + 0xFFF) / 0x1000 + 1) as usize;
            let kaslr_alloc = if cfg.kaslr_enabled {
                let (kaslr_phys, _) = kernel_loader::compute_kaslr_base(&entropy);
                boot_services
                    .allocate_pages(
                        AllocateType::Address(kaslr_phys),
                        MemoryType::LOADER_DATA,
                        load_pages,
                    )
                    .ok()
            } else {
                None
            };
            kaslr_alloc.unwrap_or_else(|| {
                boot_services
                    .allocate_pages(
                        AllocateType::MaxAddress(memory::IDENTITY_MAP_END),
                        MemoryType::LOADER_DATA,
                        load_pages,
                    )
                    .expect("Impossible d'allouer la mémoire kernel")
            })
        } else {
            // Linked at a fixed physical address: it runs there or not at all.
            let base = elf.preferred_load_address();
            let end = base + elf.load_size();
            uefi::services::claim_fixed_range(boot_services, base, end)
                .unwrap_or_else(|e| panic!("Adresse du noyau indisponible : {e}"));
            assert!(
                !(base..end).contains(&stack_pointer()),
                "La pile du firmware occupe l'adresse du noyau"
            );
            base
        }
    };
    assert!(
        stack_pointer() < memory::IDENTITY_MAP_END && (efi_main as *const () as u64) < memory::IDENTITY_MAP_END,
        "exo-boot charge au-dela de 4 Gio"
    );

    let params = kernel_loader::KernelLoadParams {
        elf_data:      kernel_data.as_bytes(),
        elf_phys_addr: kernel_data.phys_addr(),
        entropy,
        kaslr_enabled: cfg.kaslr_enabled,
        secure_boot:   uefi_sb_enforcing,
    };
    let prepared = kernel_loader::prepare_kernel(&params, kernel_phys_dest)
        .unwrap_or_else(|e| panic!("Noyau refuse : {e}"));
    boot_println!("Noyau pret, chargement a {:#x}", kernel_phys_dest);

    // Step 8: Page tables and BootInfo, in memory of their own: the kernel keeps using both.
    let page_table_pool = memory::paging::allocate_page_table_pool(boot_services)
        .expect("Impossible d'allouer le pool de tables de pages");
    let page_tables = memory::paging::setup_kernel_page_tables(page_table_pool)
        .expect("Impossible de construire les tables de pages");
    let boot_info_size = core::mem::size_of::<kernel_loader::handoff::BootInfo>();
    let boot_info_phys = boot_services
        .allocate_pages(
            ::uefi::table::boot::AllocateType::MaxAddress(memory::IDENTITY_MAP_END),
            ::uefi::table::boot::MemoryType::LOADER_DATA,
            boot_info_size.div_ceil(memory::PAGE_SIZE),
        )
        .expect("Impossible d'allouer BootInfo");

    // Find ACPI RSDP BEFORE ExitBootServices (SystemTable still valid)
    let acpi_rsdp_val = memory::regions::find_acpi_rsdp_uefi(&system_table).unwrap_or(0);

    // Step 9: Build BootInfo
    // SAFETY: page-aligned memory of the right size, just allocated for this structure only.
    let boot_info_ref = unsafe {
        let ptr = boot_info_phys as *mut kernel_loader::handoff::BootInfo;
        ptr.write(kernel_loader::handoff::BootInfo::new());
        &mut *ptr
    };
    boot_info_ref.framebuffer          = display::get_boot_info_framebuffer();
    boot_info_ref.acpi_rsdp            = acpi_rsdp_val;
    boot_info_ref.entropy              = entropy;
    boot_info_ref.kernel_elf_phys      = params.elf_phys_addr;
    boot_info_ref.kernel_elf_size      = kernel_data.len() as u64;
    boot_info_ref.boot_flags = {
        use kernel_loader::handoff::boot_flags::*;
        let mut flags = UEFI_BOOT;
        if cfg.kaslr_enabled                       { flags |= KASLR_ENABLED; }
        if uefi_sb_enforcing                       { flags |= SECURE_BOOT_ACTIVE; }
        if boot_warning.is_none()                  { flags |= KERNEL_VERIFIED; }
        if boot_info_ref.framebuffer.is_present()  { flags |= FRAMEBUFFER_PRESENT; }
        if boot_info_ref.acpi_rsdp != 0            { flags |= ACPI2_PRESENT; }
        flags
    };
    if let (Some(version), true) = (security_version, cfg.secure_boot_required || uefi_sb_enforcing) {
        boot_info_ref.system_key = kernel_loader::signing_key::KERNEL_SIGNING_PUBLIC_KEY;
        boot_info_ref.security_version = version;
    }
    if let Some(layout) = discovered_layout {
        if let Some(root_lba) = layout.root_lba {
            boot_info_ref.exofs_root_lba = root_lba;
            boot_info_ref.exofs_root_sectors = layout.root_sectors;
            boot_info_ref.boot_from_usb = layout.is_usb.into();
        }
        if let Some(data_lba) = layout.data_lba {
            boot_info_ref.exofs_data_lba = data_lba;
            boot_info_ref.exofs_data_sectors = layout.data_sectors;
        }
    }
    let (root_phys, root_size) = root_in_memory.unwrap_or((0, 0));
    if root_size != 0 {
        boot_info_ref.exofs_root_phys = root_phys;
        // In memory, sectors have 512 bytes, whatever those of the stick are.
        boot_info_ref.exofs_root_sectors = root_size / 512;
    }
    boot_println!("Demarrage du noyau...");

    // Step 10: ExitBootServices — POINT OF NO RETURN (RULE BOOT-06)
    let (_runtime_st, uefi_map) =
        system_table.exit_boot_services(::uefi::table::boot::MemoryType::LOADER_DATA);
    crate::uefi::exit::mark_boot_services_exited();

    // Step 11: The final memory map. Loader memory is free for the kernel, except what it uses.
    let mut mem_map = memory::map::convert_uefi_memory_map(&uefi_map)
        .expect("Carte mémoire UEFI trop longue");
    for (base, size, kind) in [
        (page_tables.pool_phys, page_tables.pool_size as u64, memory::MemoryKind::PageTables),
        (boot_info_phys, boot_info_size as u64, memory::MemoryKind::PageTables),
        (root_phys, root_size, memory::MemoryKind::Reserved),
    ] {
        if size != 0 {
            mem_map.reserve(base, size, kind).expect("Carte mémoire trop longue");
        }
    }
    boot_info_ref.set_memory_regions(mem_map.regions_slice());

    // Step 12: Load the kernel and jump into it — never returns
    // SAFETY: boot services are gone; stack and image were checked to be below 4 GiB and outside
    // the load range, which holds nothing else that is still needed.
    unsafe {
        kernel_loader::handoff::leave_firmware_environment(&page_tables);
        let kernel = prepared.load().expect("Chargement du noyau");
        boot_info_ref.kernel_physical_base = kernel.phys_base;
        boot_info_ref.kernel_entry_offset = kernel.entry_offset;
        boot_info_ref.record_tsc();
        kernel_loader::handoff::handoff_to_kernel(boot_info_ref, kernel.handoff64_phys)
    }
}

/// Address in the current stack.
#[cfg(feature = "uefi-boot")]
#[inline(always)]
fn stack_pointer() -> u64 {
    let rsp: u64;
    // SAFETY: only reads a register.
    unsafe { core::arch::asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack, preserves_flags)) };
    rsp
}

//  BIOS PATH

/// BIOS entry point — called by stage2.asm after switching to long mode.
///
/// # Safety
/// Stack, GDT, and execution mode are guaranteed by stage2.asm.
#[cfg(feature = "bios-boot")]
#[no_mangle]
pub unsafe extern "C" fn exoboot_main_bios(
    e820_buffer_addr: u64,
    e820_entry_count: u32,
) -> ! {
    // `write_str` / `write!` on VgaWriter require the `fmt::Write` trait in scope.
    use core::fmt::Write as _;

    let cfg = config::load_config_bios();

    let mut vga = bios::vga::VgaWriter::new(bios::vga::Color::White, bios::vga::Color::Black);
    let _ = vga.write_str("Exo-Boot [BIOS] v0.1.0\n");

    let mem_map = memory::map::collect_bios_memory_map(e820_buffer_addr, e820_entry_count)
        .expect("Carte mémoire E820 invalide");

    // The ELF kernel was loaded by stage2.asm into shadow memory at 2 MiB.
    // Read directly from this physical region.
    const STAGE2_DISK_SHADOW_BASE: u64 = 0x0020_0000; // 2 MiB
    const KERNEL_MAX_BYTES: usize = 64 * 1024 * 1024; // 64 MiB
    // SAFETY: stage2.asm guarantees that the kernel data is present here.
    let kernel_data: &[u8] = unsafe {
        core::slice::from_raw_parts(STAGE2_DISK_SHADOW_BASE as *const u8, KERNEL_MAX_BYTES)
    };

    // RULE BOOT-02 — FAIL-CLOSED kernel signature verification (exo-verity).
    // No UEFI Secure Boot on BIOS → enforcing driven by secure_boot_required.
    // Tampered → ALWAYS rejected; Unsigned → rejected if required, otherwise warning.
    match kernel_loader::verify::enforce_or_panic(kernel_data, cfg.secure_boot_required, false) {
        None => {
            let _ = vga.write_str("Signature kernel: verifiee (Ed25519)\n");
        }
        Some(warn) => {
            let _ = vga.write_str("AVERTISSEMENT: ");
            let _ = vga.write_str(warn);
            let _ = vga.write_str("\n");
        }
    }

    let entropy = bios::collect_entropy_bios();

    let bios_params = kernel_loader::KernelLoadParams {
        elf_data:      kernel_data,
        elf_phys_addr: STAGE2_DISK_SHADOW_BASE,
        entropy,
        kaslr_enabled: cfg.kaslr_enabled,
        secure_boot:   cfg.secure_boot_required,
    };

    // SAFETY: `prepare_kernel` refuses a load range that covers the file; stage2.asm keeps the
    // stack and this program below 1 MiB.
    let load_result = kernel_loader::prepare_kernel(&bios_params, 0x100_000)
        .and_then(|kernel| unsafe { kernel.load() })
        .expect("Erreur chargement kernel");

    let page_tables = memory::paging::setup_kernel_page_tables(
        memory::paging::BIOS_PAGE_TABLE_POOL,
    ).expect("Impossible de construire les tables de pages");

    static mut BOOT_INFO_BIOS: kernel_loader::handoff::BootInfo =
        kernel_loader::handoff::BootInfo::ZEROED;
    // SAFETY: single-core BIOS bootloader; BOOT_INFO_BIOS is written only here. We
    // go through a raw pointer (addr_of_mut!) to avoid creating a `&mut` reference
    // directly to a `static mut` (static_mut_refs lint).
    let boot_info_ref = unsafe {
        let ptr = core::ptr::addr_of_mut!(BOOT_INFO_BIOS);
        ptr.write(kernel_loader::handoff::BootInfo::new());
        &mut *ptr
    };
    boot_info_ref.set_memory_regions(mem_map.regions_slice());
    boot_info_ref.framebuffer          = kernel_loader::handoff::FramebufferInfo::absent();
    boot_info_ref.acpi_rsdp            = memory::regions::find_acpi_rsdp_bios().unwrap_or(0);
    boot_info_ref.entropy              = entropy;
    boot_info_ref.kernel_physical_base = load_result.phys_base;
    boot_info_ref.kernel_entry_offset  = load_result.entry_offset;
    boot_info_ref.kernel_elf_phys      = bios_params.elf_phys_addr;
    boot_info_ref.kernel_elf_size      = KERNEL_MAX_BYTES as u64;
    boot_info_ref.boot_flags           = 0;
    boot_info_ref.record_tsc();

    // GPT validation (consistency): ACTUALLY parses the disk partition table
    // (scratch loaded by stage2.asm) with the SHARED exo-partition parser
    // — same structs as the kernel and UEFI path. The ExoFS ROOT partition
    // must start at the conventional LBA used by stage2 to load the kernel.
    // Non-fatal: informational only.
    {
        let layout = bios::disk::scan_partition_table_bios();
        if layout.gpt_present {
            match layout.exofs_root_lba {
                Some(lba) if lba == bios::disk::KERNEL_PARTITION_LBA_START => {
                    let _ = vga.write_str("GPT: ExoFS ROOT au LBA conventionnel (coherent)\n");
                }
                Some(_) => {
                    let _ = vga.write_str("GPT: AVERTISSEMENT ExoFS ROOT a un LBA != convention stage2\n");
                }
                None => {
                    let _ = vga.write_str("GPT: valide mais sans partition ExoFS ROOT\n");
                }
            }
        } else {
            let _ = vga.write_str("GPT: absent (MBR legacy ou disque brut) — convention stage2\n");
        }
    }

    let _ = vga.write_str("Handoff kernel...\n");

    // SAFETY: everything in use is below 4 GiB, and the kernel has just been loaded.
    unsafe {
        kernel_loader::handoff::leave_firmware_environment(&page_tables);
        kernel_loader::handoff::handoff_to_kernel(boot_info_ref, load_result.handoff64_phys)
    }
}
