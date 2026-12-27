//! Threads, their own data, signals.

use super::raw::*;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier, Condvar, Mutex, Once, RwLock};
use std::thread;
use std::time::{Duration, Instant};

// ─────────────────────────────────────────────────────────────────────────────
// T2: Real OS threads (>64), detached stress, TLS Drop, sync primitives, futex
// ─────────────────────────────────────────────────────────────────────────────

static TLS_DROP_COUNT: AtomicUsize = AtomicUsize::new(0);

pub(super) struct TlsDropGuard(pub(super) u64);
impl Drop for TlsDropGuard {
    fn drop(&mut self) {
        if self.0 != 0 {
            TLS_DROP_COUNT.fetch_add(1, Ordering::SeqCst);
        }
    }
}

thread_local! {
    static COMP_TLS: std::cell::RefCell<TlsDropGuard> = const { std::cell::RefCell::new(TlsDropGuard(0)) };
}

pub(super) fn t2_threads_tls_sync() -> Result<(), String> {
    TLS_DROP_COUNT.store(0, Ordering::SeqCst);
    let main_tid = unsafe { syscall0(SYS_GETTID) };

    // 1. Spawn & join 100 threads (5 batches of 20) -> proves >64 OS threads + TLS Drop
    let mut unique_tids = BTreeSet::new();
    for batch in 0..5usize {
        let barrier = Arc::new(Barrier::new(20));
        let mut handles = Vec::with_capacity(20);
        for i in 0..20usize {
            let tag = (batch * 20 + i + 1) as u64;
            let b = Arc::clone(&barrier);
            handles.push(thread::spawn(move || -> i64 {
                COMP_TLS.with(|c| c.borrow_mut().0 = tag);
                let tid = unsafe { syscall0(SYS_GETTID) };
                b.wait();
                tid
            }));
        }
        for h in handles {
            let tid = h.join().map_err(|_| "thread join panic".to_string())?;
            if tid <= 0 || tid == main_tid {
                return Err(format!("invalid worker tid={tid} main={main_tid}"));
            }
            unique_tids.insert(tid);
        }
    }
    if unique_tids.len() < 20 {
        return Err(format!("expected >=20 unique TIDs, got {}", unique_tids.len()));
    }
    let joined_drops = TLS_DROP_COUNT.load(Ordering::SeqCst);
    if joined_drops != 100 {
        return Err(format!("expected 100 joined TLS drops, got {joined_drops}"));
    }

    // 2. Detached threads stress (32 detached threads + TLS Drop)
    let done_pair = Arc::new((Mutex::new(0usize), Condvar::new()));
    for i in 0..32usize {
        let dp = Arc::clone(&done_pair);
        thread::spawn(move || {
            COMP_TLS.with(|c| c.borrow_mut().0 = (1000 + i) as u64);
            let (lock, cv) = &*dp;
            let mut g = lock.lock().unwrap();
            *g += 1;
            if *g == 32 {
                cv.notify_one();
            }
        });
    }
    {
        let (lock, cv) = &*done_pair;
        let mut g = lock.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while *g < 32 {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(format!("detached threads timed out at {}", *g));
            }
            let (ng, _) = cv.wait_timeout(g, rem).unwrap();
            g = ng;
        }
    }
    // Give detached threads a short window to run TLS destructors on thread exit
    let drop_deadline = Instant::now() + Duration::from_secs(5);
    while TLS_DROP_COUNT.load(Ordering::SeqCst) < 132 && Instant::now() < drop_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let total_drops = TLS_DROP_COUNT.load(Ordering::SeqCst);
    if total_drops < 132 {
        return Err(format!("expected 132 total TLS drops (100 joined + 32 detached), got {total_drops}"));
    }

    // 3. Mutex, RwLock, Once, Barrier, mpsc
    let barrier = Arc::new(Barrier::new(8));
    let rw = Arc::new(RwLock::new(0u64));
    let once_counter = Arc::new(AtomicUsize::new(0));
    static TEST_ONCE: Once = Once::new();
    let (tx, rx) = mpsc::channel();
    let mut sync_handles = Vec::new();
    for id in 0..8u64 {
        let b = Arc::clone(&barrier);
        let r = Arc::clone(&rw);
        let oc = Arc::clone(&once_counter);
        let t = tx.clone();
        sync_handles.push(thread::spawn(move || {
            TEST_ONCE.call_once(|| {
                oc.fetch_add(1, Ordering::SeqCst);
            });
            b.wait();
            {
                let mut w = r.write().unwrap();
                *w += id + 1;
            }
            b.wait();
            let val = *r.read().unwrap();
            t.send(val).unwrap();
        }));
    }
    drop(tx);
    for h in sync_handles {
        h.join().map_err(|_| "sync worker panic".to_string())?;
    }
    if once_counter.load(Ordering::SeqCst) != 1 {
        return Err("Once executed more than once".into());
    }
    let received: Vec<u64> = rx.iter().collect();
    if received.len() != 8 || received.iter().any(|&v| v != 36) {
        return Err(format!("RwLock/Barrier/mpsc mismatch: {received:?}"));
    }

    // 4. Raw FUTEX_WAIT_BITSET & FUTEX_WAKE_BITSET
    let futex_word = Arc::new(AtomicU32::new(0));
    let ts = Timespec { tv_sec: 0, tv_nsec: 25_000_000 };
    let tmo_rc = unsafe {
        syscall6(
            SYS_FUTEX,
            &*futex_word as *const AtomicU32 as u64,
            (FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG) as u64,
            0,
            &ts as *const Timespec as u64,
            0,
            0x01,
        )
    };
    if tmo_rc != ETIMEDOUT {
        return Err(format!("FUTEX_WAIT_BITSET timeout expected -110, got {tmo_rc}"));
    }

    let fw_waker = Arc::clone(&futex_word);
    let bitset_waker = thread::spawn(move || {
        thread::sleep(Duration::from_millis(25));
        // Wrong bitset 0x02 should wake 0 waiters
        let wrong = unsafe {
            syscall6(
                SYS_FUTEX,
                &*fw_waker as *const AtomicU32 as u64,
                (FUTEX_WAKE_BITSET | FUTEX_PRIVATE_FLAG) as u64,
                1,
                0,
                0,
                0x02,
            )
        };
        thread::sleep(Duration::from_millis(15));
        fw_waker.store(1, Ordering::Release);
        let right = unsafe {
            syscall6(
                SYS_FUTEX,
                &*fw_waker as *const AtomicU32 as u64,
                (FUTEX_WAKE_BITSET | FUTEX_PRIVATE_FLAG) as u64,
                1,
                0,
                0,
                0x01,
            )
        };
        (wrong, right)
    });
    let wake_rc = unsafe {
        syscall6(
            SYS_FUTEX,
            &*futex_word as *const AtomicU32 as u64,
            (FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG) as u64,
            0,
            0,
            0,
            0x01,
        )
    };
    let (wrong_w, right_w) = bitset_waker.join().map_err(|_| "waker panic".to_string())?;
    if wake_rc != 0 && wake_rc != EAGAIN {
        return Err(format!("FUTEX_WAIT_BITSET unexpected rc={wake_rc}"));
    }
    if wrong_w != 0 || right_w < 0 {
        return Err(format!("FUTEX_WAKE_BITSET wrong={wrong_w} right={right_w}"));
    }

    // 5. Raw FUTEX_CMP_REQUEUE
    let f1 = Arc::new(AtomicU32::new(0));
    let f2 = Arc::new(AtomicU32::new(0));
    let mut rq_handles = Vec::new();
    for _ in 0..2 {
        let a = Arc::clone(&f1);
        rq_handles.push(thread::spawn(move || {
            unsafe {
                let _ = syscall6(
                    SYS_FUTEX,
                    &*a as *const AtomicU32 as u64,
                    (FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG) as u64,
                    0,
                    0,
                    0,
                    0xffff_ffff,
                );
            }
        }));
    }
    thread::sleep(Duration::from_millis(35));
    let rq_rc = unsafe {
        syscall6(
            SYS_FUTEX,
            &*f1 as *const AtomicU32 as u64,
            (FUTEX_CMP_REQUEUE | FUTEX_PRIVATE_FLAG) as u64,
            1, // wake 1
            1, // requeue 1 to f2
            &*f2 as *const AtomicU32 as u64,
            0, // expected value of *f1
        )
    };
    if rq_rc < 1 {
        return Err(format!("FUTEX_CMP_REQUEUE returned {rq_rc}"));
    }
    thread::sleep(Duration::from_millis(15));
    let w2 = unsafe {
        syscall6(
            SYS_FUTEX,
            &*f2 as *const AtomicU32 as u64,
            (FUTEX_WAKE_BITSET | FUTEX_PRIVATE_FLAG) as u64,
            1,
            0,
            0,
            0xffff_ffff,
        )
    };
    if w2 < 0 {
        return Err(format!("FUTEX_WAKE f2 failed: {w2}"));
    }
    for h in rq_handles {
        h.join().map_err(|_| "requeue waiter panic".to_string())?;
    }

    Ok(())
}

