//! What a USB device says about itself. All of it is hostile: a device can lie on every length.

/// Largest configuration read. Real ones take a few hundred bytes.
pub const MAX_CONFIGURATION: usize = 1024;
pub const MAX_ENDPOINTS: usize = 4;

const TYPE_INTERFACE: u8 = 4;
const TYPE_ENDPOINT: u8 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Keyboard,
    Mouse,
    Hub,
}

/// One interrupt endpoint to listen to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Listener {
    pub role: Role,
    pub interface: u8,
    /// Endpoint number, 1 to 15.
    pub endpoint: u8,
    pub max_packet: u16,
    pub interval: u8,
}

/// The two endpoints of a stick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Storage {
    pub interface: u8,
    /// Endpoint numbers, 1 to 15, and their packet sizes: from the stick, then to it.
    pub input: (u8, u16),
    pub output: (u8, u16),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Configuration {
    pub value: u8,
    pub storage: Option<Storage>,
    pub listeners: [Option<Listener>; MAX_ENDPOINTS],
}

/// Finds in a configuration what this server can use: boot keyboards, boot mice, hubs and sticks.
/// `None` if it is not a configuration.
pub fn parse_configuration(bytes: &[u8], device_class: u8) -> Option<Configuration> {
    const CLASS_HID: u8 = 3;
    const CLASS_HUB: u8 = 9;
    let &[length, 2, _, _, _, value, ..] = bytes else { return None };
    let mut found = Configuration { value, ..Default::default() };
    let mut count = 0;
    let mut current: Option<(Role, u8)> = None;
    // Interface of a stick, and the endpoints found so far.
    let mut stick: Option<(u8, [Option<(u8, u16)>; 2])> = None;
    let mut rest = bytes.get(usize::from(length).max(9)..)?;
    while let &[length, kind, ..] = rest {
        let length = usize::from(length);
        // A length of 0 or 1 would loop for ever; one past the end would read old memory.
        if length < 2 || length > rest.len() {
            break;
        }
        let (item, next) = rest.split_at(length);
        rest = next;
        match (kind, item) {
            // Only the first alternate setting: it is the one in use after SET_CONFIGURATION.
            (TYPE_INTERFACE, &[_, _, number, 0, _, class, subclass, protocol, ..]) => {
                const CLASS_STORAGE: u8 = 8;
                const SCSI: u8 = 6;
                const BULK_ONLY: u8 = 0x50;
                stick = ((class, subclass, protocol) == (CLASS_STORAGE, SCSI, BULK_ONLY)).then_some((number, [None; 2]));
                current = match (class, subclass, protocol) {
                    (CLASS_HID, 1, 1) => Some((Role::Keyboard, number)),
                    (CLASS_HID, 1, 2) => Some((Role::Mouse, number)),
                    (CLASS_HUB, _, _) if device_class == CLASS_HUB => Some((Role::Hub, number)),
                    _ => None,
                };
            }
            (TYPE_INTERFACE, _) => (current, stick) = (None, None),
            (TYPE_ENDPOINT, &[_, _, address, attributes, size_low, size_high, interval, ..]) => {
                let (input, interrupt) = (address & 0x80 != 0, attributes & 3 == 3);
                let max_packet = u16::from_le_bytes([size_low, size_high]) & 0x7FF;
                let is_bulk = attributes & 3 == 2 && address & 0xF != 0 && matches!(max_packet, 8 | 16 | 32 | 64 | 512 | 1024);
                if let (Some((interface, places)), true) = (&mut stick, is_bulk) {
                    places[usize::from(input)].get_or_insert((address & 0xF, max_packet));
                    if let [Some(output), Some(input)] = *places {
                        found.storage.get_or_insert(Storage { interface: *interface, input, output });
                    }
                }
                if let (Some((role, interface)), true, true, 1..) = (current, input, interrupt, address & 0xF) {
                    if count < MAX_ENDPOINTS && (1..=1024).contains(&max_packet) {
                        let endpoint = address & 0xF;
                        // Two listeners on one endpoint would share its ring.
                        if !found.listeners.iter().flatten().any(|other| other.endpoint == endpoint) {
                            found.listeners[count] = Some(Listener { role, interface, endpoint, max_packet, interval });
                            count += 1;
                        }
                    }
                    current = None;
                }
            }
            _ => {}
        }
    }
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEYBOARD: [u8; 34] = [
        9, 2, 34, 0, 1, 1, 0, 0xA0, 50, // configuration
        9, 4, 0, 0, 1, 3, 1, 1, 0, // interface: boot keyboard
        9, 0x21, 0x11, 1, 0, 1, 0x22, 63, 0, // HID
        7, 5, 0x81, 3, 8, 0, 10, // endpoint
    ];

    #[test]
    fn a_keyboard_and_a_receiver_with_a_mouse() {
        let keyboard = Listener { role: Role::Keyboard, interface: 0, endpoint: 1, max_packet: 8, interval: 10 };
        let found = parse_configuration(&KEYBOARD, 0).unwrap();
        assert_eq!((found.value, found.listeners, found.storage), (1, [Some(keyboard), None, None, None], None));

        let mut both = KEYBOARD.to_vec();
        both.extend([9, 4, 1, 0, 1, 3, 1, 2, 0, 7, 5, 0x82, 3, 5, 0, 4]);
        let mouse = Listener { role: Role::Mouse, interface: 1, endpoint: 2, max_packet: 5, interval: 4 };
        assert_eq!(parse_configuration(&both, 0).unwrap().listeners[..2], [Some(keyboard), Some(mouse)]);
    }

    #[test]
    fn a_stick_needs_both_endpoints() {
        let mut bytes = [9, 2, 39, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 2, 8, 6, 0x50, 0].to_vec();
        bytes.extend([7, 5, 0x81, 2, 0, 2, 0]);
        assert_eq!(parse_configuration(&bytes, 0).unwrap().storage, None);
        bytes.extend([7, 5, 0x02, 2, 0, 2, 0]);
        let stick = Storage { interface: 0, input: (1, 512), output: (2, 512) };
        assert_eq!(parse_configuration(&bytes, 0).unwrap().storage, Some(stick));
        // The faster way of recent disks is another setting of the same interface.
        bytes.extend([9, 4, 0, 1, 4, 8, 6, 0x62, 0, 7, 5, 0x83, 2, 0, 2, 0]);
        assert_eq!(parse_configuration(&bytes, 0).unwrap().storage, Some(stick));
        bytes[16] = 0x62;
        assert_eq!(parse_configuration(&bytes, 0).unwrap().storage, None);
    }

    #[test]
    fn a_hub_is_only_a_hub_if_the_device_says_so() {
        let mut hub = KEYBOARD;
        hub[14..17].copy_from_slice(&[9, 0, 0]);
        assert_eq!(parse_configuration(&hub, 9).unwrap().listeners[0].unwrap().role, Role::Hub);
        assert_eq!(parse_configuration(&hub, 0).unwrap().listeners[0], None);
    }

    #[test]
    fn lies_about_lengths_never_loop_or_overflow() {
        for at in 0..KEYBOARD.len() {
            for lie in [0, 1, 2, 3, 0x7F, 0xFF] {
                let mut bytes = KEYBOARD;
                bytes[at] = lie;
                let _ = parse_configuration(&bytes, lie);
            }
            let _ = parse_configuration(&KEYBOARD[..at], 9);
        }
        // An endless list of empty descriptors.
        let mut zeros = [0u8; 200];
        zeros[..9].copy_from_slice(&KEYBOARD[..9]);
        assert_eq!(parse_configuration(&zeros, 0).unwrap().listeners, [None; 4]);
    }

    #[test]
    fn random_bytes_give_only_usable_endpoints() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..20_000 {
            let mut bytes = [0u8; 96];
            for byte in &mut bytes {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                *byte = (state >> 56) as u8 & if state >> 40 & 1 == 0 { 0x0F } else { 0xFF };
            }
            bytes[..9].copy_from_slice(&KEYBOARD[..9]);
            let found = parse_configuration(&bytes, 9).unwrap();
            for (i, one) in found.listeners.iter().flatten().enumerate() {
                assert!((1..=15).contains(&one.endpoint) && (1..=1024).contains(&one.max_packet));
                assert!(found.listeners[..i].iter().flatten().all(|other| other.endpoint != one.endpoint));
            }
        }
    }
}
