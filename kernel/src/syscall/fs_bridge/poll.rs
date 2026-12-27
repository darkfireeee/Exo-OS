//! # syscall/fs_bridge/poll.rs

#![allow(unused_imports)]
use crate::security::shares::{Asker, Charge, Kind};
use super::*;
use alloc::vec::Vec;
use core::mem::size_of;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

use crate::fs::exofs::core::BlobId;
use crate::fs::exofs::syscall::object_fd::{open_flags, OBJECT_TABLE};
use crate::syscall::validation::{copy_from_user, copy_to_user, read_user_typed, write_user_typed};

#[inline]
pub fn set_fdset_bit(set: &mut [u8], fd: usize, present: bool) {
    let byte = fd / 8;
    let bit = fd % 8;
    if byte >= set.len() {
        return;
    }
    let mask = 1u8 << bit;
    if present {
        set[byte] |= mask;
    } else {
        set[byte] &= !mask;
    }
}

#[inline]
pub fn fdset_bit(set: &[u8], fd: usize) -> bool {
    let byte = fd / 8;
    let bit = fd % 8;
    byte < set.len() && (set[byte] & (1u8 << bit)) != 0
}

/// The longest sleep of a program that waits for a network socket. `network_server` says when something comes: this is
/// for the day when it cannot.
pub const LONGEST_NET_SLEEP_NS: u64 = 100_000_000;

/// How long a program that waits for `fd` may sleep before it looks again. [`notify_io_event`] wakes it before.
fn longest_sleep_ns(fd: u32, pid: u32) -> u64 {
    const NOBODY_TELLS: u64 = 2_000_000;
    const SOMEBODY_TELLS: u64 = 1_000_000_000;
    let Ok(res) = resolve_fd(pid, fd) else {
        return SOMEBODY_TELLS;
    };
    if is_tty_handle(res.handle) {
        return NOBODY_TELLS;
    }
    match OBJECT_TABLE.get(res.handle) {
        Ok(entry) if is_pseudo_blob(&entry.blob_id, PSEUDO_NET_SOCKET_TAG) => LONGEST_NET_SLEEP_NS,
        // Nothing tells when a timer is due, or when a blocked signal or the end of a process comes.
        Ok(entry) if matches!(KernelFdKind::classify(entry.blob_id), KernelFdKind::Event(_)) => NOBODY_TELLS,
        _ => SOMEBODY_TELLS,
    }
}

fn fd_blob_id(fd: u32, pid: u32) -> Option<BlobId> {
    let res = resolve_fd(pid, fd).ok()?;
    if is_tty_handle(res.handle) {
        return None;
    }
    OBJECT_TABLE.get(res.handle).ok().map(|e| e.blob_id)
}

/// `epoll_create1(flags)`.
#[inline]
pub fn fs_epoll_create1(flags: u32, pid: u32) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if flags & !EPOLL_CLOEXEC != 0 {
        return Err(FsBridgeError::Invalid);
    }
    let blob_id = next_pseudo_blob(PSEUDO_EPOLL_TAG);
    ensure_blob_exists(blob_id)?;
    let fd = OBJECT_TABLE
        .open(blob_id, open_flags::O_RDWR, 0, 0, pid as u64)
        .map_err(exofs_to_bridge_error)?;
    if process_has_fd_table(pid) {
        if let Some(logical_fd) =
            install_process_fd(pid, fd as u64, fd_table_flags(flags, open_flags::O_RDWR))
        {
            Ok(logical_fd as i64)
        } else {
            let _ = OBJECT_TABLE.close(fd);
            Err(FsBridgeError::NoMemory)
        }
    } else {
        Ok(fd as i64)
    }
}

#[derive(Clone, Copy)]
struct EpollWatch {
    pid: u32,
    ep_blob: BlobId,
    fd: u32,
    events: u32,
    data: u64,
    armed: bool,
    last_mask: u32,
    last_edge_gen: u64,
}

