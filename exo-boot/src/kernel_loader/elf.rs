//! elf.rs — ELF64 parser and kernel segment loader.
//!
//! RULE BOOT-07 (DOC10):
//!   "The kernel is compiled as PIE. The bootloader loads PT_LOAD segments at
//!    the randomized physical address kaslr_base + offset.
//!    R_X86_64_RELATIVE relocations are applied afterwards."
//!
//! This module:
//!   1. Validates the ELF64 header (magic, architecture, type)
//!   2. Parses the Program Headers (PT_LOAD)
//!   3. Maps segments into allocated physical memory
//!   4. Exposes the entry point and total size
//!
//! Reference: System V ABI AMD64 Supplement + ELF Specification 1.2

// ─── ELF Constants ───────────────────────────────────────────────────────────

const ELF_MAGIC:    [u8; 4] = [0x7F, b'E', b'L', b'F'];
const ELFCLASS64:   u8      = 2;
const ELFDATA2LSB:  u8      = 1;    // Little-endian
const ET_EXEC:      u16     = 2;    // Executable
const ET_DYN:       u16     = 3;    // Shared object (PIE kernel)
const EM_X86_64:    u16     = 62;
const PT_LOAD:      u32     = 1;
const PT_DYNAMIC:   u32     = 2;
#[allow(dead_code)]
const PT_GNU_RELRO: u32     = 0x6474_E552;
const SHT_SYMTAB:   u32     = 2;
const SHT_DYNSYM:   u32     = 11;

// ELF segment flags
#[allow(dead_code)]
const PF_X: u32 = 1;    // Execute
#[allow(dead_code)]
const PF_W: u32 = 2;    // Write
#[allow(dead_code)]
const PF_R: u32 = 4;    // Read

// ─── ELF64 Structures ────────────────────────────────────────────────────────

/// ELF64 header.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct Elf64Header {
    e_ident:        [u8; 16],
    e_type:         u16,
    e_machine:      u16,
    e_version:      u32,
    e_entry:        u64,    // Entry point (virtual address in the ELF)
    e_phoff:        u64,    // Program Header Table offset
    e_shoff:        u64,    // Section Header Table offset
    e_flags:        u32,
    e_ehsize:       u16,
    e_phentsize:    u16,    // Size of a Program Header Entry
    e_phnum:        u16,    // Number of Program Headers
    e_shentsize:    u16,
    e_shnum:        u16,
    e_shstrndx:     u16,
}

/// ELF64 Section Header.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct Elf64SectionHeader {
    sh_name:      u32,
    sh_type:      u32,
    sh_flags:     u64,
    sh_addr:      u64,
    sh_offset:    u64,
    sh_size:      u64,
    sh_link:      u32,
    sh_info:      u32,
    sh_addralign: u64,
    sh_entsize:   u64,
}

/// ELF64 Symbol.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct Elf64Symbol {
    st_name:  u32,
    st_info:  u8,
    st_other: u8,
    st_shndx: u16,
    st_value: u64,
    st_size:  u64,
}

/// ELF64 Program Header.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Elf64ProgramHeader {
    pub(crate) p_type:   u32,  // Segment type (PT_*)
    pub(crate) p_flags:  u32,  // Flags (PF_R | PF_W | PF_X)
    pub(crate) p_offset: u64,  // Offset in file
    pub(crate) p_vaddr:  u64,  // Virtual address in the process
    pub(crate) p_paddr:  u64,  // Physical address (ignored in userland, used here)
    pub(crate) p_filesz: u64,  // Size in file
    pub(crate) p_memsz:  u64,  // Size in memory (≥ filesz — zero-filled remainder)
    pub(crate) p_align:  u64,  // Alignment (power of 2)
}

// ─── Public Interface ────────────────────────────────────────────────────────

/// Parsed ELF kernel, ready to be loaded.
pub struct ElfKernel<'a> {
    /// Raw ELF image data.
    data:           &'a [u8],
    /// Parsed ELF header.
    header:         Elf64Header,
    /// Minimum virtual address of PT_LOAD segments.
    virt_base:      u64,
    /// Maximum end virtual address of PT_LOAD segments.
    virt_end:       u64,
    /// Virtual entry point (relative to virt_base for PIE).
    entry_virt:     u64,
    /// `true` if the kernel is PIE (ET_DYN).
    pub is_pie:     bool,
}

