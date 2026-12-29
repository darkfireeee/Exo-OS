//! `/.versions`: the files as they were at each point of the store (`fs/exofs/store/past.rs`).
//!
//! ```text
//! ls /.versions                                     the points, by their date
//! cp /.versions/2026-12-28_14-05-00/home/a.txt .    a file as it was
//! ```
//!
//! These folders are not in any list of names: they are found here, by whoever follows a path. Each content has a number of its
//! own there (`store::point_of`), and nothing changes one that has such a number, whoever asks: neither its bytes, nor its
//! rights, nor the names of a folder.
//!
//! Its rights are those that it had then, without what its file has lost since: one that was closed to somebody stays closed.

use alloc::vec::Vec;
use core::fmt::Write;

use super::super::*;
use super::resolution::blob_id_to_object_id;
use crate::arch::x86_64::time::rtc::date_of;
use crate::fs::exofs::cache::BLOB_CACHE;
use crate::fs::exofs::core::{BlobId, ObjectId};
use crate::fs::exofs::store::{self, Point};
use crate::fs::exofs::syscall::attributes::{self, Attributes};
use crate::fs::exofs::syscall::blob_names::ROOT;
use crate::fs::exofs::syscall::object_fd::OBJECT_TABLE;

/// Its name in the root.
const NAME: &[u8] = b".versions";

/// The folder of all the points: a number that no content has.
const ALL: BlobId = {
    let mut id = [0xFF; 32];
    (id[0], id[1], id[2], id[3]) = (b'V', b'E', b'X', b'O');
    (id[4], id[5], id[6], id[7]) = (0, 0, 0, 0);
    BlobId(id)
};

/// True for what is seen from a point: nobody changes it.
#[inline]
pub fn is_former(blob: &BlobId) -> bool {
    store::point_of(blob).is_some()
}

/// To be called before any change, of a content, of a folder, or of their rights.
#[inline]
pub fn check_is_now(blob: &BlobId) -> Result<(), FsBridgeError> {
    if is_former(blob) { Err(FsBridgeError::ReadOnly) } else { Ok(()) }
}

/// The name of a point: `2026-12-28_14-05-00`.
fn name_of(point: &Point) -> Name {
    let ((year, month, day), seconds) = date_of(point.made);
    let mut name = Name { bytes: [0; 32], len: 0 };
    // It has room for any year.
    let _ = write!(name, "{year:04}-{month:02}-{day:02}_{:02}-{:02}-{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60);
    name
}

struct Name {
    bytes: [u8; 32],
    len: usize,
}

impl Name {
    fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl Write for Name {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        let place = self.bytes.get_mut(self.len..self.len + text.len()).ok_or(core::fmt::Error)?;
        place.copy_from_slice(text.as_bytes());
        self.len += text.len();
        Ok(())
    }
}

fn points() -> Result<Vec<(u32, Point)>, FsBridgeError> {
    Ok(store::mounted().map_err(exofs_to_bridge_error)?.map_or(Vec::new(), |store| store.points()))
}

/// What a content is for the point `number`, with its rights.
fn seen(number: u32, blob: &BlobId) -> Result<Option<BlobId>, FsBridgeError> {
    let Some(store) = store::mounted().map_err(exofs_to_bridge_error)? else { return Ok(None) };
    let Some((own, rights)) = store.version(number, blob) else { return Ok(None) };
    let now = attributes::get(blob);
    if let Some(rights) = rights {
        attributes::lend(own, closed_as_now(rights, now));
    }
    for gone in store.forget_versions(|blob| *blob == own || OBJECT_TABLE.open_count_for(blob) != 0) {
        attributes::take_back(&gone);
        BLOB_CACHE.invalidate(&gone);
    }
    Ok(Some(own))
}

/// The rights of a former version: `now` those of its file, if it is still there.
fn closed_as_now(then: Attributes, now: Option<Attributes>) -> Attributes {
    const RIGHTS: u32 = 0o777;
    match now {
        Some(now) => Attributes { mode: then.mode & (now.mode | !RIGHTS), label: now.label, ..then },
        None => then,
    }
}

/// What the name `name` of `folder` leads to, if one of the two is about the points. `None`: this is an ordinary name.
pub fn find(folder: &BlobId, name: &[u8]) -> Option<Result<Option<(BlobId, u8)>, FsBridgeError>> {
    if *folder == ROOT && name == NAME {
        return Some(Ok(Some((ALL, PATH_INDEX_KIND_DIR))));
    }
    (*folder == ALL).then(|| {
        let point = points()?.into_iter().find(|(_, point)| name_of(point).bytes() == name);
        let root = point.map_or(Ok(None), |(number, _)| seen(number, &ROOT))?;
        Ok(root.map(|root| (root, PATH_INDEX_KIND_DIR)))
    })
}

/// What a name of the folder `folder` leads to: `found`, as a point sees it if the folder is seen from one.
pub fn as_seen_from(folder: &BlobId, found: Option<(BlobId, u8)>) -> Result<Option<(BlobId, u8)>, FsBridgeError> {
    match (store::point_of(folder), found) {
        (Some(number), Some((blob, kind))) => Ok(seen(number, &blob)?.map(|own| (own, kind))),
        (_, found) => Ok(found),
    }
}

/// How many points there are, if this is their folder.
pub fn count(folder: &BlobId) -> Option<Result<usize, FsBridgeError>> {
    (*folder == ALL).then(|| points().map(|points| points.len()))
}

/// Gives the points to `take`, as `list_names` does, if this is their folder.
pub fn list(folder: &BlobId, from: u64, take: &mut dyn FnMut(u64, &[u8], ObjectId, u8) -> bool) -> Option<Result<(), FsBridgeError>> {
    (*folder == ALL).then(|| {
        for (next, (number, point)) in (1..).zip(points()?).skip(from as usize) {
            let mut object = blob_id_to_object_id(ALL);
            object.0[..4].copy_from_slice(&number.to_le_bytes());
            if !take(next, name_of(&point).bytes(), object, PATH_INDEX_KIND_DIR) {
                break;
            }
        }
        Ok(())
    })
}

/// Everybody may look at the list of the points: what is in them has its own rights.
pub fn rights_of_the_list(blob: &BlobId) -> Option<Attributes> {
    (*blob == ALL).then(|| Attributes { mode: attributes::S_IFDIR | 0o555, ..Attributes::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_point_has_the_name_of_its_date() {
        let name = |made| alloc::string::String::from_utf8(name_of(&Point { made, at: 0, until: 0 }).bytes().to_vec()).unwrap();
        assert_eq!(name(0), "1970-01-01_00-00-00");
        assert_eq!(name(1_798_466_707), "2026-12-28_14-05-07");
        assert!(!name(u64::MAX / 1_000_000).is_empty());
    }

    #[test]
    fn what_was_closed_since_stays_closed() {
        let rights = |mode, label| Attributes { mode: attributes::S_IFREG | mode, label, uid: 1000, ..Attributes::default() };
        let mode = |then, now| closed_as_now(rights(then, 1), now).mode & 0o7777;
        assert_eq!(mode(0o644, None), 0o644);
        assert_eq!(mode(0o644, Some(rights(0o600, 2))), 0o600);
        assert_eq!(mode(0o600, Some(rights(0o666, 2))), 0o600);
        assert_eq!(closed_as_now(rights(0o644, 1), Some(rights(0o644, 9))).label, 9);
    }
}
