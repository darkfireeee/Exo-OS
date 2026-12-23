//! file.rs — EFI_FILE_PROTOCOL — FAT32/ESP file reading.
//!
//! Used to load the ELF kernel and exo-boot.cfg configuration
//! from the ESP (EFI System Partition, FAT32).
//!
//! The file path is relative to the root of the EFI volume from which
//! exo-boot itself was loaded (obtained via EFI_LOADED_IMAGE_PROTOCOL).
//!
//! Default paths (overridable via config):
//!   - Kernel    : \EFI\EXOOS\kernel.elf
//!   - Config    : \EFI\EXOOS\exo-boot.cfg
//!   - Initrd    : \EFI\EXOOS\initrd.img (optional)

use uefi::prelude::*;
use uefi::proto::media::file::{
    File, FileAttribute, FileInfo, FileMode, FileType,
};
use uefi::proto::media::fs::SimpleFileSystem;
use uefi::proto::loaded_image::LoadedImage;
use uefi::CStr16;

// ─── Constants ────────────────────────────────────────────────────────────────

/// Maximum size of a file loadable by exo-boot.
/// 64 MB — sufficient for a compressed kernel, unrealistic for an uncompressed kernel
/// on low-RAM systems. Adjust if needed.
const MAX_FILE_SIZE_BYTES: u64 = 64 * 1024 * 1024;

/// Buffer size for FileInfo (including filename).
const FILE_INFO_BUFFER_SIZE: usize = 512;

// ─── Public API ───────────────────────────────────────────────────────────────

/// Loads a file from the ESP and returns its contents in a byte buffer.
///
/// `path` is a UEFI-formatted path (separators `\`, e.g. `\EFI\EXOOS\kernel.elf`).
///
/// Returned memory is allocated in whole LOADER_DATA pages: it survives ExitBootServices.
///
/// RULE BOOT-02: Raw contents are returned — signature verification
/// is performed by the caller via `kernel_loader/verify.rs`.
pub fn load_file<'p>(
    bt:            &BootServices,
    image_handle:  Handle,
    path:          &'p str,
) -> Result<FileBuffer, FileError<'p>> {
    crate::uefi::exit::assert_boot_services_active("load_file");

    // ── Retrieve root volume ──────────────────────────────────────────────────
    let root_dir = open_root_dir(bt, image_handle)?;

    // ── Convert path UTF-8 → UCS-2 ────────────────────────────────────────────
    let mut path_buf = [0u16; 512];
    let _path_u16_len = utf8_to_ucs2(path, &mut path_buf)
        .map_err(|_| FileError::PathTooLong { path, max_chars: 511 })?;

    // ── Open file ─────────────────────────────────────────────────────────────
    let mut root = root_dir;
    // SAFETY: path_buf contains a valid null-terminated UCS-2 string.
    // path_buf is now used directly within the same scope.
    let file_handle = {
        let cpath = unsafe { CStr16::from_ptr(path_buf.as_ptr() as *const uefi::Char16) };
        root.open(cpath, FileMode::Read, FileAttribute::empty())
            .map_err(|e| FileError::NotFound {
                path,
                status: e.status(),
            })?
    };

    let mut regular_file = match file_handle.into_type()
        .map_err(|e| FileError::OpenFailed { path, status: e.status() })?
    {
        FileType::Regular(f) => f,
        FileType::Dir(_)     => return Err(FileError::IsDirectory { path }),
    };

    // ── Retrieve file size ────────────────────────────────────────────────────
    let mut info_buf = [0u8; FILE_INFO_BUFFER_SIZE];
    let file_info: &FileInfo = regular_file
        .get_info::<FileInfo>(&mut info_buf)
        .map_err(|e| FileError::InfoFailed { path, status: e.status() })?;

    let file_size = file_info.file_size();

    if file_size == 0 {
        return Err(FileError::Empty { path });
    }
    if file_size > MAX_FILE_SIZE_BYTES {
        return Err(FileError::TooLarge {
            path,
            size:  file_size,
            limit: MAX_FILE_SIZE_BYTES,
        });
    }

    // ── Allocate read buffer ──────────────────────────────────────────────────
    // Whole pages below 4 GiB: the kernel file is read again under the loader's page tables.
    let page_count = (file_size as usize).div_ceil(crate::memory::PAGE_SIZE);
    let buf_ptr = bt
        .allocate_pages(
            uefi::table::boot::AllocateType::MaxAddress(crate::memory::IDENTITY_MAP_END),
            uefi::table::boot::MemoryType::LOADER_DATA,
            page_count,
        )
        .map_err(|e| FileError::AllocationFailed {
            size:   file_size as usize,
            status: e.status(),
        })? as *mut u8;

    // SAFETY: buf_ptr is valid, size file_size, UEFI-aligned.
    let buf = unsafe {
        core::slice::from_raw_parts_mut(buf_ptr, file_size as usize)
    };

    // ── Read file ─────────────────────────────────────────────────────────────
    let bytes_read = regular_file
        .read(buf)
        .map_err(|e| FileError::ReadFailed { path, status: e.status() })?;

    if bytes_read != file_size as usize {
        // Partial read — free buffer and return error
        // SAFETY: allocated just above with the same page count, and no longer used.
        // A failure to free only wastes memory, while the read error is reported either way.
        unsafe { let _ = bt.free_pages(buf_ptr as u64, page_count); }
        return Err(FileError::PartialRead {
            path,
            expected: file_size as usize,
            got:      bytes_read,
        });
    }

    Ok(FileBuffer {
        ptr:  buf_ptr,
        size: bytes_read,
    })
}

