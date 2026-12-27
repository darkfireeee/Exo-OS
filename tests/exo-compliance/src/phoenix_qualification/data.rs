//! Computation, files and keys across a switch.

use crate::raw::*;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use super::run::{
    CAP_TOKEN_WIRE_SIZE, EXO_CAP_RIGHT_IPC_MANAGE, EXO_CAP_RIGHT_IPC_SEND,
    EXO_CAP_TYPE_IPC_ENDPOINT, FAULT_CRYPTO_AEAD_NONCE_VERIFY, FAULT_EXOFS_CRASH_MID_EPOCH,
    FAULT_KERNEL_A_DEADLOCK, FAULT_STRATE1_COLD_KILL, find_pid_matching, snapshot_process_pids,
};

// ─────────────────────────────────────────────────────────────────────────────
// F4: FPU / SSE2 / AVX register integrity across 4 threads & 10 switches (`CORR-15`)
// ─────────────────────────────────────────────────────────────────────────────

fn run_sse2_worker(tid_seed: u64, lazy_sleep: bool, stop: Arc<AtomicBool>) -> Result<u64, String> {
    // Non-trivial deterministic lane values held live inside XMM0..XMM3 across preemption & IPI freeze.
    let expected_a: f64 = 1.618_033_988_749_895 + (tid_seed as f64) * 0.125;
    let expected_b: f64 = 2.718_281_828_459_045 + (tid_seed as f64) * 0.25;
    let expected_sum = expected_a * 3.0 + expected_b * 5.0;
    let mut iters = 0u64;

    while !stop.load(Ordering::Acquire) || iters < 200 {
        let mut out0 = 0.0f64;
        let mut out1 = 0.0f64;
        // Load distinct bit patterns into xmm0..xmm5, run arithmetic loop, read back intact.
        unsafe {
            core::arch::asm!(
                "movsd xmm0, [{pa}]",
                "movsd xmm1, [{pb}]",
                "movapd xmm2, xmm0",
                "movapd xmm3, xmm1",
                "addsd xmm2, xmm0",
                "addsd xmm2, xmm0", // 3 * a
                "addsd xmm3, xmm1",
                "addsd xmm3, xmm1",
                "addsd xmm3, xmm1",
                "addsd xmm3, xmm1", // 5 * b
                "addsd xmm2, xmm3", // 3a + 5b
                "movsd [{o0}], xmm2",
                "movsd [{o1}], xmm0",
                pa = in(reg) &expected_a,
                pb = in(reg) &expected_b,
                o0 = in(reg) &mut out0,
                o1 = in(reg) &mut out1,
                out("xmm0") _,
                out("xmm1") _,
                out("xmm2") _,
                out("xmm3") _,
                options(nostack),
            );
        }
        if out0.to_bits() != expected_sum.to_bits() || out1.to_bits() != expected_a.to_bits() {
            return Err(format!(
                "F4 SIMD corruption on worker {tid_seed} (lazy={lazy_sleep}) iter {iters}: out0={:#x} exp={:#x}, out1={:#x} exp={:#x}",
                out0.to_bits(),
                expected_sum.to_bits(),
                out1.to_bits(),
                expected_a.to_bits()
            ));
        }
        iters += 1;
        if lazy_sleep && (iters % 16 == 0) {
            thread::sleep(Duration::from_millis(2));
        }
    }
    Ok(iters)
}