impl<'a> ElfKernel<'a> {
    /// Parses a buffer containing an ELF64 image.
    /// Returns `Err` if the format is invalid or unsupported.
    pub fn parse(data: &'a [u8]) -> Result<Self, ElfError> {
        if data.len() < core::mem::size_of::<Elf64Header>() {
            return Err(ElfError::TooSmall { size: data.len() });
        }

        // Read header in an alignment-safe manner
        let header: Elf64Header = unsafe {
            core::ptr::read_unaligned(data.as_ptr() as *const Elf64Header)
        };

        // 1. Validate magic
        if &header.e_ident[0..4] != &ELF_MAGIC {
            return Err(ElfError::InvalidMagic { got: [
                header.e_ident[0], header.e_ident[1],
                header.e_ident[2], header.e_ident[3],
            ]});
        }

        // 2. Check class + endianness
        if header.e_ident[4] != ELFCLASS64 {
            return Err(ElfError::WrongClass { class: header.e_ident[4] });
        }
        if header.e_ident[5] != ELFDATA2LSB {
            return Err(ElfError::WrongEndianness);
        }

        // 3. Check type (executable or PIE)
        let is_pie = match header.e_type {
            ET_EXEC => false,
            ET_DYN  => true,
            other   => return Err(ElfError::WrongType { got: other }),
        };

        // 4. Check architecture
        if header.e_machine != EM_X86_64 {
            return Err(ElfError::WrongArch { machine: header.e_machine });
        }

        // 5. Check offset consistency
        if header.e_phentsize as usize != core::mem::size_of::<Elf64ProgramHeader>() {
            return Err(ElfError::InvalidPhentsize { size: header.e_phentsize });
        }
        // AUDIT-BOOT2: checked arithmetic to avoid wrapping on a corrupted ELF
        let ph_size = (header.e_phnum as usize)
            .checked_mul(core::mem::size_of::<Elf64ProgramHeader>())
            .ok_or(ElfError::ProgramHeaderOutOfBounds {
                ph_end: usize::MAX,
                file_size: data.len(),
            })?;
        let ph_end = (header.e_phoff as usize)
            .checked_add(ph_size)
            .ok_or(ElfError::ProgramHeaderOutOfBounds {
                ph_end: usize::MAX,
                file_size: data.len(),
            })?;
        if ph_end > data.len() {
            return Err(ElfError::ProgramHeaderOutOfBounds {
                ph_end,
                file_size: data.len(),
            });
        }

        // 6. Compute virtual bounds of PT_LOAD segments
        let (virt_base, virt_end) = compute_virt_bounds(&header, data)?;

        Ok(Self {
            data,
            entry_virt: header.e_entry,
            header,
            virt_base,
            virt_end,
            is_pie,
        })
    }

    /// Total size of the image in memory (virt_end - virt_base), page-aligned.
    pub fn load_size(&self) -> u64 {
        let raw_size = self.virt_end.saturating_sub(self.virt_base);
        super::super::memory::map::align_up(raw_size, crate::memory::PAGE_SIZE as u64)
    }

    /// Offset of the entry point from virt_base.
    /// For a PIE kernel: kernel_load_addr + entry_offset = execution address.
    pub fn entry_offset(&self) -> u64 {
        self.entry_virt.saturating_sub(self.virt_base)
    }