/// Checks whether a file exists on the ESP without loading it.
pub fn file_exists(
    bt:           &BootServices,
    image_handle: Handle,
    path:         &str,
) -> bool {
    let Ok(root) = open_root_dir(bt, image_handle) else { return false; };
    let mut path_buf = [0u16; 512];
    let Ok(_) = utf8_to_ucs2(path, &mut path_buf) else { return false; };
    let mut dir = root;
    // SAFETY: path_buf is valid and null-terminated, used within the same scope.
    let result = {
        let cpath = unsafe { CStr16::from_ptr(path_buf.as_ptr() as *const uefi::Char16) };
        dir.open(cpath, FileMode::Read, FileAttribute::empty()).is_ok()
    };
    result
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

/// Opens the root directory of the volume from which exo-boot was loaded.
fn open_root_dir(
    bt:           &BootServices,
    image_handle: Handle,
) -> Result<uefi::proto::media::file::Directory, FileError<'static>> {
    // ── Retrieve device handle via LoadedImage ────────────────────────────────
    let loaded_image_scoped = bt
        .open_protocol_exclusive::<LoadedImage>(image_handle)
        .map_err(|_| FileError::LoadedImageProtocolNotFound)?;
    let loaded_image: &LoadedImage = &*loaded_image_scoped;
    let device_handle = loaded_image.device().ok_or(FileError::DeviceHandleNull)?;

    // ── Open SimpleFileSystem on this device ──────────────────────────────────
    let mut fs_scoped = bt
        .open_protocol_exclusive::<SimpleFileSystem>(device_handle)
        .map_err(|e| FileError::SimpleFileSystemNotFound { status: e.status() })?;
    let fs: &mut SimpleFileSystem = &mut *fs_scoped;

    // ── Open volume root directory ────────────────────────────────────────────
    fs.open_volume()
        .map_err(|e| FileError::RootDirNotFound { status: e.status() })
}

/// Converts a UTF-8 string to null-terminated UCS-2 in a pre-allocated buffer.
/// Normalizes `/` → `\` (UEFI paths use `\` as separator).
/// Returns the number of characters written (excluding the null terminator).
fn utf8_to_ucs2(src: &str, dst: &mut [u16]) -> Result<usize, ()> {
    let max_chars = dst.len().saturating_sub(1); // reserve space for \0
    let mut idx = 0usize;
    for ch in src.chars() {
        if idx >= max_chars { return Err(()); }
        // UCS-2: BMP only — characters outside BMP → '?'
        let c = if (ch as u32) < 0xD800 || ((ch as u32) > 0xDFFF && (ch as u32) < 0x10000) {
            ch as u16
        } else {
            b'?' as u16
        };
        // Separator normalization: '/' → '\' for UEFI
        dst[idx] = if c == b'/' as u16 { b'\\' as u16 } else { c };
        idx += 1;
    }
    dst[idx] = 0; // null-terminator
    Ok(idx)
}

// ─── File buffer ──────────────────────────────────────────────────────────────

/// Buffer containing the data of a file loaded from the ESP.
/// Memory is allocated from the UEFI pool (LOADER_DATA).
///
/// WARNING: Do not use after ExitBootServices without copying the data
/// into an explicitly protected memory region (e.g. LOADER_DATA pages).
pub struct FileBuffer {
    ptr:  *mut u8,
    size: usize,
}

impl FileBuffer {
    /// Read-only access to the file data.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: ptr and size are consistent and the memory remains valid
        // while Boot Services are active.
        unsafe { core::slice::from_raw_parts(self.ptr, self.size) }
    }

    /// Physical address of the buffer (identical to pointer in the UEFI flat memory model).
    #[inline]
    pub fn phys_addr(&self) -> u64 {
        self.ptr as u64
    }

    /// File size in bytes.
    #[inline]
    pub fn len(&self) -> usize { self.size }

    /// `true` if the file is empty (should not happen — FileError::Empty).
    #[inline]
    pub fn is_empty(&self) -> bool { self.size == 0 }
}

// ─── Errors ───────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum FileError<'p> {
    LoadedImageProtocolNotFound,
    SimpleFileSystemNotFound  { status: uefi::Status },
    DeviceHandleNull,
    RootDirNotFound           { status: uefi::Status },
    PathTooLong               { path: &'p str, max_chars: usize },
    NotFound                  { path: &'p str, status: uefi::Status },
    OpenFailed                { path: &'p str, status: uefi::Status },
    IsDirectory               { path: &'p str },
    InfoFailed                { path: &'p str, status: uefi::Status },
    Empty                     { path: &'p str },
    TooLarge                  { path: &'p str, size: u64, limit: u64 },
    AllocationFailed          { size: usize, status: uefi::Status },
    ReadFailed                { path: &'p str, status: uefi::Status },
    PartialRead               { path: &'p str, expected: usize, got: usize },
}

impl<'p> core::fmt::Display for FileError<'p> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NotFound { path, status } =>
                write!(f, "Fichier '{}' introuvable sur ESP : {:?}", path, status),
            Self::TooLarge { path, size, limit } =>
                write!(f, "Fichier '{}' trop grand : {} > {} bytes", path, size, limit),
            Self::PartialRead { path, expected, got } =>
                write!(f, "Lecture partielle '{}' : {} / {} bytes", path, got, expected),
            other =>
                write!(f, "FileError : {:?}", other),
        }
    }
}