pub const MAX_EPOLL_WATCHES_PER_PID: usize = 512;

/// A watch, and what it costs to its user.
struct Kept {
    watch: EpollWatch,
    _place: Charge,
}

impl core::ops::Deref for Kept {
    type Target = EpollWatch;

    fn deref(&self) -> &EpollWatch {
        &self.watch
    }
}

impl core::ops::DerefMut for Kept {
    fn deref_mut(&mut self) -> &mut EpollWatch {
        &mut self.watch
    }
}

static EPOLL_WATCHES: Mutex<Vec<Kept>> = Mutex::new(Vec::new());

pub fn remove_epoll_watches_for_fd(pid: u32, fd: u32) {
    let mut watches = EPOLL_WATCHES.lock();
    let mut i = 0;
    while i < watches.len() {
        if watches[i].pid == pid && watches[i].fd == fd {
            watches.swap_remove(i);
        } else {
            i += 1;
        }
    }
}

pub fn remove_epoll_watches_for_blob(ep_blob: BlobId) {
    let mut watches = EPOLL_WATCHES.lock();
    let mut i = 0;
    while i < watches.len() {
        if watches[i].ep_blob == ep_blob {
            watches.swap_remove(i);
        } else {
            i += 1;
        }
    }
}

#[cfg(test)]
pub fn epoll_watch_count() -> usize {
    EPOLL_WATCHES.lock().len()
}

pub fn epoll_has_ready_watch(ep_blob: BlobId, pid: u32) -> bool {
    let snapshot: Vec<EpollWatch> = {
        let watches = EPOLL_WATCHES.lock();
        let mut out = Vec::new();
        for w in watches.iter() {
            if w.pid == pid && w.ep_blob == ep_blob && w.armed && out.try_reserve(1).is_ok() {
                out.push(w.watch);
            }
        }
        out
    };
    for w in snapshot {
        if let Ok(mask) = fd_readiness_mask(w.fd, pid) {
            let interest = (w.events & (EPOLLIN | EPOLLOUT | EPOLLRDHUP)) | EPOLLERR | EPOLLHUP;
            let active = mask & interest;
            if active == 0 {
                continue;
            }
            if (w.events & EPOLLET) != 0 {
                let cur_edge = fd_blob_id(w.fd, pid).map(blob_edge_gen).unwrap_or(0);
                let effective_last = w.last_mask & active;
                if (active & !effective_last) != 0 || cur_edge != w.last_edge_gen {
                    return true;
                }
            } else {
                return true;
            }
        }
    }
    false
}