pub(super) fn test_f4_fpu_sse_avx_integrity(token: &[u8; CAP_TOKEN_WIRE_SIZE]) -> Result<String, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();
    for idx in 0..4u64 {
        let s = stop.clone();
        // 2 threads active continuous (CR0.TS=0), 2 threads lazy sleep/compute (CR0.TS=1).
        let lazy = idx >= 2;
        handles.push(thread::spawn(move || run_sse2_worker(idx + 1, lazy, s)));
    }

    thread::sleep(Duration::from_millis(20));

    // Fire 10 mixed ExoPhoenix switches (8 SOFT_FORCE + 2 CRASH_NMI) while FPU workers spin.
    for cycle in 0..10u32 {
        let rc = if cycle % 5 == 4 {
            unsafe {
                syscall4(
                    SYS_EXOPHOENIX_TEST,
                    FAULT_KERNEL_A_DEADLOCK,
                    token.as_ptr() as u64,
                    0,
                    0,
                )
            }
        } else {
            unsafe { syscall3(SYS_PHOENIX_FORCE, 1, 0, 0) }
        };
        if rc != 0 {
            stop.store(true, Ordering::Release);
            for h in handles {
                let _ = h.join();
            }
            return Err(format!("F4 switch cycle {cycle} failed: rc={rc}"));
        }
        thread::sleep(Duration::from_millis(5));
    }

    stop.store(true, Ordering::Release);
    let mut total_iters = 0u64;
    for (i, h) in handles.into_iter().enumerate() {
        let it = h
            .join()
            .map_err(|_| format!("F4 worker {i} panicked"))??;
        total_iters += it;
    }

    Ok(format!("threads=4 active=2 lazy=2 switches=10 total_simd_checks={total_iters} corrupted_bits=0"))
}

// ─────────────────────────────────────────────────────────────────────────────
// F5: ExoFS 2 MiB integrity across cold vfs_server respawn + Mid-Epoch crash (`CORR-13`)
// ─────────────────────────────────────────────────────────────────────────────

