//! Unit tests of `memory_server`.

use exo_memory_server::allocator::{QuotaTable, DEFAULT_LIMIT_BYTES, MAX_QUOTA_ENTRIES};
use exo_memory_server::dispatch_request_with;
use exo_memory_server::ipc_bridge::{
    MEMORY_MSG_ALLOC, MEMORY_MSG_CLEANUP_PID, MEMORY_MSG_FREE, MEMORY_MSG_HEARTBEAT,
    MEMORY_MSG_PROTECT, MEMORY_MSG_QUERY, MEMORY_MSG_QUOTA_QUERY, MEMORY_MSG_QUOTA_SET,
    MEMORY_MSG_SHM_ATTACH, MEMORY_MSG_SHM_CREATE, MEMORY_MSG_SHM_DESTROY, MEMORY_MSG_STATS,
    SERVER_ENDPOINT_ID,
};
use exo_memory_server::mmap_service::{MemoryOps, MemoryService, PAGE_SIZE};

struct MockMemoryOps {
    next_addr: u64,
    mapped: Vec<(u32, u64, u64, u32, u64)>,
    unmapped: Vec<(u32, u64, u64)>,
    protected: Vec<(u32, u64, u64, u32)>,
    shared: Vec<(u32, u64, u32, u64, u32, u64)>,
    fail_munmap_pid: Option<(u32, i64)>,
    fail_mprotect_pid: Option<(u32, i64)>,
}

impl MockMemoryOps {
    fn new() -> Self {
        Self {
            next_addr: 0x1000_0000,
            mapped: Vec::new(),
            unmapped: Vec::new(),
            protected: Vec::new(),
            shared: Vec::new(),
            fail_munmap_pid: None,
            fail_mprotect_pid: None,
        }
    }
}

impl MemoryOps for MockMemoryOps {
    fn map_pid(&mut self, target_pid: u32, _hint: u64, len: u64, prot: u32, flags: u64) -> i64 {
        let addr = self.next_addr;
        self.next_addr += len.max(PAGE_SIZE) + PAGE_SIZE;
        self.mapped.push((target_pid, addr, len, prot, flags));
        addr as i64
    }

    fn munmap_pid(&mut self, target_pid: u32, addr: u64, len: u64) -> i64 {
        self.unmapped.push((target_pid, addr, len));
        if let Some((pid, err)) = self.fail_munmap_pid {
            if pid == target_pid {
                return err;
            }
        }
        0
    }

    fn mprotect_pid(&mut self, target_pid: u32, addr: u64, len: u64, prot: u32) -> i64 {
        self.protected.push((target_pid, addr, len, prot));
        if let Some((pid, err)) = self.fail_mprotect_pid {
            if pid == target_pid {
                return err;
            }
        }
        0
    }

    fn share_range(
        &mut self,
        src_pid: u32,
        src_addr: u64,
        dst_pid: u32,
        len: u64,
        prot: u32,
        dst_hint: u64,
    ) -> i64 {
        let addr = if dst_hint != 0 {
            dst_hint
        } else {
            let a = self.next_addr;
            self.next_addr += len.max(PAGE_SIZE) + PAGE_SIZE;
            a
        };
        self.shared
            .push((src_pid, src_addr, dst_pid, len, prot, addr));
        addr as i64
    }
}

fn alloc_payload(size: u64, prot: u32, flags: u32) -> [u8; 16] {
    let mut p = [0u8; 16];
    p[0..8].copy_from_slice(&size.to_le_bytes());
    p[8..12].copy_from_slice(&prot.to_le_bytes());
    p[12..16].copy_from_slice(&flags.to_le_bytes());
    p
}

fn shm_create_payload(size: u64, prot: u32, flags: u32, allowed_pid: u32) -> [u8; 20] {
    let mut p = [0u8; 20];
    p[0..8].copy_from_slice(&size.to_le_bytes());
    p[8..12].copy_from_slice(&prot.to_le_bytes());
    p[12..16].copy_from_slice(&flags.to_le_bytes());
    p[16..20].copy_from_slice(&allowed_pid.to_le_bytes());
    p
}

