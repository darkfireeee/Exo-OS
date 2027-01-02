//! # syscall/fs_bridge/special/byte_queue.rs — Bytes on their way in a pipe or a local socket
//!
//! They only live here, in memory. They used to be files of ExoFS: each message copied all that was waiting, twice,
//! and whatever writes in a file could also write in them.

use crate::memory::utils::map::Map;
use alloc::vec::Vec;
use core::sync::atomic::{compiler_fence, Ordering};
use spin::Mutex;

use crate::fs::exofs::core::BlobId;
use crate::syscall::fs_bridge::FsBridgeError;
use crate::syscall::progress;

use super::pseudo_blob::KernelFdKind;
use super::ring::Ring;
use crate::security::shares::{Account, Kind};

/// Up to this size, a message goes whole or not at all (`PIPE_BUF`).
pub const ATOMIC: usize = 4096;

/// An empty queue gives back what it holds above this size.
const KEPT: usize = 16 * 1024;

struct Queue {
    /// The socket at the other end, zero if there is none.
    peer: BlobId,
    bytes: Ring,
    /// Who the waiting bytes are counted for: the user that writes them.
    account: Account,
    /// What this queue may hold, if a program has asked for less than usual.
    room: usize,
}

impl Drop for Queue {
    fn drop(&mut self) {
        self.account.give_back(Kind::WaitingBytes, self.bytes.len());
    }
}

/// By the number of the pipe or socket: unique, and it only grows.
struct Queues {
    all: Map<u64, Queue>,
    under_way: Option<UnderWay>,
}

/// Bytes that are about to change side, for a call that tells how far it is: whether they have is only known here, if a fault of the
/// kernel comes before the call has told it.
#[derive(Clone, Copy)]
struct UnderWay {
    thread: u64,
    number: u64,
    come: u64,
    out: u64,
    /// What this call had moved before.
    so_far: u64,
}

static QUEUES: Mutex<Queues> = Mutex::new(Queues::new());

fn number_of(id: &BlobId) -> Option<u64> {
    match KernelFdKind::classify(*id) {
        KernelFdKind::Pipe(number) | KernelFdKind::UnixSocket(number) => Some(number),
        _ => None,
    }
}

impl Queues {
    const fn new() -> Self {
        Self { all: Map::new(), under_way: None }
    }

    fn get(&mut self, id: &BlobId) -> Result<&mut Queue, FsBridgeError> {
        self.all.get_mut(&number_of(id).ok_or(FsBridgeError::NotFound)?).ok_or(FsBridgeError::NotFound)
    }

    fn connect(&mut self, id: &BlobId, peer: BlobId, account: Account) -> Result<(), FsBridgeError> {
        let number = number_of(id).ok_or(FsBridgeError::Invalid)?;
        // What waited goes with the former queue.
        self.all.insert(number, Queue { peer, bytes: Ring::default(), account, room: usize::MAX });
        Ok(())
    }

    /// How many bytes the call of this thread has moved in all, that was stopped while it was moving some.
    fn moved_for(&self, thread: u64) -> Option<u64> {
        let step = self.under_way.filter(|step| step.thread == thread)?;
        let bytes = &self.all.get(&step.number)?.bytes;
        Some(step.so_far + (bytes.come() - step.come) + (bytes.out() - step.out))
    }

    fn append(&mut self, id: &BlobId, bytes: &[u8], capacity: usize) -> Result<usize, FsBridgeError> {
        let (number, under_way) = (number_of(id).ok_or(FsBridgeError::NotFound)?, &mut self.under_way);
        let Queue { bytes: queue, account, room, .. } = self.all.get_mut(&number).ok_or(FsBridgeError::NotFound)?;
        if bytes.is_empty() {
            return Ok(0);
        }
        let room = capacity.min(*room).saturating_sub(queue.len());
        if room == 0 || (bytes.len() <= ATOMIC && bytes.len() > room) {
            return Err(FsBridgeError::WouldBlock);
        }
        let mut size = bytes.len().min(room);
        if !account.take(Kind::WaitingBytes, size) {
            // The user has used up its share: an empty channel still passes one small piece.
            if queue.len() != 0 {
                return Err(FsBridgeError::WouldBlock);
            }
            size = size.min(ATOMIC);
            account.take_anyway(Kind::WaitingBytes, size);
        }
        if !queue.make_room(size) {
            account.give_back(Kind::WaitingBytes, size);
            return Err(FsBridgeError::NoMemory);
        }
        move_bytes(under_way, number, queue, size, |queue| queue.push(&bytes[..size]));
        Ok(size)
    }