    /// Searches for an ELF symbol and returns its offset from `virt_base`.
    ///
    /// Uses `.symtab` if present, otherwise `.dynsym`. The bootloader needs this
    /// to jump to `_start_uefi`, a 64-bit entry point distinct from the Multiboot2
    /// entry point `_start` which remains in `.code32`.
    pub fn symbol_offset(&self, name: &[u8]) -> Result<Option<u64>, ElfError> {
        let shs = self.section_headers()?;
        for sh in shs {
            if sh.sh_type != SHT_SYMTAB && sh.sh_type != SHT_DYNSYM {
                continue;
            }
            if sh.sh_entsize < core::mem::size_of::<Elf64Symbol>() as u64 {
                continue;
            }

            let strtab_idx = sh.sh_link as usize;
            if strtab_idx >= shs.len() {
                return Err(ElfError::InvalidStringTableIndex {
                    index: strtab_idx,
                    count: shs.len(),
                });
            }
            let strtab = self.section_data(&shs[strtab_idx])?;
            let symbols = self.section_data(sh)?;
            let count = (sh.sh_size / sh.sh_entsize) as usize;

            for i in 0..count {
                let off = i * sh.sh_entsize as usize;
                if off + core::mem::size_of::<Elf64Symbol>() > symbols.len() {
                    return Err(ElfError::SymbolTableOutOfBounds {
                        sym_end: off + core::mem::size_of::<Elf64Symbol>(),
                        table_size: symbols.len(),
                    });
                }
                // SAFETY: bounds verified above, unaligned read OK.
                let sym = unsafe {
                    core::ptr::read_unaligned(symbols.as_ptr().add(off) as *const Elf64Symbol)
                };
                let name_off = sym.st_name as usize;
                if name_off >= strtab.len() {
                    continue;
                }
                if cstr_eq(&strtab[name_off..], name) {
                    if sym.st_value < self.virt_base || sym.st_value >= self.virt_end {
                        return Err(ElfError::SymbolOutOfLoadBounds {
                            value: sym.st_value,
                            virt_base: self.virt_base,
                            virt_end: self.virt_end,
                        });
                    }
                    return Ok(Some(sym.st_value - self.virt_base));
                }
            }
        }
        Ok(None)
    }

    /// Preferred physical load address (segment 0 p_paddr).
    /// Relevant only for non-PIE kernels.
    pub fn preferred_load_address(&self) -> u64 {
        self.virt_base
    }

    /// Loads all PT_LOAD segments at `phys_load_base`.
    ///
    /// The kernel is copied from the ELF data to physical memory.
    /// Bytes `filesz..memsz` are zero-filled (BSS).
    ///
    /// `phys_load_base`: target physical address (after KASLR for PIE,
    ///                   or fixed address for executables).
    ///
    /// # Safety
    /// `phys_load_base` must point to accessible physical memory
    /// of size ≥ `load_size()`.
    pub unsafe fn load_segments(&self, phys_load_base: u64) -> Result<(), ElfError> {
        let phs = self.program_headers();

        for ph in phs {
            if ph.p_type != PT_LOAD {
                continue;
            }
            if ph.p_memsz == 0 {
                continue;
            }

            // Offset of this segment relative to virt_base
            let seg_offset = ph.p_vaddr.saturating_sub(self.virt_base);
            let dest_phys  = phys_load_base + seg_offset;

            if ph.p_filesz > ph.p_memsz {
                return Err(ElfError::SegmentOutOfFile {
                    offset: ph.p_offset,
                    size: ph.p_filesz,
                    file: ph.p_memsz,
                });
            }

            // Validate that the segment is within the ELF file
            let src_end = (ph.p_offset as usize)
                .checked_add(ph.p_filesz as usize)
                .ok_or(ElfError::SegmentOutOfFile {
                    offset: ph.p_offset,
                    size: ph.p_filesz,
                    file: self.data.len() as u64,
                })?;
            if src_end > self.data.len() {
                return Err(ElfError::SegmentOutOfFile {
                    offset: ph.p_offset,
                    size:   ph.p_filesz,
                    file:   self.data.len() as u64,
                });
            }

            // Copy data from file to physical memory
            if ph.p_filesz > 0 {
                // SAFETY: src within data bounds (verified src_end <= data.len()),
                //         dst is physical memory allocated by the caller.
                unsafe {
                    let src = self.data.as_ptr().add(ph.p_offset as usize);
                    let dst = dest_phys as *mut u8;
                    core::ptr::copy_nonoverlapping(src, dst, ph.p_filesz as usize);
                }
            }

            // Zero-fill the BSS portion (memsz > filesz)
            if ph.p_memsz > ph.p_filesz {
                let bss_start = dest_phys + ph.p_filesz;
                let bss_size  = ph.p_memsz - ph.p_filesz;
                // SAFETY: bss_start is within allocated memory, after the copied part.
                unsafe {
                    core::ptr::write_bytes(bss_start as *mut u8, 0, bss_size as usize);
                }
            }
        }

        Ok(())
    }

