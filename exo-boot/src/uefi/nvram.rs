//! uefi/nvram.rs — what the boot loader remembers in the firmware.
//!
//! It never touches the boot entries of the machine: the firmware finds `\EFI\BOOT\BOOTX64.EFI` by
//! itself, and an entry written at every start replaced the first one, whatever system it started.

use uefi::cstr16;
use uefi::table::runtime::{VariableAttributes, VariableVendor};
use uefi::table::{Boot, SystemTable};

/// Name and owner of the variable that holds the highest security version ever started.
///
/// It is only visible to the boot loader: the system and its programs cannot lower it.
const MIN_VERSION: &uefi::CStr16 = cstr16!("ExoMinVersion");
const EXO_OS: VariableVendor = VariableVendor(uefi::guid!("5e1a7c3e-90b4-4f0d-a5c6-45786f4f5331"));

/// Refuses a kernel older than one that has already started here, and remembers this one.
///
/// Returns a warning if the firmware cannot remember it.
pub fn refuse_older_kernel(st: &SystemTable<Boot>, version: u64) -> Result<Option<&'static str>, u64> {
    const FORGETFUL: &str = "le micrologiciel ne retient pas la version : un ancien noyau pourra demarrer";
    let runtime = st.runtime_services();
    let attributes = VariableAttributes::NON_VOLATILE | VariableAttributes::BOOTSERVICE_ACCESS;
    let mut buffer = [0u8; 8];
    let known = match runtime.get_variable(MIN_VERSION, &EXO_OS, &mut buffer) {
        Ok((value, found)) if found == attributes => match value.try_into() {
            Ok(value) => u64::from_le_bytes(value),
            Err(_) => return Ok(Some(FORGETFUL)),
        },
        // Written by another system of this machine, to keep us from writing ours.
        Ok((_, found)) => {
            let _ = runtime.set_variable(MIN_VERSION, &EXO_OS, found, &[]);
            0
        }
        Err(error) if error.status() == uefi::Status::NOT_FOUND => 0,
        // The machine must still start if this memory is worn out.
        Err(_) => return Ok(Some(FORGETFUL)),
    };
    if version < known {
        return Err(known);
    }
    if version == known {
        return Ok(None);
    }
    let saved = runtime.set_variable(MIN_VERSION, &EXO_OS, attributes, &version.to_le_bytes());
    Ok(saved.is_err().then_some(FORGETFUL))
}
