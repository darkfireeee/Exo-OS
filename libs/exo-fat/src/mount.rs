//! Finds a volume on a disk: alone on it, or in a partition.

use crate::directory::{Format, Letters, PLACE};
use crate::space::{Kind, Layout, Room};
use crate::store::{Disk, Store};
use crate::{Error, Result};
use alloc::vec::Vec;

pub(crate) enum Root {
    /// FAT12 and FAT16: a fixed place, in bytes.
    Fixed { at: u64, size: u64 },
    Cluster(u32),
}

pub(crate) struct Mounted<D: Disk> {
    pub room: Room<D>,
    pub format: Format,
    pub root: Root,
    /// Unplugged while something was being written.
    pub was_dirty: bool,
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]]).into()
}

fn double(bytes: &[u8], at: usize) -> u32 {
    word(bytes, at) | word(bytes, at + 2) << 16
}

fn quad(bytes: &[u8], at: usize) -> u64 {
    u64::from(double(bytes, at)) | u64::from(double(bytes, at + 4)) << 32
}

/// Every part of the disk that may be a volume, in bytes: start and size.
fn places<D: Disk>(store: &mut Store<D>) -> Result<Vec<(u64, u64)>> {
    let block = store.disk.block_size() as u64;
    let mut found = alloc::vec![(0, store.size())];
    let mut first = [0u8; 512];
    store.read(0, &mut first)?;
    if first[510..] != [0x55, 0xAA] {
        return Ok(found);
    }
    const PROTECTS_GPT: u8 = 0xEE;
    let parts = first[446..510].chunks_exact(16);
    if parts.clone().any(|part| part[4] == PROTECTS_GPT) {
        let mut head = [0u8; 92];
        store.read(block, &mut head)?;
        let (entries, count, size) = (quad(&head, 72), double(&head, 80), double(&head, 84));
        if &head[..8] == b"EFI PART" && (128..=4096).contains(&size) {
            for i in 0..u64::from(count.min(128)) {
                let mut entry = [0u8; 48];
                store.read(entries.saturating_mul(block).saturating_add(i * u64::from(size)), &mut entry)?;
                let (start, end) = (quad(&entry, 32), quad(&entry, 40));
                if entry[..16] != [0; 16] && start <= end {
                    found.push((start.saturating_mul(block), (end - start).saturating_add(1).saturating_mul(block)));
                }
            }
        }
        return Ok(found);
    }
    let used = parts.filter(|part| part[4] != 0);
    found.extend(used.map(|part| (u64::from(double(part, 8)) * block, u64::from(double(part, 12)) * block)));
    Ok(found)
}

type Tried<D, S> = core::result::Result<Mounted<D>, (Error, S)>;

pub(crate) fn mount<D: Disk>(disk: D) -> Tried<D, D> {
    let mut store = Store::new(disk);
    let whole = store.size();
    let found = match places(&mut store) {
        Ok(found) => found,
        Err(error) => return Err((error, store.disk)),
    };
    let mut why = Error::Unknown;
    for (start, size) in found {
        // Some tools write one sector more than there is.
        let size = size.min(whole.saturating_sub(start));
        if size < 512 || store.move_to(start, size).is_err() {
            continue;
        }
        store = match try_volume(store) {
            Ok(mounted) => return Ok(mounted),
            Err((error, store)) => {
                if error != Error::Unknown {
                    why = error;
                }
                store
            }
        };
    }
    Err((why, store.disk))
}

fn try_volume<D: Disk>(mut store: Store<D>) -> Tried<D, Store<D>> {
    let mut boot = [0u8; 512];
    if let Err(error) = store.read(0, &mut boot) {
        return Err((error, store));
    }
    if boot[510..] != [0x55, 0xAA] {
        return Err((Error::Unknown, store));
    }
    if &boot[3..11] == b"EXFAT   " {
        return match exfat_layout(&mut store, &boot) {
            Ok((layout, root)) => finish_exfat(store, layout, root, &boot),
            Err(error) => Err((error, store)),
        };
    }
    match fat_layout(&boot, store.size()) {
        Ok((layout, root)) => finish_fat(store, layout, root),
        Err(error) => Err((error, store)),
    }
}