    /// Returns the slice of Program Headers.
    fn program_headers(&self) -> &[Elf64ProgramHeader] {
        let offset = self.header.e_phoff as usize;
        let count  = self.header.e_phnum as usize;
        // SAFETY: Validated in parse() — within file bounds.
        unsafe {
            core::slice::from_raw_parts(
                self.data.as_ptr().add(offset) as *const Elf64ProgramHeader,
                count,
            )
        }
    }

    fn section_headers(&self) -> Result<&[Elf64SectionHeader], ElfError> {
        if self.header.e_shoff == 0 || self.header.e_shnum == 0 {
            return Ok(&[]);
        }
        if self.header.e_shentsize as usize != core::mem::size_of::<Elf64SectionHeader>() {
            return Err(ElfError::InvalidShentsize {
                size: self.header.e_shentsize,
            });
        }
        let sh_end = (self.header.e_shoff as usize)
            .checked_add(
                (self.header.e_shnum as usize)
                    .saturating_mul(core::mem::size_of::<Elf64SectionHeader>()),
            )
            .ok_or(ElfError::SectionHeaderOutOfBounds {
                sh_end: usize::MAX,
                file_size: self.data.len(),
            })?;
        if sh_end > self.data.len() {
            return Err(ElfError::SectionHeaderOutOfBounds {
                sh_end,
                file_size: self.data.len(),
            });
        }
        // SAFETY: size and bounds validated above.
        Ok(unsafe {
            core::slice::from_raw_parts(
                self.data.as_ptr().add(self.header.e_shoff as usize)
                    as *const Elf64SectionHeader,
                self.header.e_shnum as usize,
            )
        })
    }

    fn section_data(&self, sh: &Elf64SectionHeader) -> Result<&[u8], ElfError> {
        let start = sh.sh_offset as usize;
        let end = start
            .checked_add(sh.sh_size as usize)
            .ok_or(ElfError::SectionDataOutOfBounds {
                sec_end: usize::MAX,
                file_size: self.data.len(),
            })?;
        if end > self.data.len() {
            return Err(ElfError::SectionDataOutOfBounds {
                sec_end: end,
                file_size: self.data.len(),
            });
        }
        Ok(&self.data[start..end])
    }

    /// Returns the `.dynamic` segment (PT_DYNAMIC) if present.
    /// Used by `relocations.rs` to find the relocation table.
    pub(crate) fn dynamic_segment(&self) -> Option<Elf64ProgramHeader> {
        self.program_headers()
            .iter()
            .find(|ph| ph.p_type == PT_DYNAMIC)
            .copied()
    }

    /// Returns the raw ELF image data.
    #[inline]
    pub fn raw_data(&self) -> &[u8] { self.data }

    /// Returns virt_base (for computing relocation offsets).
    #[inline]
    pub fn virt_base(&self) -> u64 { self.virt_base }

    /// Returns virt_end (upper bound of the ELF image for relocation validation).
    #[inline]
    pub fn virt_end(&self) -> u64 { self.virt_end }
}

fn cstr_eq(raw: &[u8], expected: &[u8]) -> bool {
    let mut i = 0usize;
    while i < raw.len() && raw[i] != 0 {
        if i >= expected.len() || raw[i] != expected[i] {
            return false;
        }
        i += 1;
    }
    i == expected.len()
}

// ─── Virtual Bounds Computation ──────────────────────────────────────────────

fn compute_virt_bounds(
    header: &Elf64Header,
    data:   &[u8],
) -> Result<(u64, u64), ElfError> {
    let mut virt_base = u64::MAX;
    let mut virt_end  = 0u64;

    let ph_ptr = unsafe {
        data.as_ptr().add(header.e_phoff as usize) as *const Elf64ProgramHeader
    };

    for i in 0..header.e_phnum as usize {
        let ph = unsafe { core::ptr::read_unaligned(ph_ptr.add(i)) };
        if ph.p_type != PT_LOAD || ph.p_memsz == 0 {
            continue;
        }
        virt_base = virt_base.min(ph.p_vaddr);
        let end   = ph.p_vaddr.checked_add(ph.p_memsz)
            .ok_or(ElfError::VirtAddressOverflow { vaddr: ph.p_vaddr, size: ph.p_memsz })?;
        virt_end  = virt_end.max(end);
    }

    if virt_base == u64::MAX {
        return Err(ElfError::NoPtLoadSegments);
    }

    Ok((virt_base, virt_end))
}