    fn read<T>(
        &mut self,
        id: &BlobId,
        most: usize,
        consume: bool,
        take: impl FnOnce(&[u8], &[u8]) -> Result<T, FsBridgeError>,
    ) -> Result<(T, BlobId), FsBridgeError> {
        let (number, under_way) = (number_of(id).ok_or(FsBridgeError::NotFound)?, &mut self.under_way);
        let Queue { bytes: queue, account, peer, .. } = self.all.get_mut(&number).ok_or(FsBridgeError::NotFound)?;
        let [first, second] = queue.next(most);
        let size = first.len() + second.len();
        let taken = take(first, second)?;
        if consume {
            move_bytes(under_way, number, queue, size, |queue| queue.take(size, KEPT));
            account.give_back(Kind::WaitingBytes, size);
        }
        Ok((taken, *peer))
    }
}

/// Lets `count` bytes change side in `step`, that does it in one write.
#[inline(always)]
fn move_bytes(under_way: &mut Option<UnderWay>, number: u64, queue: &mut Ring, count: usize, step: impl FnOnce(&mut Ring)) {
    let Some(so_far) = progress::so_far() else { return step(queue) };
    *under_way = Some(UnderWay { thread: current_number(), number, come: queue.come(), out: queue.out(), so_far });
    compiler_fence(Ordering::SeqCst);
    progress::moves();
    step(queue);
    progress::has_moved(so_far + count as u64);
}

/// The current thread, as `exophoenix/calls.rs` asks for it.
fn current_number() -> u64 {
    // SAFETY: the current thread is alive.
    unsafe { crate::scheduler::core::switch::current_thread_raw().as_ref() }.map_or(0, |thread| thread.tid)
}

/// How many bytes the call of this thread has moved in all. Asked for one that a fault of the kernel has stopped for good while it was
/// moving some ([`progress::moves`]). `None`: nobody knows.
pub fn moved_for(thread: u64) -> Option<u64> {
    QUEUES.lock().moved_for(thread)
}

/// Gives this pipe or socket an empty queue, and `peer` as its other end. `account`: who writes into it.
pub fn connect(id: &BlobId, peer: BlobId, account: Account) -> Result<(), FsBridgeError> {
    QUEUES.lock().connect(id, peer, account)
}

/// The other end of a socket, zero if there is none.
pub fn peer(id: &BlobId) -> Result<BlobId, FsBridgeError> {
    QUEUES.lock().get(id).map(|queue| queue.peer)
}

/// Whether this pipe or socket is still there.
pub fn exists(id: &BlobId) -> bool {
    QUEUES.lock().get(id).is_ok()
}

/// Bytes that wait to be read.
pub fn len(id: &BlobId) -> usize {
    QUEUES.lock().get(id).map_or(0, |queue| queue.bytes.len())
}

/// True if a message of any size can go, at least in part.
pub fn has_room(id: &BlobId, capacity: usize) -> bool {
    QUEUES.lock().get(id).map_or(true, |queue| queue.bytes.len() + ATOMIC <= capacity.min(queue.room))
}

/// The other end, the room, and the bytes that wait, for the kernel that comes after this one.
pub fn to_be_kept(id: &BlobId) -> Option<(BlobId, usize, Vec<u8>)> {
    let mut queues = QUEUES.lock();
    let queue = queues.get(id).ok()?;
    Some((queue.peer, queue.room, queue.bytes.next(usize::MAX).concat()))
}

/// A queue that the kernel before this one had. `account`: who had written into it.
pub fn take_back(id: &BlobId, (peer, room, bytes): (BlobId, usize, &[u8]), account: Account) -> Result<(), FsBridgeError> {
    connect(id, peer, account)?;
    let mut queues = QUEUES.lock();
    let queue = queues.get(id)?;
    queue.room = room;
    if !queue.bytes.make_room(bytes.len()) {
        return Err(FsBridgeError::NoMemory);
    }
    queue.bytes.push(bytes);
    // They were counted before: whoever has more than its share now only waits.
    queue.account.take_anyway(Kind::WaitingBytes, bytes.len());
    Ok(())
}

/// The queue holds `room` bytes at most from now on, and never less than one small message.
pub fn set_room(id: &BlobId, room: usize) {
    if let Ok(queue) = QUEUES.lock().get(id) {
        queue.room = room.max(ATOMIC);
    }
}

/// Adds `bytes`, or their beginning if there is no room for all. `WouldBlock` if nothing goes.
pub fn append(id: &BlobId, bytes: &[u8], capacity: usize) -> Result<usize, FsBridgeError> {
    QUEUES.lock().append(id, bytes, capacity)
}

