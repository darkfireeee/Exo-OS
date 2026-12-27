//! The password of an encrypted root disk.
//!
//! Asked here and not in the kernel: the firmware knows every keyboard, and has the 64 MiB that each try takes. It is asked
//! once the kernel is known to be the right one. The kernel gets the key of the disk, never the password.

use exo_fscrypt::{closed_key, unwrap_volume_key, wipe, FsCryptError, WRAPPED_VK_LEN};
use uefi::prelude::*;
use uefi::proto::console::text::{Input, Key, ScanCode};
use uefi::table::boot::BootServices;

use super::gpt::{read_first_blocks, DiscoveredLayout};
use crate::boot_println;

const LONGEST: usize = 256;

/// A line of the keyboard, that is not shown. `None`: Escape.
fn ask(bt: &BootServices, input: &mut Input) -> Option<([u8; LONGEST], usize)> {
    let mut text = [0u8; LONGEST];
    let mut size = 0;
    loop {
        match input.read_key() {
            Ok(Some(Key::Printable(letter))) => match char::from(letter) {
                '\r' | '\n' => return Some((text, size)),
                '\u{8}' => {
                    // A letter may have several bytes.
                    let start = core::str::from_utf8(&text[..size]).ok().and_then(|text| text.char_indices().last());
                    let start = start.map_or(0, |(at, _)| at);
                    text[start..size].fill(0);
                    size = start;
                }
                letter if !letter.is_control() && size + letter.len_utf8() <= LONGEST => {
                    size += letter.encode_utf8(&mut text[size..]).len();
                }
                _ => {}
            },
            Ok(Some(Key::Special(ScanCode::ESCAPE))) => return None,
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => bt.stall(10_000),
        }
    }
}

/// The key of the root disk, if it is encrypted. It only returns without it if the disk is not, or if the person gives up:
/// the kernel then refuses the disk.
pub fn open_root(bt: &BootServices, input: &mut Input, image_handle: Handle, layout: &DiscoveredLayout) -> Option<[u8; 32]> {
    let closed: [u8; WRAPPED_VK_LEN] = read_first_blocks(bt, image_handle, layout).iter().find_map(|block| closed_key(block).copied())?;
    boot_println!("Le disque est chiffre.");
    loop {
        boot_println!("Mot de passe du disque (rien ne s'affiche, Echap pour renoncer) :");
        let (mut text, size) = ask(bt, input)?;
        let key = unwrap_volume_key(&closed, &text[..size]);
        for part in text.chunks_exact_mut(32) {
            if let Ok(part) = part.try_into() {
                wipe(part);
            }
        }
        match key {
            Ok(key) => {
                boot_println!("Disque ouvert.");
                return Some(key);
            }
            Err(FsCryptError::AuthFailed | FsCryptError::EmptyPassphrase) => boot_println!("Mot de passe faux."),
            Err(FsCryptError::KdfFailure) => {
                boot_println!("Pas assez de memoire pour ouvrir le disque.");
                return None;
            }
            Err(FsCryptError::BadFormat) => {
                boot_println!("La cle du disque est d'un autre format.");
                return None;
            }
        }
    }
}