/// `epoll_ctl(epfd, op, fd, event)`.
#[inline]
pub fn fs_epoll_ctl(
    epfd: u32,
    op: i32,
    fd: u32,
    event_ptr: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    let ep_obj = resolve_fd(pid, epfd)?.handle;
    let target_obj = resolve_fd(pid, fd)?.handle;
    if is_tty_handle(ep_obj) || is_tty_handle(target_obj) {
        return Err(FsBridgeError::Invalid);
    }
    let ep_entry = OBJECT_TABLE.get(ep_obj).map_err(exofs_to_bridge_error)?;
    if !is_pseudo_blob(&ep_entry.blob_id, PSEUDO_EPOLL_TAG) {
        return Err(FsBridgeError::Invalid);
    }
    let target_entry = OBJECT_TABLE
        .get(target_obj)
        .map_err(exofs_to_bridge_error)?;
    if fd == epfd
        || target_entry.blob_id == ep_entry.blob_id
        || is_pseudo_blob(&target_entry.blob_id, PSEUDO_EPOLL_TAG)
    {
        return Err(FsBridgeError::Invalid);
    }
    let parsed_ev = if op == EPOLL_CTL_ADD || op == EPOLL_CTL_MOD {
        if event_ptr == 0 {
            return Err(FsBridgeError::Fault);
        }
        Some(read_user_typed::<LinuxEpollEvent>(event_ptr).map_err(|_| FsBridgeError::Fault)?)
    } else {
        None
    };
    let asker = Asker::of(pid);
    let mut watches = EPOLL_WATCHES.lock();
    let existing_pos = watches
        .iter()
        .position(|w| w.pid == pid && w.ep_blob == ep_entry.blob_id && w.fd == fd);
    match op {
        EPOLL_CTL_ADD => {
            if existing_pos.is_some() {
                return Err(FsBridgeError::Exists);
            }
            let place = asker.place(Kind::EpollWatches, watches.len()).ok_or(FsBridgeError::NoSpace)?;
            let pid_watches = watches.iter().filter(|w| w.pid == pid).count();
            if pid_watches >= MAX_EPOLL_WATCHES_PER_PID {
                return Err(FsBridgeError::NoSpace);
            }
            let ev = parsed_ev.ok_or(FsBridgeError::Invalid)?;
            let ev_events = ev.events;
            let ev_data = ev.data;
            watches
                .try_reserve(1)
                .map_err(|_| FsBridgeError::NoMemory)?;
            watches.push(Kept { _place: place, watch: EpollWatch {
                pid,
                ep_blob: ep_entry.blob_id,
                fd,
                events: ev_events,
                data: ev_data,
                armed: true,
                last_mask: 0,
                last_edge_gen: 0,
            } });
        }
        EPOLL_CTL_MOD => {
            let pos = existing_pos.ok_or(FsBridgeError::NotFound)?;
            let ev = parsed_ev.ok_or(FsBridgeError::Invalid)?;
            let ev_events = ev.events;
            let ev_data = ev.data;
            watches[pos].events = ev_events;
            watches[pos].data = ev_data;
            watches[pos].armed = true;
            watches[pos].last_mask = 0;
            watches[pos].last_edge_gen = 0;
        }
        EPOLL_CTL_DEL => {
            let pos = existing_pos.ok_or(FsBridgeError::NotFound)?;
            watches.swap_remove(pos);
        }
        _ => return Err(FsBridgeError::Invalid),
    }
    drop(watches);
    notify_io_event(Some(ep_entry.blob_id));
    Ok(0)
}

/// `epoll_wait(epfd, events, maxevents, timeout)`.
#[inline]
pub fn fs_epoll_wait(
    epfd: u32,
    events_ptr: u64,
    maxevents: i32,
    timeout: i32,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    let timeout_ns = if timeout < 0 {
        None
    } else {
        Some((timeout as u64).saturating_mul(1_000_000))
    };
    fs_epoll_wait_ns(epfd, events_ptr, maxevents, timeout_ns, pid)
}