/// Shows the next bytes, `most` at most, to `take`: they are in two pieces. They only leave the queue if it says yes.
/// `take` must not sleep.
pub fn read<T>(
    id: &BlobId,
    most: usize,
    consume: bool,
    take: impl FnOnce(&[u8], &[u8]) -> Result<T, FsBridgeError>,
) -> Result<T, FsBridgeError> {
    QUEUES.lock().read(id, most, consume, take).map(|(taken, _)| taken)
}

/// Copies the next bytes to a program. Returns how many, and the other end of the socket, as [`peer`] does.
pub fn read_to_user(id: &BlobId, to: u64, most: usize, consume: bool) -> Result<(usize, BlobId), FsBridgeError> {
    use crate::syscall::validation::copy_to_user;
    QUEUES.lock().read(id, most, consume, |first, second| {
        copy_to_user(to as *mut u8, first.as_ptr(), first.len()).map_err(|_| FsBridgeError::Fault)?;
        if !second.is_empty() {
            let to = to.checked_add(first.len() as u64).ok_or(FsBridgeError::Fault)?;
            copy_to_user(to as *mut u8, second.as_ptr(), second.len()).map_err(|_| FsBridgeError::Fault)?;
        }
        Ok(first.len() + second.len())
    })
}

/// The next bytes, for the kernel itself.
pub fn read_to_vec(id: &BlobId, most: usize, consume: bool) -> Result<Vec<u8>, FsBridgeError> {
    read(id, most, consume, |first, second| {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(first.len() + second.len()).map_err(|_| FsBridgeError::NoMemory)?;
        bytes.extend_from_slice(first);
        bytes.extend_from_slice(second);
        Ok(bytes)
    })
}

