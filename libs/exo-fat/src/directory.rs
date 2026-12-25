//! Names: how the entries of a directory are read and written. An entry takes several places of 32
//! bytes that follow each other: with FAT, the long name backwards, then the old short name; with exFAT,
//! the file, its size, then its name.

use crate::date::{from_dos, to_dos};
use crate::space::Chain;
use crate::{Error, Result};
use alloc::string::String;
use alloc::vec::Vec;

pub(crate) const PLACE: usize = 32;
const LONGEST: usize = 255;
const READ_ONLY: u8 = 0x01;
const VOLUME: u8 = 0x08;
const DIRECTORY: u8 = 0x10;
const ARCHIVE: u8 = 0x20;
const LONG: u8 = 0x0F;
const REMOVED: u8 = 0xE5;

const FILE: u8 = 0x85;
const STREAM: u8 = 0xC0;
const NAME: u8 = 0xC1;
const IN_USE: u8 = 0x80;
const IN_A_ROW: u8 = 0x02;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub is_directory: bool,
    pub is_read_only: bool,
    pub size: u64,
    /// Seconds since 1970.
    pub modified: i64,
    /// The same for every way to write its path, and another one for each file. Not in lists: 0 there.
    pub id: u64,
    pub(crate) chain: Chain,
    /// exFAT: what comes after was never written, and reads as zeros.
    pub(crate) written: u64,
    /// First place in the directory, and number of places.
    pub(crate) first: usize,
    pub(crate) places: usize,
}

impl Entry {
    pub(crate) fn new(name: &str, is_directory: bool, now: i64) -> Self {
        Self {
            name: String::from(name),
            is_directory,
            is_read_only: false,
            size: 0,
            modified: now,
            id: 0,
            chain: Chain { first: 0, in_a_row: false },
            written: 0,
            first: 0,
            places: 0,
        }
    }
}

/// Letters that differ only by their case are the same in a name.
pub(crate) enum Letters {
    Usual,
    /// exFAT: the disk says which ones.
    Table(Vec<u16>),
}

impl Letters {
    fn fold(&self, unit: u16) -> u16 {
        match self {
            Self::Table(table) => table.get(usize::from(unit)).copied().unwrap_or(unit),
            Self::Usual => {
                let Some(letter) = char::from_u32(unit.into()) else { return unit };
                let mut upper = letter.to_uppercase();
                match (upper.next(), upper.next()) {
                    (Some(upper), None) => u16::try_from(u32::from(upper)).unwrap_or(unit),
                    _ => unit,
                }
            }
        }
    }

    pub fn same(&self, a: &str, b: &str) -> bool {
        a == b || a.encode_utf16().map(|unit| self.fold(unit)).eq(b.encode_utf16().map(|unit| self.fold(unit)))
    }

    fn hash(&self, name: &str) -> u16 {
        name.encode_utf16().flat_map(|unit| self.fold(unit).to_le_bytes()).fold(0, |sum: u16, byte| sum.rotate_right(1).wrapping_add(byte.into()))
    }
}

/// The two ways of writing a directory.
pub(crate) enum Format {
    Fat,
    ExFat(Letters),
}

pub(crate) fn check_name(name: &str) -> Result<()> {
    let is_refused = |letter: char| (letter as u32) < 0x20 || "\"*/:<>?\\|\u{7F}".contains(letter);
    let is_good = !name.is_empty()
        && name.encode_utf16().count() <= LONGEST
        && !name.chars().any(is_refused)
        // Windows forgets these at the end, and then finds nothing.
        && !name.ends_with([' ', '.']);
    if is_good { Ok(()) } else { Err(Error::BadName) }
}

fn word(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn double(bytes: &[u8], at: usize) -> u32 {
    u32::from(word(bytes, at)) | u32::from(word(bytes, at + 2)) << 16
}

fn quad(bytes: &[u8], at: usize) -> u64 {
    u64::from(double(bytes, at)) | u64::from(double(bytes, at + 4)) << 32
}

/// Name from the disk. What could not be asked for by a program is shown differently, never hidden.
fn readable(units: &[u16]) -> String {
    let shown = |letter: char| if (letter as u32) < 0x20 || letter == '/' || letter == '\u{7F}' { '_' } else { letter };
    char::decode_utf16(units.iter().copied()).map(|unit| shown(unit.unwrap_or(char::REPLACEMENT_CHARACTER))).collect()
}

const LONG_AT: [usize; 13] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];

fn short_sum(short: &[u8]) -> u8 {
    short[..11].iter().fold(0u8, |sum, byte| sum.rotate_right(1).wrapping_add(*byte))
}