#[test]
fn test_quota_table_rejects_pid0_and_reclaims_default_slots() {
    let mut q = QuotaTable::new();
    assert_eq!(q.reserve(0, PAGE_SIZE), Err(exo_syscall_abi::EINVAL));
    assert_eq!(q.set_limit(0, PAGE_SIZE), Err(exo_syscall_abi::EINVAL));
    assert_eq!(q.snapshot(0), Err(exo_syscall_abi::EINVAL));

    // Custom limit pins a slot; resetting unused PID back to default reclaims it.
    q.set_limit(42, 64 * PAGE_SIZE).unwrap();
    assert_eq!(q.active_entries(), 1);
    q.set_limit(42, DEFAULT_LIMIT_BYTES).unwrap();
    assert_eq!(q.active_entries(), 0);

    // Filling all 64 slots enforces ENOSPC; remove_pid frees idle custom-limit slots.
    for pid in 10u32..(10 + MAX_QUOTA_ENTRIES as u32) {
        q.set_limit(pid, 8 * PAGE_SIZE).unwrap();
    }
    assert_eq!(q.set_limit(999, 8 * PAGE_SIZE), Err(exo_syscall_abi::ENOSPC));
    assert!(q.remove_pid(10));
    assert!(q.set_limit(999, 8 * PAGE_SIZE).is_ok());
}

#[test]
fn test_memory_server_confinement_wx_and_flag_smuggling_denied() {
    let mut svc = MemoryService::new();
    let mut ops = MockMemoryOps::new();
    let rw = (exo_syscall_abi::PROT_READ | exo_syscall_abi::PROT_WRITE) as u32;
    let ok_p = alloc_payload(PAGE_SIZE, rw, 0);

    // sender_pid == 0 rejected globally (including heartbeat and SHM create).
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 0, exo_syscall_abi::SVC_UNKNOWN, 0, 5, MEMORY_MSG_HEARTBEAT, &[]).status,
        exo_syscall_abi::EACCES
    );
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 0, exo_syscall_abi::SVC_UNKNOWN, 0, 5, MEMORY_MSG_SHM_CREATE, &ok_p).status,
        exo_syscall_abi::EACCES
    );

    // SANDBOX_FULL denied everywhere; NO_RING1_CRITICAL_IPC denied on non-heartbeat ops.
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            20,
            exo_syscall_abi::SVC_UNKNOWN,
            exo_syscall_abi::EXO_RESTRICT_SANDBOX_FULL,
            5,
            MEMORY_MSG_HEARTBEAT,
            &[]
        )
        .status,
        exo_syscall_abi::EPERM
    );
    assert_eq!(
        dispatch_request_with(
            &mut svc,
            &mut ops,
            20,
            exo_syscall_abi::SVC_UNKNOWN,
            exo_syscall_abi::EXO_RESTRICT_NO_RING1_CRITICAL_IPC,
            5,
            MEMORY_MSG_ALLOC,
            &ok_p
        )
        .status,
        exo_syscall_abi::EPERM
    );

    // W^X: PROT_EXEC is strictly denied with EPERM on alloc and protect.
    let rwx = (exo_syscall_abi::PROT_READ
        | exo_syscall_abi::PROT_WRITE
        | exo_syscall_abi::PROT_EXEC) as u32;
    let exec_p = alloc_payload(PAGE_SIZE, rwx, 0);
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 20, exo_syscall_abi::SVC_VFS_SERVER, 0, 5, MEMORY_MSG_ALLOC, &exec_p).status,
        exo_syscall_abi::EPERM
    );
    // Unknown prot bits rejected with EINVAL.
    let bad_prot = alloc_payload(PAGE_SIZE, 0x8000, 0);
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 20, exo_syscall_abi::SVC_VFS_SERVER, 0, 5, MEMORY_MSG_ALLOC, &bad_prot).status,
        exo_syscall_abi::EINVAL
    );

    // Flag smuggling: passing MAP_SHARED or MAP_FIXED into Private alloc is rejected!
    let smuggle_shared = alloc_payload(PAGE_SIZE, rw, exo_syscall_abi::MAP_SHARED as u32);
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 20, exo_syscall_abi::SVC_VFS_SERVER, 0, 5, MEMORY_MSG_ALLOC, &smuggle_shared).status,
        exo_syscall_abi::EINVAL
    );
    let smuggle_fixed = alloc_payload(PAGE_SIZE, rw, exo_syscall_abi::MAP_FIXED as u32);
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 20, exo_syscall_abi::SVC_VFS_SERVER, 0, 5, MEMORY_MSG_ALLOC, &smuggle_fixed).status,
        exo_syscall_abi::EINVAL
    );
    assert!(ops.mapped.is_empty(), "denied requests must never invoke map_pid");
}