/// Nanosecond-precision `epoll_wait` / `epoll_pwait2` core.
pub fn fs_epoll_wait_ns(
    epfd: u32,
    events_ptr: u64,
    maxevents: i32,
    timeout_ns: Option<u64>,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if events_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }
    if maxevents <= 0 {
        return Err(FsBridgeError::Invalid);
    }
    let ep_obj = resolve_fd(pid, epfd)?.handle;
    if is_tty_handle(ep_obj) {
        return Err(FsBridgeError::Invalid);
    }
    let ep_entry = OBJECT_TABLE.get(ep_obj).map_err(exofs_to_bridge_error)?;
    if !is_pseudo_blob(&ep_entry.blob_id, PSEUDO_EPOLL_TAG) {
        return Err(FsBridgeError::Invalid);
    }

    let deadline_ns = timeout_ns.map(|ns| {
        crate::scheduler::timer::clock::monotonic_ns().saturating_add(ns)
    });

    loop {
        let gen = io_wait_gen();
        let snapshot: Vec<EpollWatch> = {
            let watches = EPOLL_WATCHES.lock();
            let mut out = Vec::new();
            for w in watches.iter() {
                if w.pid == pid && w.ep_blob == ep_entry.blob_id {
                    if out.try_reserve(1).is_ok() {
                        out.push(w.watch);
                    }
                }
            }
            out
        };

        let mut ready = 0usize;
        let max_out = (maxevents as usize).min(1024);
        let mut longest = u64::MAX;
        let mut updates: Vec<(u32, bool, u32, u64)> = Vec::new();

        for w in snapshot {
            if !w.armed {
                continue;
            }
            longest = longest.min(longest_sleep_ns(w.fd, pid));
            match fd_readiness_mask(w.fd, pid) {
                Ok(mask) => {
                    let interest =
                        (w.events & (EPOLLIN | EPOLLOUT | EPOLLRDHUP)) | EPOLLERR | EPOLLHUP;
                    let active = mask & interest;
                    let is_et = (w.events & EPOLLET) != 0;
                    let cur_edge = if is_et {
                        fd_blob_id(w.fd, pid).map(blob_edge_gen).unwrap_or(0)
                    } else {
                        0
                    };

                    if is_et {
                        // Drop bits that are no longer asserted so future 0->1 transitions trigger.
                        let cleared_last = w.last_mask & active;
                        let edge_fire = active != 0
                            && ((active & !cleared_last) != 0 || cur_edge != w.last_edge_gen);
                        if !edge_fire {
                            if cleared_last != w.last_mask && updates.try_reserve(1).is_ok() {
                                updates.push((w.fd, w.armed, cleared_last, w.last_edge_gen));
                            }
                            continue;
                        }
                    }

                    if active != 0 && ready < max_out {
                        let addr = events_ptr
                            .checked_add(
                                (ready as u64).saturating_mul(size_of::<LinuxEpollEvent>() as u64),
                            )
                            .ok_or(FsBridgeError::Fault)?;
                        write_user_typed(
                            addr,
                            LinuxEpollEvent {
                                events: active,
                                data: w.data,
                            },
                        )
                        .map_err(|_| FsBridgeError::Fault)?;
                        ready += 1;

                        let next_armed = (w.events & EPOLLONESHOT) == 0;
                        let next_last = if is_et { active } else { 0 };
                        let next_edge = if is_et { cur_edge } else { 0 };
                        if (!next_armed || is_et) && updates.try_reserve(1).is_ok() {
                            updates.push((w.fd, next_armed, next_last, next_edge));
                        }
                    }
                }
                Err(_) => {
                    let mut watches = EPOLL_WATCHES.lock();
                    if let Some(pos) = watches
                        .iter()
                        .position(|x| x.pid == pid && x.ep_blob == ep_entry.blob_id && x.fd == w.fd)
                    {
                        watches.swap_remove(pos);
                    }
                }
            }
        }

        if !updates.is_empty() {
            let mut watches = EPOLL_WATCHES.lock();
            for (u_fd, u_armed, u_last, u_edge) in updates {
                if let Some(w) = watches
                    .iter_mut()
                    .find(|x| x.pid == pid && x.ep_blob == ep_entry.blob_id && x.fd == u_fd)
                {
                    w.armed = u_armed;
                    w.last_mask = u_last;
                    w.last_edge_gen = u_edge;
                }
            }
        }

        if ready > 0 || timeout_ns == Some(0) {
            return Ok(ready as i64);
        }

        if !wait_for_io_event(gen, deadline_ns, longest.min(1_000_000_000))? {
            return Ok(0);
        }
    }
}

/// `poll(fds, nfds, timeout)`.
#[inline]
pub fn fs_poll(fds_ptr: u64, nfds: usize, timeout: i32, pid: u32) -> Result<i64, FsBridgeError> {
    let timeout_ns = if timeout < 0 {
        None
    } else {
        Some((timeout as u64).saturating_mul(1_000_000))
    };
    fs_poll_ns(fds_ptr, nfds, timeout_ns, pid)
}