static SIG_HITS: AtomicI32 = AtomicI32::new(0);

extern "C" fn usr1_handler(sig: i32) {
    if sig == SIGUSR1 as i32 {
        // Deliberately clobber XMM / floating-point registers inside signal handler
        let mut x: f64 = 1.618_033_988_75;
        let mut y: f64 = -42.125;
        for i in 1..48 {
            x = (x * 1.013 + (i as f64) * 0.5).sqrt();
            y = y * 0.97 + x;
        }
        core::hint::black_box((x, y));
        SIG_HITS.fetch_add(1, Ordering::SeqCst);
    }
}

pub(super) fn t2_signals_fpu_mask() -> Result<(), String> {
    SIG_HITS.store(0, Ordering::SeqCst);
    let act = KernelSigAction {
        sa_handler: usr1_handler as *const () as usize as u64,
        sa_flags: SA_RESTORER,
        sa_restorer: sigreturn_trampoline as *const () as usize as u64,
        sa_mask: 0,
    };
    let rc = unsafe {
        syscall4(
            SYS_RT_SIGACTION,
            SIGUSR1,
            &act as *const KernelSigAction as u64,
            0,
            8,
        )
    };
    if rc != 0 {
        return Err(format!("rt_sigaction failed: {rc}"));
    }

    // Block SIGUSR1, send SIGUSR1, verify deferred until unblocked
    let mask_bit: u64 = 1u64 << (SIGUSR1 - 1);
    let mut old_mask: u64 = 0;
    let rc = unsafe {
        syscall4(
            SYS_RT_SIGPROCMASK,
            SIG_BLOCK,
            &mask_bit as *const u64 as u64,
            &mut old_mask as *mut u64 as u64,
            8,
        )
    };
    if rc != 0 {
        return Err(format!("sigprocmask block failed: {rc}"));
    }

    let pid = unsafe { syscall0(SYS_GETPID) } as u64;
    let krc = unsafe { syscall2(SYS_KILL, pid, SIGUSR1) };
    if krc != 0 {
        return Err(format!("kill(SIGUSR1) failed: {krc}"));
    }
    thread::sleep(Duration::from_millis(20));
    if SIG_HITS.load(Ordering::SeqCst) != 0 {
        return Err("SIGUSR1 delivered while blocked in sigprocmask".into());
    }

    // Preserve FPU/XMM registers across signal delivery & sigreturn
    let a = core::hint::black_box(3.141_592_653_589_793f64);
    let b = core::hint::black_box(2.718_281_828_459_045f64);
    let prod_before = core::hint::black_box(a * b);

    let rc = unsafe {
        syscall4(
            SYS_RT_SIGPROCMASK,
            SIG_UNBLOCK,
            &mask_bit as *const u64 as u64,
            0,
            8,
        )
    };
    if rc != 0 {
        return Err(format!("sigprocmask unblock failed: {rc}"));
    }
    let prod_after = core::hint::black_box(a * b);

    if SIG_HITS.load(Ordering::SeqCst) != 1 {
        return Err(format!(
            "expected SIGUSR1 delivered once after unblock, got {}",
            SIG_HITS.load(Ordering::SeqCst)
        ));
    }
    if prod_before.to_bits() != prod_after.to_bits() {
        return Err("FPU/XMM state corrupted across sigreturn".into());
    }

    // Verify sigmask restored (SIGUSR1 unmasked)
    let mut cur_mask: u64 = 0;
    let rc = unsafe {
        syscall4(
            SYS_RT_SIGPROCMASK,
            SIG_BLOCK,
            0,
            &mut cur_mask as *mut u64 as u64,
            8,
        )
    };
    if rc != 0 || (cur_mask & mask_bit) != 0 {
        return Err(format!("sigmask not restored after sigreturn: rc={rc} mask={cur_mask:#x}"));
    }
    Ok(())
}