#[test]
fn test_memory_server_shm_acl_multi_mprotect_rollback_and_peer_query() {
    let mut svc = MemoryService::new();
    svc.seed_entropy(0xCAFE_BABE_1234_5678);
    let mut ops = MockMemoryOps::new();
    let rw = (exo_syscall_abi::PROT_READ | exo_syscall_abi::PROT_WRITE) as u32;
    let ro = exo_syscall_abi::PROT_READ as u32;

    // Owner PID 10 creates 2-page SHM allowing peer PID 20.
    let create_p = shm_create_payload(PAGE_SIZE + 1, rw, 0, 20);
    let rep = dispatch_request_with(
        &mut svc,
        &mut ops,
        10,
        exo_syscall_abi::SVC_FB_SERVER,
        0,
        5,
        MEMORY_MSG_SHM_CREATE,
        &create_p,
    );
    assert_eq!(rep.status, 0);
    let handle = rep.handle;
    let owner_addr = rep.value0;
    assert_eq!(rep.value1, 2 * PAGE_SIZE);
    assert_eq!(ops.mapped[0].4, exo_syscall_abi::MAP_SHARED | exo_syscall_abi::MAP_ANONYMOUS);

    // Unauthorized PID 30 cannot attach or query even with the valid handle.
    let handle_p = handle.to_le_bytes();
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 30, exo_syscall_abi::SVC_UNKNOWN, 0, 5, MEMORY_MSG_SHM_ATTACH, &handle_p).status,
        exo_syscall_abi::EACCES
    );
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 30, exo_syscall_abi::SVC_UNKNOWN, 0, 5, MEMORY_MSG_QUERY, &handle_p).status,
        exo_syscall_abi::EACCES
    );

    // Unaligned hint_addr is rejected.
    let mut bad_attach = [0u8; 16];
    bad_attach[0..8].copy_from_slice(&handle.to_le_bytes());
    bad_attach[8..16].copy_from_slice(&0x1234u64.to_le_bytes());
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 20, exo_syscall_abi::SVC_EXO_COMPOSITOR, 0, 5, MEMORY_MSG_SHM_ATTACH, &bad_attach).status,
        exo_syscall_abi::EINVAL
    );

    // Authorized peer PID 20 attaches and gets its own mapped_addr.
    let att_rep = dispatch_request_with(
        &mut svc,
        &mut ops,
        20,
        exo_syscall_abi::SVC_EXO_COMPOSITOR,
        0,
        5,
        MEMORY_MSG_SHM_ATTACH,
        &handle_p,
    );
    assert_eq!(att_rep.status, 0);
    let peer_addr = att_rep.value0;
    assert_ne!(peer_addr, owner_addr);

    // Attached peer PID 20 can QUERY and receives its OWN mapped_addr (not owner_addr).
    let q_peer = dispatch_request_with(
        &mut svc,
        &mut ops,
        20,
        exo_syscall_abi::SVC_EXO_COMPOSITOR,
        0,
        5,
        MEMORY_MSG_QUERY,
        &handle_p,
    );
    assert_eq!(q_peer.status, 0);
    assert_eq!(q_peer.value0, peer_addr);

    // mprotect on Shared region updates ALL active attachments; if peer 20 fails,
    // owner 10 is rolled back to old `rw` and `region.prot` stays `rw`.
    let mut prot_ro = [0u8; 12];
    prot_ro[0..8].copy_from_slice(&handle.to_le_bytes());
    prot_ro[8..12].copy_from_slice(&ro.to_le_bytes());
    ops.fail_mprotect_pid = Some((20, exo_syscall_abi::EFAULT));
    let fail_p = dispatch_request_with(
        &mut svc,
        &mut ops,
        10,
        exo_syscall_abi::SVC_FB_SERVER,
        0,
        5,
        MEMORY_MSG_PROTECT,
        &prot_ro,
    );
    assert_eq!(fail_p.status, exo_syscall_abi::EFAULT);
    // Verify rollback restored `rw` on owner PID 10.
    assert_eq!(ops.protected.last().copied(), Some((10, owner_addr, 2 * PAGE_SIZE, rw)));

    // Succeeding mprotect updates both owner 10 and peer 20.
    ops.fail_mprotect_pid = None;
    ops.protected.clear();
    let ok_prot = dispatch_request_with(
        &mut svc,
        &mut ops,
        10,
        exo_syscall_abi::SVC_FB_SERVER,
        0,
        5,
        MEMORY_MSG_PROTECT,
        &prot_ro,
    );
    assert_eq!(ok_prot.status, 0);
    assert_eq!(ops.protected.len(), 2);
    assert!(ops.protected.contains(&(10, owner_addr, 2 * PAGE_SIZE, ro)));
    assert!(ops.protected.contains(&(20, peer_addr, 2 * PAGE_SIZE, ro)));

    // Owner detaches first (SHM stays alive for peer 20); subsequent mprotect
    // must ONLY touch peer 20, NEVER owner 10's already-unmapped address!
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 10, exo_syscall_abi::SVC_FB_SERVER, 0, 5, MEMORY_MSG_SHM_DESTROY, &handle_p).status,
        0
    );
    ops.protected.clear();
    let mut prot_rw = [0u8; 12];
    prot_rw[0..8].copy_from_slice(&handle.to_le_bytes());
    prot_rw[8..12].copy_from_slice(&rw.to_le_bytes());
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 10, exo_syscall_abi::SVC_FB_SERVER, 0, 5, MEMORY_MSG_PROTECT, &prot_rw).status,
        0
    );
    assert_eq!(ops.protected, vec![(20, peer_addr, 2 * PAGE_SIZE, rw)]);

    // Owner calling FREE while peer 20 is still attached gets EBUSY;
    // init_server (PID 1) CAN force-free the shared region and release quota.
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 10, exo_syscall_abi::SVC_FB_SERVER, 0, 5, MEMORY_MSG_FREE, &handle_p).status,
        exo_syscall_abi::EBUSY
    );
    let init_free = dispatch_request_with(
        &mut svc,
        &mut ops,
        1,
        exo_syscall_abi::SVC_INIT_SERVER,
        0,
        5,
        MEMORY_MSG_FREE,
        &handle_p,
    );
    assert_eq!(init_free.status, 0);
    assert_eq!(init_free.value1, 0); // owner quota back to 0
    assert_eq!(svc.stats_snapshot().active_regions, 0);
}