/// Nanosecond-precision `poll` / `ppoll` core.
pub fn fs_poll_ns(
    fds_ptr: u64,
    nfds: usize,
    timeout_ns: Option<u64>,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if nfds > 1024 {
        return Err(FsBridgeError::Invalid);
    }
    if nfds == 0 {
        match timeout_ns {
            Some(0) => return Ok(0),
            Some(ns) => {
                if !crate::scheduler::timer::sleep::sleep_ns_if(ns, || !crate::scheduler::timer::sleep::is_interrupted()) {
                    return Err(FsBridgeError::Interrupted);
                }
                return Ok(0);
            }
            None => loop {
                if !crate::scheduler::timer::sleep::sleep_ns_if(1_000_000_000, || !crate::scheduler::timer::sleep::is_interrupted()) {
                    return Err(FsBridgeError::Interrupted);
                }
            },
        }
    }
    if fds_ptr == 0 {
        return Err(FsBridgeError::Fault);
    }

    let deadline_ns = timeout_ns.map(|ns| {
        crate::scheduler::timer::clock::monotonic_ns().saturating_add(ns)
    });

    loop {
        let gen = io_wait_gen();
        let mut ready = 0i64;
        let mut longest = u64::MAX;
        let mut i = 0usize;
        while i < nfds {
            let addr = fds_ptr
                .checked_add((i as u64).saturating_mul(size_of::<LinuxPollFd>() as u64))
                .ok_or(FsBridgeError::Fault)?;
            let mut pfd = read_user_typed::<LinuxPollFd>(addr).map_err(|_| FsBridgeError::Fault)?;
            pfd.revents = 0;
            if pfd.fd >= 0 {
                longest = longest.min(longest_sleep_ns(pfd.fd as u32, pid));
                match fd_readiness_mask(pfd.fd as u32, pid) {
                    Ok(mask) => {
                        if (mask & EPOLLIN) != 0 && (pfd.events & POLLIN) != 0 {
                            pfd.revents |= POLLIN;
                        }
                        if (mask & EPOLLOUT) != 0 && (pfd.events & POLLOUT) != 0 {
                            pfd.revents |= POLLOUT;
                        }
                        if (mask & EPOLLRDHUP) != 0 && (pfd.events & POLLRDHUP) != 0 {
                            pfd.revents |= POLLRDHUP;
                        }
                        if (mask & EPOLLERR) != 0 {
                            pfd.revents |= POLLERR;
                        }
                        if (mask & EPOLLHUP) != 0 {
                            pfd.revents |= POLLHUP;
                        }
                    }
                    Err(_) => {
                        pfd.revents |= POLLNVAL;
                    }
                }
            }
            if pfd.revents != 0 {
                ready += 1;
            }
            write_user_typed(addr, pfd).map_err(|_| FsBridgeError::Fault)?;
            i += 1;
        }
        if ready > 0 || timeout_ns == Some(0) {
            return Ok(ready);
        }
        if !wait_for_io_event(gen, deadline_ns, longest.min(1_000_000_000))? {
            return Ok(0);
        }
    }
}

/// `select(nfds, readfds, writefds, exceptfds, timeout)`.
#[inline]
pub fn fs_select(
    nfds: usize,
    readfds_ptr: u64,
    writefds_ptr: u64,
    exceptfds_ptr: u64,
    timeout_ptr: u64,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    let timeout_ns: Option<u64> = if timeout_ptr == 0 {
        None
    } else {
        let tv = read_user_typed::<LinuxTimeval>(timeout_ptr).map_err(|_| FsBridgeError::Fault)?;
        if tv.tv_sec < 0 || tv.tv_usec < 0 || tv.tv_usec >= 1_000_000 {
            return Err(FsBridgeError::Invalid);
        }
        Some(
            (tv.tv_sec as u64)
                .saturating_mul(1_000_000_000)
                .saturating_add((tv.tv_usec as u64).saturating_mul(1_000)),
        )
    };
    fs_select_ns(nfds, readfds_ptr, writefds_ptr, exceptfds_ptr, timeout_ns, pid)
}