fn fat_layout(boot: &[u8; 512], size: u64) -> Result<(Layout, Root)> {
    let (sector, per_cluster, reserved) = (word(boot, 11), u32::from(boot[13]), word(boot, 14));
    let (copies, entries, old_total, old_table) = (boot[16], word(boot, 17), word(boot, 19), word(boot, 22));
    // Another format, or the code of an old boot sector.
    let is_fat = matches!(boot[0], 0xEB | 0xE9)
        && matches!(sector, 512 | 1024 | 2048 | 4096)
        && per_cluster.is_power_of_two()
        && reserved != 0
        && matches!(copies, 1 | 2);
    if !is_fat {
        return Err(Error::Unknown);
    }
    let is_32 = old_table == 0;
    let total = u64::from(if old_total != 0 { old_total } else { double(boot, 32) });
    let table = u64::from(if is_32 { double(boot, 36) } else { old_table });
    let root_sectors = u64::from((entries * PLACE as u32).div_ceil(sector));
    let data = u64::from(reserved) + u64::from(copies) * table + root_sectors;
    let sector64 = u64::from(sector);
    if table == 0 || total <= data || total * sector64 > size {
        return Err(Error::Damaged);
    }
    let clusters = (total - data) / u64::from(per_cluster);
    let kind = match clusters {
        _ if is_32 => Kind::Fat32,
        0..=4084 => Kind::Fat12,
        _ => Kind::Fat16,
    };
    let room = match kind {
        Kind::Fat12 => table * sector64 * 2 / 3,
        Kind::Fat16 => table * sector64 / 2,
        Kind::Fat32 | Kind::ExFat => table * sector64 / 4,
    };
    const MOST: u64 = 0x0FFF_FFF5;
    let clusters = clusters.min(room.saturating_sub(2)).min(MOST) as u32;
    let mut layout = Layout {
        kind,
        cluster: per_cluster * sector,
        clusters,
        table: u64::from(reserved) * sector64,
        table_size: table * sector64,
        copies,
        data: data * sector64,
        info: None,
    };
    let root_cluster = double(boot, 44);
    let root = if is_32 {
        Root::Cluster(root_cluster)
    } else {
        Root::Fixed { at: (data - root_sectors) * sector64, size: u64::from(entries) * PLACE as u64 }
    };
    if clusters == 0 || is_32 && root_cluster.wrapping_sub(2) >= clusters || !is_32 && entries == 0 {
        return Err(Error::Damaged);
    }
    if is_32 {
        let (flags, info) = (boot[40], word(boot, 48));
        if flags & 0x80 != 0 {
            // Only one copy of the table is up to date.
            let active = flags & 0xF;
            if active >= copies {
                return Err(Error::Damaged);
            }
            layout.table += u64::from(active) * layout.table_size;
            layout.copies = 1;
        }
        if (1..reserved).contains(&info) {
            layout.info = Some(u64::from(info) * sector64);
        }
    }
    Ok((layout, root))
}

fn finish_fat<D: Disk>(store: Store<D>, layout: Layout, root: Root) -> Tried<D, Store<D>> {
    let mut room = Room::new(store, layout);
    match read_fat_state(&mut room) {
        Ok(was_dirty) => Ok(Mounted { room, format: Format::Fat, root, was_dirty }),
        Err(error) => Err((error, room.store)),
    }
}

/// Number of free clusters, and whether the last use has ended well.
fn read_fat_state<D: Disk>(room: &mut Room<D>) -> Result<bool> {
    if let Some(at) = room.layout.info {
        let mut info = [0u8; 512];
        room.store.read(at, &mut info)?;
        let free = double(&info, 488);
        if double(&info, 0) != 0x4161_5252 || double(&info, 484) != 0x6141_7272 {
            room.layout.info = None;
        } else if free <= room.layout.clusters {
            room.free = Some(free);
        }
    }
    let is_clean = match room.layout.kind {
        Kind::Fat16 => room.get(1)? & 0x8000 != 0,
        Kind::Fat32 => room.get(1)? & 0x0800_0000 != 0,
        Kind::Fat12 | Kind::ExFat => true,
    };
    if !is_clean {
        // The count is only right after a clean stop.
        room.free = None;
    }
    Ok(!is_clean)
}

/// Bytes of the first sector that change while the volume is used.
const FLAGS: usize = 106;
const PERCENT_USED: usize = 112;

fn exfat_layout<D: Disk>(store: &mut Store<D>, boot: &[u8; 512]) -> Result<(Layout, Root)> {
    let (sector_shift, cluster_shift, copies) = (boot[108], boot[109], boot[110]);
    if !(9..=12).contains(&sector_shift) || cluster_shift > 25 - sector_shift || !matches!(copies, 1 | 2) {
        return Err(Error::Damaged);
    }
    let sector = 1u64 << sector_shift;
    let mut bytes = alloc::vec![0u8; sector as usize * 12];
    store.read(0, &mut bytes)?;
    let (summed, sums) = bytes.split_at(sector as usize * 11);
    let fixed = summed.iter().enumerate().filter(|(i, _)| !matches!(*i, FLAGS | 107 | PERCENT_USED));
    let sum = fixed.fold(0u32, |sum, (_, byte)| sum.rotate_right(1).wrapping_add((*byte).into()));
    if sums.chunks_exact(4).any(|part| double(part, 0) != sum) {
        return Err(Error::Damaged);
    }
    let (total, table, table_size) = (quad(boot, 72), u64::from(double(boot, 80)), u64::from(double(boot, 84)));
    let (data, clusters, root) = (u64::from(double(boot, 88)), double(boot, 92), double(boot, 96));
    let cluster = sector << cluster_shift;
    let end = (data * sector).saturating_add(u64::from(clusters) * cluster);
    let is_good = total.checked_mul(sector).is_some_and(|total| total <= store.size() && end <= total)
        && table >= 24
        && table + u64::from(copies) * table_size <= data
        && (u64::from(clusters) + 2) * 4 <= table_size * sector
        && clusters <= 0xFFFF_FFF5 - 2
        && root.wrapping_sub(2) < clusters;
    let active = u64::from(boot[FLAGS] & 1);
    if !is_good || active == 1 && copies == 1 {
        return Err(Error::Damaged);
    }
    let layout = Layout {
        kind: Kind::ExFat,
        cluster: cluster as u32,
        clusters,
        table: (table + active * table_size) * sector,
        table_size: table_size * sector,
        copies: 1,
        data: data * sector,
        info: None,
    };
    Ok((layout, Root::Cluster(root)))
}