// ─── Errors ──────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum ElfError {
    TooSmall              { size: usize },
    InvalidMagic          { got: [u8; 4] },
    WrongClass            { class: u8 },
    WrongEndianness,
    WrongType             { got: u16 },
    WrongArch             { machine: u16 },
    InvalidPhentsize      { size: u16 },
    ProgramHeaderOutOfBounds { ph_end: usize, file_size: usize },
    InvalidShentsize      { size: u16 },
    SectionHeaderOutOfBounds { sh_end: usize, file_size: usize },
    SectionDataOutOfBounds { sec_end: usize, file_size: usize },
    InvalidStringTableIndex { index: usize, count: usize },
    SymbolTableOutOfBounds { sym_end: usize, table_size: usize },
    SymbolOutOfLoadBounds { value: u64, virt_base: u64, virt_end: u64 },
    SegmentOutOfFile      { offset: u64, size: u64, file: u64 },
    NoPtLoadSegments,
    VirtAddressOverflow   { vaddr: u64, size: u64 },
}

impl core::fmt::Display for ElfError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TooSmall { size } =>
                write!(f, "Image trop petite : {} bytes", size),
            Self::InvalidMagic { got } =>
                write!(f, "Magic ELF invalide : {:02X}{:02X}{:02X}{:02X}",
                    got[0], got[1], got[2], got[3]),
            Self::WrongClass { class } =>
                write!(f, "Classe ELF incorrecte : {} (attendu 64-bit=2)", class),
            Self::WrongEndianness =>
                write!(f, "Endianness incorrect (big-endian non supporté)"),
            Self::WrongType { got } =>
                write!(f, "Type ELF incorrect : {} (attendu ET_EXEC=2 ou ET_DYN=3)", got),
            Self::WrongArch { machine } =>
                write!(f, "Architecture incorrecte : {} (attendu x86_64=62)", machine),
            Self::InvalidPhentsize { size } =>
                write!(f, "e_phentsize invalide : {} (attendu {})",
                    size, core::mem::size_of::<Elf64ProgramHeader>()),
            Self::ProgramHeaderOutOfBounds { ph_end, file_size } =>
                write!(f, "Program headers hors fichier : {} > {}", ph_end, file_size),
            Self::InvalidShentsize { size } =>
                write!(f, "e_shentsize invalide : {} (attendu {})",
                    size, core::mem::size_of::<Elf64SectionHeader>()),
            Self::SectionHeaderOutOfBounds { sh_end, file_size } =>
                write!(f, "Section headers hors fichier : {} > {}", sh_end, file_size),
            Self::SectionDataOutOfBounds { sec_end, file_size } =>
                write!(f, "Section hors fichier : {} > {}", sec_end, file_size),
            Self::InvalidStringTableIndex { index, count } =>
                write!(f, "Index strtab invalide : {} >= {}", index, count),
            Self::SymbolTableOutOfBounds { sym_end, table_size } =>
                write!(f, "Symtab hors table : {} > {}", sym_end, table_size),
            Self::SymbolOutOfLoadBounds { value, virt_base, virt_end } =>
                write!(f, "Symbole hors image chargee : {:#x} pas dans [{:#x}, {:#x})",
                    value, virt_base, virt_end),
            Self::SegmentOutOfFile { offset, size, file } =>
                write!(f, "Segment hors fichier : +{}+{} > {}", offset, size, file),
            Self::NoPtLoadSegments =>
                write!(f, "Aucun segment PT_LOAD dans l'image ELF"),
            Self::VirtAddressOverflow { vaddr, size } =>
                write!(f, "Overflow d'adresse virtuelle : {:#x} + {:#x}", vaddr, size),
        }
    }
}