/// Nanosecond-precision `select` / `pselect6` core.
pub fn fs_select_ns(
    nfds: usize,
    readfds_ptr: u64,
    writefds_ptr: u64,
    exceptfds_ptr: u64,
    timeout_ns: Option<u64>,
    pid: u32,
) -> Result<i64, FsBridgeError> {
    if !is_fs_ready() {
        return Err(FsBridgeError::NotReady);
    }
    if nfds > 1024 {
        return Err(FsBridgeError::Invalid);
    }
    let bytes = nfds.saturating_add(7) / 8;
    let mut orig_read = vec_with_zeroes(bytes)?;
    let mut orig_write = vec_with_zeroes(bytes)?;
    let mut orig_except = vec_with_zeroes(bytes)?;

    if readfds_ptr != 0 && bytes != 0 {
        copy_from_user(orig_read.as_mut_ptr(), readfds_ptr as *const u8, bytes)
            .map_err(|_| FsBridgeError::Fault)?;
    }
    if writefds_ptr != 0 && bytes != 0 {
        copy_from_user(orig_write.as_mut_ptr(), writefds_ptr as *const u8, bytes)
            .map_err(|_| FsBridgeError::Fault)?;
    }
    if exceptfds_ptr != 0 && bytes != 0 {
        copy_from_user(orig_except.as_mut_ptr(), exceptfds_ptr as *const u8, bytes)
            .map_err(|_| FsBridgeError::Fault)?;
    }

    let deadline_ns = timeout_ns.map(|ns| {
        crate::scheduler::timer::clock::monotonic_ns().saturating_add(ns)
    });
    let mut out_read = vec_with_zeroes(bytes)?;
    let mut out_write = vec_with_zeroes(bytes)?;
    let mut out_except = vec_with_zeroes(bytes)?;

    let ready = loop {
        let gen = io_wait_gen();
        out_read.fill(0);
        out_write.fill(0);
        out_except.fill(0);
        let mut ready = 0i64;
        let mut longest = u64::MAX;
        let mut fd = 0usize;
        while fd < nfds {
            let check_r = readfds_ptr != 0 && fdset_bit(&orig_read, fd);
            let check_w = writefds_ptr != 0 && fdset_bit(&orig_write, fd);
            let check_e = exceptfds_ptr != 0 && fdset_bit(&orig_except, fd);
            if check_r || check_w || check_e {
                longest = longest.min(longest_sleep_ns(fd as u32, pid));
                let mask = fd_readiness_mask(fd as u32, pid)?;
                if check_r && (mask & (EPOLLIN | EPOLLHUP | EPOLLERR)) != 0 {
                    set_fdset_bit(&mut out_read, fd, true);
                    ready += 1;
                }
                if check_w && (mask & (EPOLLOUT | EPOLLERR)) != 0 {
                    set_fdset_bit(&mut out_write, fd, true);
                    ready += 1;
                }
                if check_e && (mask & EPOLLERR) != 0 {
                    set_fdset_bit(&mut out_except, fd, true);
                    ready += 1;
                }
            }
            fd += 1;
        }
        if ready > 0 || timeout_ns == Some(0) {
            break ready;
        }
        if !wait_for_io_event(gen, deadline_ns, longest.min(1_000_000_000))? {
            break 0;
        }
    };

    if readfds_ptr != 0 && bytes != 0 {
        copy_to_user(readfds_ptr as *mut u8, out_read.as_ptr(), bytes)
            .map_err(|_| FsBridgeError::Fault)?;
    }
    if writefds_ptr != 0 && bytes != 0 {
        copy_to_user(writefds_ptr as *mut u8, out_write.as_ptr(), bytes)
            .map_err(|_| FsBridgeError::Fault)?;
    }
    if exceptfds_ptr != 0 && bytes != 0 {
        copy_to_user(exceptfds_ptr as *mut u8, out_except.as_ptr(), bytes)
            .map_err(|_| FsBridgeError::Fault)?;
    }
    Ok(ready)
}