#[test]
fn test_memory_server_dead_pid_free_cleanup_pid_and_stats() {
    let mut svc = MemoryService::new();
    let mut ops = MockMemoryOps::new();
    let rw = (exo_syscall_abi::PROT_READ | exo_syscall_abi::PROT_WRITE) as u32;

    // PID 1 sets custom quota for PID 55.
    let mut qset = [0u8; 16];
    qset[0..4].copy_from_slice(&55u32.to_le_bytes());
    qset[8..16].copy_from_slice(&(16 * PAGE_SIZE).to_le_bytes());
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 1, exo_syscall_abi::SVC_INIT_SERVER, 0, 5, MEMORY_MSG_QUOTA_SET, &qset).status,
        0
    );

    // PID 55 allocates two private regions + one SHM shared with PID 66.
    let p_priv = alloc_payload(2 * PAGE_SIZE, rw, 0);
    let r1 = dispatch_request_with(&mut svc, &mut ops, 55, exo_syscall_abi::SVC_VFS_SERVER, 0, 5, MEMORY_MSG_ALLOC, &p_priv);
    let r2 = dispatch_request_with(&mut svc, &mut ops, 55, exo_syscall_abi::SVC_VFS_SERVER, 0, 5, MEMORY_MSG_ALLOC, &p_priv);
    assert_eq!(r1.status, 0);
    assert_eq!(r2.status, 0);
    let shm_p = shm_create_payload(4 * PAGE_SIZE, rw, 0, 66);
    let r_shm = dispatch_request_with(&mut svc, &mut ops, 55, exo_syscall_abi::SVC_VFS_SERVER, 0, 5, MEMORY_MSG_SHM_CREATE, &shm_p);
    assert_eq!(r_shm.status, 0);
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 66, exo_syscall_abi::SVC_NETWORK_SERVER, 0, 5, MEMORY_MSG_SHM_ATTACH, &r_shm.handle.to_le_bytes()).status,
        0
    );

    // Even if PID 55 already exited in the kernel (munmap returns ENOENT), init_server
    // calling FREE on r1 must succeed and NOT leak the slot or quota.
    ops.fail_munmap_pid = Some((55, exo_syscall_abi::ENOENT));
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 1, exo_syscall_abi::SVC_INIT_SERVER, 0, 5, MEMORY_MSG_FREE, &r1.handle.to_le_bytes()).status,
        0
    );

    // Non-supervisor cannot call CLEANUP_PID.
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 66, exo_syscall_abi::SVC_NETWORK_SERVER, 0, 5, MEMORY_MSG_CLEANUP_PID, &55u32.to_le_bytes()).status,
        exo_syscall_abi::EPERM
    );

    // ExoShield (supervisor) cleans up dead PID 55: frees r2 (2 pages), detaches 55 from SHM,
    // revokes further attachments while PID 66 drains.
    let clean55 = dispatch_request_with(
        &mut svc,
        &mut ops,
        10,
        exo_syscall_abi::SVC_EXO_SHIELD,
        0,
        5,
        MEMORY_MSG_CLEANUP_PID,
        &55u32.to_le_bytes(),
    );
    assert_eq!(clean55.status, 0);
    assert_eq!(clean55.value0, 1); // 1 private region freed
    assert_eq!(clean55.value1, 1); // 1 SHM attachment detached
    assert_eq!(clean55.flags, 2 * PAGE_SIZE);

    // When PID 66 finishes and detaches from the SHM, the region is destroyed AND
    // exited owner PID 55's custom quota slot is reclaimed!
    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 66, exo_syscall_abi::SVC_NETWORK_SERVER, 0, 5, MEMORY_MSG_SHM_DESTROY, &r_shm.handle.to_le_bytes()).status,
        0
    );
    assert_eq!(svc.stats_snapshot().active_regions, 0);
    assert_eq!(svc.stats_snapshot().tracked_pids, 0);

    // Quota query returns default after reclamation; STATS restricted to authorized callers.
    let qq = dispatch_request_with(&mut svc, &mut ops, 1, exo_syscall_abi::SVC_INIT_SERVER, 0, 5, MEMORY_MSG_QUOTA_QUERY, &55u32.to_le_bytes());
    assert_eq!(qq.status, 0);
    assert_eq!(qq.value0, 0);
    assert_eq!(qq.value1, DEFAULT_LIMIT_BYTES);

    assert_eq!(
        dispatch_request_with(&mut svc, &mut ops, 66, exo_syscall_abi::SVC_NETWORK_SERVER, 0, 5, MEMORY_MSG_STATS, &[]).status,
        exo_syscall_abi::EPERM
    );
    let st = dispatch_request_with(&mut svc, &mut ops, 1, exo_syscall_abi::SVC_INIT_SERVER, 0, 5, MEMORY_MSG_STATS, &[]);
    assert_eq!(st.status, 0);
    assert_eq!(st.handle, 0); // total_allocated_bytes
    assert_eq!(st.value1, 3); // total_allocs

    // Heartbeat returns router/self PID and SERVER_ENDPOINT_ID (5).
    let hb = dispatch_request_with(&mut svc, &mut ops, 66, exo_syscall_abi::SVC_NETWORK_SERVER, 0, 5, MEMORY_MSG_HEARTBEAT, &[]);
    assert_eq!(hb.status, 0);
    assert_eq!(hb.handle, 5);
    assert_eq!(hb.value0, SERVER_ENDPOINT_ID);
}