/// Forgets the queue of a pipe or socket that nobody has any more.
pub fn remove(id: &BlobId) {
    if let Some(number) = number_of(id) {
        QUEUES.lock().all.remove(&number);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syscall::fs_bridge::special::pseudo_blob::pseudo_blob_id;
    use crate::syscall::fs_bridge::{PSEUDO_EVENTFD_TAG, PSEUDO_PIPE_TAG, PSEUDO_SOCKET_TAG};

    const NOBODY: BlobId = BlobId([0; 32]);

    fn read_all(queues: &mut Queues, id: &BlobId, most: usize) -> Vec<u8> {
        queues.read(id, most, true, |a, b| Ok([a, b].concat())).unwrap().0
    }

    /// Against a simple model, with messages of every size, that go round the end of the buffer.
    #[test]
    fn bytes_come_out_as_they_went_in() {
        const CAPACITY: usize = 10_000;
        let (mut queues, id) = (Queues::new(), pseudo_blob_id(PSEUDO_PIPE_TAG, 7));
        queues.connect(&id, NOBODY, Account::default()).unwrap();
        let (mut model, mut next, mut random): (Vec<u8>, u32, u64) = (Vec::new(), 0, 0x9E37_79B9_7F4A_7C15);
        let mut refused = 0;
        for _ in 0..30_000 {
            random = random.wrapping_mul(0xD1B5_4A32_D192_ED03).rotate_left(23);
            let size = (random >> 20) as usize % [10, 5000, 12_000][random as usize % 3];
            if random & 0x100 != 0 {
                let bytes: Vec<u8> = (0..size as u32).map(|i| (next.wrapping_add(i)).wrapping_mul(0x9E37_79B1).to_be_bytes()[0]).collect();
                let room = CAPACITY - model.len();
                match queues.append(&id, &bytes, CAPACITY) {
                    Ok(sent) => {
                        assert_eq!(sent, size.min(room));
                        assert!(sent == size || size > ATOMIC, "a small message is never cut");
                        model.extend_from_slice(&bytes[..sent]);
                        next = next.wrapping_add(sent as u32);
                    }
                    Err(FsBridgeError::WouldBlock) => {
                        assert!(room == 0 || size > room);
                        refused += 1;
                    }
                    Err(_) => panic!("append"),
                }
            } else {
                let expected: Vec<u8> = model[..size.min(model.len())].to_vec();
                assert_eq!(queues.read(&id, size, false, |a, b| Ok([a, b].concat())).ok(), Some((expected.clone(), NOBODY)));
                assert_eq!(read_all(&mut queues, &id, size), expected);
                model.drain(..expected.len());
            }
            assert_eq!(queues.get(&id).unwrap().bytes.len(), model.len());
        }
        assert!(refused > 100);
    }

    /// What waits is there again, in its order, and with the room that there was.
    #[test]
    fn the_next_kernel_has_the_same_bytes() {
        let id = pseudo_blob_id(PSEUDO_PIPE_TAG, 0xFFFF_0001);
        let peer = pseudo_blob_id(PSEUDO_SOCKET_TAG, 0xFFFF_0002);
        connect(&id, peer, Account::default()).unwrap();
        set_room(&id, 9000);
        // Round the end of the buffer.
        append(&id, &[7; 6000], 60_000).unwrap();
        read_to_vec(&id, 5000, true).unwrap();
        append(&id, &[8; 7000], 60_000).unwrap();
        let (other, room, bytes) = to_be_kept(&id).unwrap();
        assert!(other == peer && room == 9000 && bytes == [[7; 1000].as_slice(), &[8; 7000]].concat());
        remove(&id);
        assert!(to_be_kept(&id).is_none());
        take_back(&id, (other, room, &bytes), Account::default()).unwrap();
        assert!(super::peer(&id).ok() == Some(peer) && len(&id) == 8000);
        assert!(matches!(append(&id, &[1; 2000], 60_000), Err(FsBridgeError::WouldBlock)));
        assert_eq!(read_to_vec(&id, 60_000, true).unwrap(), bytes);
        remove(&id);
    }

    /// The program gave a bad address: nothing is lost.
    #[test]
    fn bytes_stay_if_nobody_could_take_them() {
        let (mut queues, id) = (Queues::new(), pseudo_blob_id(PSEUDO_SOCKET_TAG, 8));
        queues.connect(&id, NOBODY, Account::default()).unwrap();
        queues.append(&id, b"hello", 100).unwrap();
        let failed: Result<((), _), _> = queues.read(&id, 5, true, |_, _| Err(FsBridgeError::Fault));
        assert!(matches!(failed, Err(FsBridgeError::Fault)));
        assert_eq!(read_all(&mut queues, &id, 100), b"hello");
    }

    #[test]
    fn each_one_has_its_own_bytes_and_peer() {
        let mut queues = Queues::new();
        let ids: Vec<BlobId> = [9, 3, 200, 1, 57].map(|number| pseudo_blob_id(PSEUDO_SOCKET_TAG, number)).to_vec();
        for (i, id) in ids.iter().enumerate() {
            queues.connect(id, ids[(i + 1) % 5], Account::default()).unwrap();
            queues.append(id, &[i as u8; 3], 100).unwrap();
        }
        queues.all.remove(&number_of(&ids[1]).unwrap()).unwrap();
        for (i, id) in ids.iter().enumerate().filter(|(i, _)| *i != 1) {
            assert_eq!(queues.get(id).ok().map(|queue| queue.peer), Some(ids[(i + 1) % 5]));
            assert_eq!(read_all(&mut queues, id, 100), [i as u8; 3]);
        }
        assert!(matches!(queues.append(&ids[1], b"x", 100), Err(FsBridgeError::NotFound)));
        // Neither a file nor another kind of object has a queue.
        for other in [NOBODY, BlobId([7; 32]), pseudo_blob_id(PSEUDO_EVENTFD_TAG, 9)] {
            assert!(queues.connect(&other, NOBODY, Account::default()).is_err() && queues.get(&other).is_err());
        }
    }

    /// A fault comes while bytes change side: whether they have is told by where they are, before the write and after it.
    #[test]
    fn a_step_that_was_cut_is_known() {
        let (mut queues, id) = (Queues::new(), pseudo_blob_id(PSEUDO_PIPE_TAG, 5));
        queues.connect(&id, NOBODY, Account::default()).unwrap();
        queues.append(&id, &[1; 100], 1000).unwrap();
        for so_far in [0, 4096] {
            let begin = |queues: &mut Queues| {
                let (number, bytes) = (number_of(&id).unwrap(), &queues.get(&id).unwrap().bytes);
                let step = UnderWay { thread: 7, number, come: bytes.come(), out: bytes.out(), so_far };
                queues.under_way = Some(step);
            };
            begin(&mut queues);
            assert_eq!((queues.moved_for(7), queues.moved_for(8)), (Some(so_far), None));
            queues.append(&id, &[2; 64], 1000).unwrap();
            assert_eq!(queues.moved_for(7), Some(so_far + 64));
            begin(&mut queues);
            read_all(&mut queues, &id, 30);
            assert_eq!(queues.moved_for(7), Some(so_far + 30));
        }
    }

    #[test]
    fn a_queue_gives_its_memory_back() {
        let (mut queues, id) = (Queues::new(), pseudo_blob_id(PSEUDO_PIPE_TAG, 1));
        queues.connect(&id, NOBODY, Account::default()).unwrap();
        queues.append(&id, &[1; 60_000], 65_536).unwrap();
        assert_eq!(read_all(&mut queues, &id, 59_999).len(), 59_999);
        assert!(queues.get(&id).unwrap().bytes.capacity() >= 60_000);
        read_all(&mut queues, &id, 1);
        assert_eq!(queues.get(&id).unwrap().bytes.capacity(), 0);
    }
}