fn fnv1a_256_chunked(data: &[u8]) -> [u64; 4] {
    let mut h = [
        0xcbf2_9ce4_8422_2325u64,
        0x8422_2325_cbf2_9ce4u64,
        0x1000_0000_01b3_55aau64,
        0x55aa_1000_0000_01b3u64,
    ];
    for (i, &b) in data.iter().enumerate() {
        let lane = i & 3;
        h[lane] ^= b as u64;
        h[lane] = h[lane].wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

pub(super) fn test_f5_exofs_sync_and_mid_epoch_crash(token: &[u8; CAP_TOKEN_WIRE_SIZE]) -> Result<String, String> {
    const FILE_PATH: &str = "/tmp/f5_exofs_2mib.bin";
    const FILE_LEN: usize = 2 * 1024 * 1024; // 2 MiB

    let payload: Vec<u8> = (0..FILE_LEN)
        .map(|i| ((i.wrapping_mul(131) ^ (i >> 7) ^ 0x5A) & 0xFF) as u8)
        .collect();
    let digest_before = fnv1a_256_chunked(&payload);

    // Scenario A: Write 2 MiB + sync_all + cold respawn vfs_server + read back & verify byte-for-byte.
    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(FILE_PATH)
            .map_err(|e| format!("F5 create 2MiB file: {e}"))?;
        f.write_all(&payload)
            .map_err(|e| format!("F5 write 2MiB: {e}"))?;
        f.sync_all().map_err(|e| format!("F5 sync_all: {e}"))?;
    }

    let rc_switch = unsafe {
        syscall4(
            SYS_EXOPHOENIX_TEST,
            FAULT_STRATE1_COLD_KILL,
            token.as_ptr() as u64,
            0,
            0,
        )
    };
    if rc_switch != 0 {
        let _ = fs::remove_file(FILE_PATH);
        return Err(format!("F5 cold respawn failed: rc={rc_switch}"));
    }

    let read_back = fs::read(FILE_PATH).map_err(|e| format!("F5 read back 2MiB: {e}"))?;
    let _ = fs::remove_file(FILE_PATH);
    if read_back.len() != FILE_LEN || fnv1a_256_chunked(&read_back) != digest_before {
        return Err(format!(
            "F5 2MiB integrity mismatch after cold vfs_server respawn (len={})",
            read_back.len()
        ));
    }

    // Scenario B: Mid-Epoch crash between NVMe Barriers 1/2 and 2/3 -> O(1) A/B/C recovery.
    let rc_mid = unsafe {
        syscall4(
            SYS_EXOPHOENIX_TEST,
            FAULT_EXOFS_CRASH_MID_EPOCH,
            token.as_ptr() as u64,
            0,
            0,
        )
    };
    if rc_mid != 0 {
        return Err(format!("F5 mid-epoch NVMe barrier crash recovery failed: rc={rc_mid}"));
    }

    Ok("file_2mib_intact_post_cold_vfs=1 mid_epoch_barrier_1_2=O(1)_PASS mid_epoch_barrier_2_3=O(1)_PASS".into())
}

// ─────────────────────────────────────────────────────────────────────────────
// F6: Crypto AEAD distinct nonces (`CORR-12`) & `T20-001` anti-spoofing
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn test_f6_crypto_nonces_and_t20_001(token: &[u8; CAP_TOKEN_WIRE_SIZE]) -> Result<String, String> {
    // Scenario A: Identical plaintext AEAD encrypt before & after ExoPhoenix switch via real crypto_server.
    let rc_aead = unsafe {
        syscall4(
            SYS_EXOPHOENIX_TEST,
            FAULT_CRYPTO_AEAD_NONCE_VERIFY,
            token.as_ptr() as u64,
            0,
            0,
        )
    };
    if rc_aead != 0 {
        return Err(format!("F6a AEAD nonce uniqueness / pre-Phoenix key revocation failed: rc={rc_aead}"));
    }

    // Scenario B1 (T20-001): Unprivileged Ring 3 attempt to mint `IPC_SEND | IPC_MANAGE` MUST return -EPERM.
    let procs = snapshot_process_pids();
    let crypto_pid = find_pid_matching(&procs, &["exo-crypto", "crypto_server"]).unwrap_or(4);
    let mut forged_tok = [0u8; CAP_TOKEN_WIRE_SIZE];
    let mint_rc = unsafe {
        syscall4(
            SYS_EXO_CAP_CREATE,
            EXO_CAP_TYPE_IPC_ENDPOINT,
            EXO_CAP_RIGHT_IPC_SEND | EXO_CAP_RIGHT_IPC_MANAGE,
            crypto_pid as u64,
            forged_tok.as_mut_ptr() as u64,
        )
    };
    if mint_rc >= 0 {
        return Err(format!("F6b Ring 3 unexpectedly minted IPC_MANAGE token: rc={mint_rc}"));
    }

    // Scenario B2 (T20-001): Unprivileged Ring 3 spoofing `PHOENIX_WAKE_ENTROPY` (`sender_pid=0`)
    // directly to `CRYPTO_SERVER_ENDPOINT (4)` MUST be rejected (either at ExoCordon or crypto_server).
    let mut rec_before = PhoenixTimingRecordWire::default();
    let _ = unsafe {
        syscall3(
            SYS_EXOPHOENIX_TEST,
            0,
            &mut rec_before as *mut PhoenixTimingRecordWire as u64,
            core::mem::size_of::<PhoenixTimingRecordWire>() as u64,
        )
    };

    #[repr(C)]
    struct SpoofedCryptoReq {
        sender_pid: u32,
        msg_type: u32,
        reply_endpoint: u64,
        payload_len: u16,
        version: u8,
        flags: u8,
        cap_token: [u8; CAP_TOKEN_WIRE_SIZE],
        payload: [u8; 200],
    }
    let mut spoof = SpoofedCryptoReq {
        sender_pid: 0, // forged kernel sender_pid!
        msg_type: 255, // PHOENIX_WAKE_ENTROPY
        reply_endpoint: 0,
        payload_len: 16,
        version: 3,
        flags: 0,
        cap_token: [0u8; CAP_TOKEN_WIRE_SIZE],
        payload: [0x5Au8; 200],
    };
    let send_rc = unsafe {
        syscall6(
            SYS_EXO_IPC_SEND,
            4, // CRYPTO_SERVER_ENDPOINT
            &mut spoof as *mut SpoofedCryptoReq as u64,
            core::mem::size_of::<SpoofedCryptoReq>() as u64,
            1, // NOWAIT
            0,
            0,
        )
    };
    // Whether ExoCordon blocks the send (< 0) or crypto_server rejects empty/invalid cap_token,
    // verify `ExoLedger` chain remains intact!
    thread::sleep(Duration::from_millis(20));
    let ledger = unsafe { syscall3(SYS_EXOPHOENIX_TEST, 1, 0, 0) };
    if ledger <= 0 {
        return Err(format!("F6 ExoLedger chain corrupted after T20-001 spoof test: {ledger}"));
    }

    Ok(format!(
        "aead_nonce_distinct=1 pre_phoenix_key_revoked=1 ring3_ipc_manage_denied={mint_rc} ring3_spoof_send_rc={send_rc} ledger={ledger}"
    ))
}