fn short_text(place: &[u8]) -> String {
    const LOWER_BASE: u8 = 0x08;
    const LOWER_END: u8 = 0x10;
    let part = |bytes: &[u8], lower: bool| {
        let end = bytes.iter().rposition(|byte| *byte != b' ').map_or(0, |last| last + 1);
        bytes[..end].iter().map(|&byte| u16::from(if lower { byte.to_ascii_lowercase() } else { byte })).collect::<Vec<u16>>()
    };
    let mut base = [0u8; 8];
    base.copy_from_slice(&place[..8]);
    if base[0] == 0x05 {
        base[0] = REMOVED;
    }
    let mut units = part(&base, place[12] & LOWER_BASE != 0);
    let end = part(&place[8..11], place[12] & LOWER_END != 0);
    if !end.is_empty() {
        units.push(b'.'.into());
        units.extend(end);
    }
    readable(&units)
}

fn read_fat(bytes: &[u8]) -> Vec<Entry> {
    let mut found = Vec::new();
    // Long name being read: its letters, the number of the last part, the sum of the short name, its start.
    let mut long: Option<(Vec<u16>, u8, u8, usize)> = None;
    for (i, place) in bytes.chunks_exact(PLACE).enumerate() {
        let attributes = place[11];
        match place[0] {
            0 => break,
            REMOVED => long = None,
            order if attributes & 0x3F == LONG => {
                let number = order & 0x3F;
                if order & 0x40 != 0 && (1..=20).contains(&number) {
                    long = Some((alloc::vec![0; usize::from(number) * 13], number + 1, place[13], i));
                }
                long = long.filter(|(_, last, sum, _)| number >= 1 && number + 1 == *last && *sum == place[13]);
                if let Some((units, last, _, _)) = &mut long {
                    *last = number;
                    for (j, at) in LONG_AT.iter().enumerate() {
                        units[usize::from(number - 1) * 13 + j] = word(place, *at);
                    }
                }
            }
            _ if attributes & VOLUME != 0 => long = None,
            _ => {
                let (name, first) = match long.take() {
                    Some((mut units, 1, sum, first)) if sum == short_sum(place) => {
                        let end = units.iter().position(|unit| *unit == 0).unwrap_or(units.len());
                        units.truncate(end);
                        (readable(&units), first)
                    }
                    _ => (short_text(place), i),
                };
                let size = double(place, 28);
                if name != "." && name != ".." && !name.is_empty() {
                    let is_directory = attributes & DIRECTORY != 0;
                    found.push(Entry {
                        id: 0,
                        name,
                        is_directory,
                        is_read_only: attributes & READ_ONLY != 0,
                        size: if is_directory { 0 } else { size.into() },
                        modified: from_dos(word(place, 24), word(place, 22)),
                        chain: Chain { first: u32::from(word(place, 20)) << 16 | u32::from(word(place, 26)), in_a_row: false },
                        written: size.into(),
                        first,
                        places: i + 1 - first,
                    });
                }
            }
        }
    }
    found
}

fn set_sum(places: &[u8]) -> u16 {
    let summed = places.iter().enumerate().filter(|(i, _)| *i != 2 && *i != 3);
    summed.fold(0u16, |sum, (_, byte)| sum.rotate_right(1).wrapping_add((*byte).into()))
}

fn read_exfat(bytes: &[u8]) -> Vec<Entry> {
    let mut found = Vec::new();
    let mut i = 0;
    while let Some(place) = bytes.get(i * PLACE..(i + 1) * PLACE) {
        if place[0] == 0 {
            break;
        }
        let places = 1 + usize::from(place[1]);
        let set = bytes.get(i * PLACE..(i + places) * PLACE);
        let Some(set) = set.filter(|set| place[0] == FILE && (3..=19).contains(&places) && set_sum(set) == word(set, 2) && set[PLACE] == STREAM) else {
            i += 1;
            continue;
        };
        let stream = &set[PLACE..2 * PLACE];
        let units: Vec<u16> = set[2 * PLACE..].chunks_exact(PLACE).filter(|part| part[0] == NAME).flat_map(|part| part[2..].chunks_exact(2).map(|unit| u16::from_le_bytes([unit[0], unit[1]]))).collect();
        let length = usize::from(stream[3]);
        if length != 0 && length <= units.len() {
            let is_directory = place[4] & DIRECTORY != 0;
            let size = quad(stream, 24);
            found.push(Entry {
                id: 0,
                name: readable(&units[..length]),
                is_directory,
                is_read_only: place[4] & READ_ONLY != 0,
                size,
                modified: from_dos(word(place, 14), word(place, 12)) - offset(place[23]),
                chain: Chain { first: double(stream, 20), in_a_row: stream[1] & IN_A_ROW != 0 },
                written: quad(stream, 8).min(size),
                first: i,
                places,
            });
        }
        i += places;
    }
    found
}