fn finish_exfat<D: Disk>(store: Store<D>, layout: Layout, root: Root, boot: &[u8; 512]) -> Tried<D, Store<D>> {
    let mut room = Room::new(store, layout);
    match read_exfat_tables(&mut room, &root, boot[FLAGS] & 1) {
        Ok(letters) => Ok(Mounted { room, format: Format::ExFat(letters), root, was_dirty: boot[FLAGS] & 2 != 0 }),
        Err(error) => Err((error, room.store)),
    }
}

/// The list of the clusters in use, and the table of letters: both are in the root directory.
fn read_exfat_tables<D: Disk>(room: &mut Room<D>, root: &Root, active: u8) -> Result<Letters> {
    const BITMAP: u8 = 0x81;
    const LETTERS: u8 = 0x82;
    let Root::Cluster(first) = *root else { return Err(Error::Damaged) };
    let mut letters = None;
    'root: for cluster in room.whole_directory(first)? {
        let mut places = alloc::vec![0u8; room.layout.cluster as usize];
        let at = room.cluster_at(cluster)?;
        room.store.read_data(at, &mut places)?;
        for place in places.chunks_exact(PLACE) {
            match place[0] {
                0 => break 'root,
                BITMAP if place[1] & 1 == active => {
                    let size = u64::from(room.layout.clusters).div_ceil(8);
                    if quad(place, 24) < size {
                        return Err(Error::Damaged);
                    }
                    (room.bitmap, room.bitmap_at) = content(room, double(place, 20), size)?;
                }
                LETTERS => {
                    const LARGEST: u64 = 2 * 65536;
                    let size = quad(place, 24);
                    if size > LARGEST || size % 2 != 0 {
                        return Err(Error::Damaged);
                    }
                    let (table, _) = content(room, double(place, 20), size)?;
                    let sum = table.iter().fold(0u32, |sum, byte| sum.rotate_right(1).wrapping_add((*byte).into()));
                    if sum != double(place, 4) {
                        return Err(Error::Damaged);
                    }
                    letters = Some(expand(&table));
                }
                _ => {}
            }
        }
    }
    if room.bitmap.is_empty() {
        return Err(Error::Damaged);
    }
    letters.map(Letters::Table).ok_or(Error::Damaged)
}

/// The first `size` bytes of a chain, and where its clusters are.
fn content<D: Disk>(room: &mut Room<D>, first: u32, size: u64) -> Result<(Vec<u8>, Vec<u64>)> {
    let cluster = u64::from(room.layout.cluster);
    let clusters = room.whole(first)?;
    if (clusters.len() as u64) * cluster < size {
        return Err(Error::Damaged);
    }
    let (mut bytes, mut places) = (alloc::vec![0u8; size as usize], Vec::new());
    for (part, number) in bytes.chunks_mut(cluster as usize).zip(clusters) {
        let at = room.cluster_at(number)?;
        room.store.read_data(at, part)?;
        places.push(at);
    }
    Ok((bytes, places))
}

/// The table of letters: a run of letters without a capital is written as 0xFFFF and its length.
fn expand(table: &[u8]) -> Vec<u16> {
    const ALL: usize = 1 << 16;
    let mut out: Vec<u16> = Vec::with_capacity(ALL);
    let same = |out: &mut Vec<u16>, end: usize| {
        for unit in out.len()..end.min(ALL) {
            out.push(unit as u16);
        }
    };
    let mut units = table.chunks_exact(2).map(|unit| u16::from_le_bytes([unit[0], unit[1]]));
    while let Some(unit) = units.next().filter(|_| out.len() < ALL) {
        if unit == 0xFFFF {
            let end = out.len() + usize::from(units.next().unwrap_or(0));
            same(&mut out, end);
        } else {
            out.push(unit);
        }
    }
    same(&mut out, ALL);
    out
}