/// Seconds between a date and UTC, that it says in quarters of an hour.
fn offset(byte: u8) -> i64 {
    if byte & 0x80 == 0 { 0 } else { i64::from(((byte << 1) as i8) >> 1) * 900 }
}

/// Characters of the old short names.
fn is_short(byte: u8) -> bool {
    byte.is_ascii_uppercase() || byte.is_ascii_digit() || b"$%'-_@~`!(){}^#&".contains(&byte)
}

/// The short name, if the name is one already: no long name is needed.
fn exact_short(name: &str) -> Option<[u8; 11]> {
    let (base, end) = name.split_once('.').unwrap_or((name, ""));
    let fits = (1..=8).contains(&base.len()) && end.len() <= 3 && !name.ends_with('.');
    if !fits || !base.bytes().chain(end.bytes()).all(is_short) {
        return None;
    }
    let mut short = [b' '; 11];
    short[..base.len()].copy_from_slice(base.as_bytes());
    short[8..8 + end.len()].copy_from_slice(end.as_bytes());
    Some(short)
}

/// A short name that nobody has in this directory, for old systems.
fn new_short(name: &str, directory: &[u8]) -> [u8; 11] {
    let clean = |text: &str, most: usize| -> Vec<u8> {
        let bytes = text.chars().filter(|letter| *letter != ' ' && *letter != '.');
        bytes.map(|letter| letter.to_ascii_uppercase()).map(|letter| u8::try_from(letter).ok().filter(|byte| is_short(*byte)).unwrap_or(b'_')).take(most).collect()
    };
    let (base, end) = match name.rsplit_once('.') {
        Some((base, end)) if !base.is_empty() => (base, end),
        _ => (name, ""),
    };
    let (base, end) = (clean(base, 8), clean(end, 3));
    let taken = |short: &[u8; 11]| directory.chunks_exact(PLACE).take_while(|place| place[0] != 0).any(|place| place[0] != REMOVED && place[11] & 0x3F != LONG && place[..11] == short[..]);
    let mut short = [b' '; 11];
    short[8..8 + end.len()].copy_from_slice(&end);
    let mut hash = name.encode_utf16().fold(0u32, |hash, unit| hash.rotate_left(5) ^ u32::from(unit).wrapping_mul(0x9E37_79B1));
    for number in 1u32.. {
        // After a few tries, part of the name gives way to a number that depends on all of it.
        let mut start = base.clone();
        if number > 4 {
            hash = hash.wrapping_mul(0x9E37_79B1).wrapping_add(number);
            start.truncate(2);
            start.extend((0..4).map(|i| b"0123456789ABCDEF"[(hash >> (16 + i * 4) & 15) as usize]));
        }
        start.truncate(6);
        short[..8].fill(b' ');
        short[..start.len()].copy_from_slice(&start);
        short[start.len()] = b'~';
        short[start.len() + 1] = b'0' + if number > 4 { 1 } else { number as u8 };
        if !taken(&short) {
            break;
        }
    }
    short
}

fn write_fat(entry: &Entry, short: [u8; 11]) -> Vec<u8> {
    let mut out = Vec::new();
    if exact_short(&entry.name) != Some(short) {
        let units: Vec<u16> = entry.name.encode_utf16().collect();
        let parts = units.len().div_ceil(13);
        for number in (1..=parts).rev() {
            let mut place = [0u8; PLACE];
            place[0] = number as u8 | if number == parts { 0x40 } else { 0 };
            (place[11], place[13]) = (LONG, short_sum(&short));
            for (i, at) in LONG_AT.iter().enumerate() {
                let index = (number - 1) * 13 + i;
                let unit = units.get(index).copied().unwrap_or(if index == units.len() { 0 } else { 0xFFFF });
                place[*at..at + 2].copy_from_slice(&unit.to_le_bytes());
            }
            out.extend_from_slice(&place);
        }
    }
    let mut place = [0u8; PLACE];
    place[..11].copy_from_slice(&short);
    fill_fat(&mut place, entry);
    let (date, time) = to_dos(entry.modified);
    place[14..16].copy_from_slice(&time.to_le_bytes());
    place[16..18].copy_from_slice(&date.to_le_bytes());
    out.extend_from_slice(&place);
    out
}

/// What can change in the last place of an entry.
fn fill_fat(place: &mut [u8], entry: &Entry) {
    let (date, time) = to_dos(entry.modified);
    let kind = if entry.is_directory { DIRECTORY } else { ARCHIVE };
    place[11] = place[11] & !(READ_ONLY | DIRECTORY | ARCHIVE) | kind | u8::from(entry.is_read_only);
    place[18..20].copy_from_slice(&date.to_le_bytes());
    place[20..22].copy_from_slice(&((entry.chain.first >> 16) as u16).to_le_bytes());
    place[22..24].copy_from_slice(&time.to_le_bytes());
    place[24..26].copy_from_slice(&date.to_le_bytes());
    place[26..28].copy_from_slice(&(entry.chain.first as u16).to_le_bytes());
    let size = if entry.is_directory { 0 } else { entry.size as u32 };
    place[28..32].copy_from_slice(&size.to_le_bytes());
}

/// `.` and `..` of a new directory. `parent`: 0 for the root.
pub(crate) fn dots(own: u32, parent: u32, now: i64) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, first) in [(b".          ", own), (b"..         ", parent)] {
        let mut place = [0u8; PLACE];
        place[..11].copy_from_slice(name);
        let mut entry = Entry::new("", true, now);
        entry.chain.first = first;
        fill_fat(&mut place, &entry);
        out.extend_from_slice(&place);
    }
    out
}

fn fill_exfat(set: &mut [u8], entry: &Entry) {
    let (date, time) = to_dos(entry.modified);
    let kind = if entry.is_directory { DIRECTORY } else { ARCHIVE };
    set[4] = set[4] & !(READ_ONLY | DIRECTORY | ARCHIVE) | kind | u8::from(entry.is_read_only);
    for at in [12, 16] {
        set[at..at + 2].copy_from_slice(&time.to_le_bytes());
        set[at + 2..at + 4].copy_from_slice(&date.to_le_bytes());
    }
    const UTC: u8 = 0x80;
    set[21] = 0;
    (set[23], set[24]) = (UTC, UTC);
    let stream = &mut set[PLACE..2 * PLACE];
    stream[1] = 1 | if entry.chain.in_a_row { IN_A_ROW } else { 0 };
    stream[8..16].copy_from_slice(&entry.written.to_le_bytes());
    stream[20..24].copy_from_slice(&entry.chain.first.to_le_bytes());
    stream[24..32].copy_from_slice(&entry.size.to_le_bytes());
    let sum = set_sum(set);
    set[2..4].copy_from_slice(&sum.to_le_bytes());
}

fn write_exfat(entry: &Entry, letters: &Letters) -> Vec<u8> {
    let units: Vec<u16> = entry.name.encode_utf16().collect();
    let parts = units.len().div_ceil(15);
    let mut set = alloc::vec![0u8; (2 + parts) * PLACE];
    (set[0], set[1]) = (FILE, 1 + parts as u8);
    let (date, time) = to_dos(entry.modified);
    set[8..10].copy_from_slice(&time.to_le_bytes());
    set[10..12].copy_from_slice(&date.to_le_bytes());
    set[22] = 0x80;
    set[PLACE] = STREAM;
    set[PLACE + 3] = units.len() as u8;
    set[PLACE + 4..PLACE + 6].copy_from_slice(&letters.hash(&entry.name).to_le_bytes());
    for (i, unit) in units.iter().enumerate() {
        let at = (2 + i / 15) * PLACE;
        set[at] = NAME;
        set[at + 2 + i % 15 * 2..at + 4 + i % 15 * 2].copy_from_slice(&unit.to_le_bytes());
    }
    fill_exfat(&mut set, entry);
    set
}

impl Format {
    pub fn read(&self, directory: &[u8]) -> Vec<Entry> {
        match self {
            Self::Fat => read_fat(directory),
            Self::ExFat(_) => read_exfat(directory),
        }
    }

    pub fn same(&self, a: &str, b: &str) -> bool {
        match self {
            Self::Fat => Letters::Usual.same(a, b),
            Self::ExFat(letters) => letters.same(a, b),
        }
    }

    /// The places of a new entry.
    pub fn write(&self, entry: &Entry, directory: &[u8]) -> Vec<u8> {
        match self {
            Self::Fat => write_fat(entry, exact_short(&entry.name).unwrap_or_else(|| new_short(&entry.name, directory))),
            Self::ExFat(letters) => write_exfat(entry, letters),
        }
    }

    /// Changes the size, the clusters and the date in the places of an entry.
    pub fn update(&self, places: &mut [u8], entry: &Entry) {
        match self {
            Self::Fat => {
                let last = places.len() - PLACE;
                fill_fat(&mut places[last..], entry);
            }
            Self::ExFat(_) => fill_exfat(places, entry),
        }
    }

    /// First byte of a place that is not used any more.
    pub fn removed(&self, byte: u8) -> u8 {
        match self {
            Self::Fat => REMOVED,
            Self::ExFat(_) => byte & !IN_USE,
        }
    }

    pub fn is_unused(&self, byte: u8) -> bool {
        match self {
            Self::Fat => byte == 0 || byte == REMOVED,
            Self::ExFat(_) => byte & IN_USE == 0,
        }
    }
}
