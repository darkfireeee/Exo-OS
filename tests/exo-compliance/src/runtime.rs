//! Start, memory, dynamic loader.

use super::raw::*;
use std::collections::BTreeMap;
use std::env;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use super::SELF_BIN;

// ─────────────────────────────────────────────────────────────────────────────
// T0: Boot & rootfs integrity
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn t0_boot_layout() -> Result<(), String> {
    let required = [
        "/sbin/exo-init-server",
        "/sbin/exo-network-server",
        "/sbin/exo-fb-server",
        "/sbin/exo-compositor",
        "/sbin/exo-loopback-driver",
        "/bin/exosh",
        "/lib/ld-exo.so",
        "/bin/p3dyn",
        "/bin/p3musl",
        "/run/user/wayland-0",
        "/etc/resolv.conf",
    ];
    for p in required {
        if !Path::new(p).exists() {
            return Err(format!("missing required path: {p}"));
        }
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// T1: Core runtime (args, env, Command >128KiB pipes, clocks, getrandom, alloc)
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn t1_core_runtime() -> Result<(), String> {
    let args: Vec<String> = env::args().collect();
    if args.is_empty() || !args[0].contains("exo-compliance-runner") {
        return Err(format!("unexpected argv: {args:?}"));
    }

    // Env set/get/remove + child inheritance
    unsafe {
        env::set_var("EXO_COMP_ENV", "ok_42");
    }
    if env::var("EXO_COMP_ENV").as_deref() != Ok("ok_42") {
        return Err("env::var mismatch".into());
    }

    // Command bidirectional pipe > 128 KiB (160 KiB)
    const PAYLOAD_LEN: usize = 160 * 1024;
    let payload: Vec<u8> = (0..PAYLOAD_LEN).map(|i| ((i * 31 + 17) & 0xff) as u8).collect();
    let mut child = Command::new(SELF_BIN)
        .args(["--helper", "echo-pipe"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn echo-pipe: {e}"))?;

    let mut c_in = child.stdin.take().ok_or("no stdin")?;
    let mut c_out = child.stdout.take().ok_or("no stdout")?;
    let mut c_err = child.stderr.take().ok_or("no stderr")?;

    let tx_data = payload.clone();
    let writer = thread::spawn(move || -> io::Result<()> {
        c_in.write_all(&tx_data)?;
        c_in.flush()?;
        drop(c_in);
        Ok(())
    });

    let err_reader = thread::spawn(move || -> io::Result<String> {
        let mut s = String::new();
        c_err.read_to_string(&mut s)?;
        Ok(s)
    });

    let mut rx_data = Vec::with_capacity(PAYLOAD_LEN);
    c_out
        .read_to_end(&mut rx_data)
        .map_err(|e| format!("read stdout: {e}"))?;

    writer
        .join()
        .map_err(|_| "writer panicked".to_string())?
        .map_err(|e| format!("writer err: {e}"))?;
    let stderr_text = err_reader
        .join()
        .map_err(|_| "stderr reader panicked".to_string())?
        .map_err(|e| format!("stderr err: {e}"))?;
    let st = child.wait().map_err(|e| format!("wait: {e}"))?;
    if !st.success() {
        return Err(format!("echo-pipe exited with {st}"));
    }
    if rx_data.len() != PAYLOAD_LEN || rx_data != payload {
        return Err(format!(
            "pipe echo mismatch: got {} bytes, expected {}",
            rx_data.len(),
            PAYLOAD_LEN
        ));
    }
    if !stderr_text.contains("ENV=ok_42") {
        return Err(format!("child env missing in stderr: {stderr_text:?}"));
    }

    unsafe {
        env::remove_var("EXO_COMP_ENV");
    }
    if env::var("EXO_COMP_ENV").is_ok() {
        return Err("env::remove_var failed".into());
    }

    // Non-zero exit code propagation
    let st42 = Command::new(SELF_BIN)
        .args(["--helper", "exit42"])
        .status()
        .map_err(|e| format!("exit42 spawn: {e}"))?;
    if st42.code() != Some(42) {
        return Err(format!("expected exit 42, got {st42}"));
    }

    // Instant & SystemTime & sleep
    let t0 = Instant::now();
    thread::sleep(Duration::from_millis(20));
    let elapsed = t0.elapsed();
    if elapsed < Duration::from_millis(10) {
        return Err(format!("Instant elapsed too short: {elapsed:?}"));
    }
    let _ = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("SystemTime before epoch: {e}"))?;

    // getrandom entropy
    let mut r1 = [0u8; 32];
    let mut r2 = [0u8; 32];
    let n1 = unsafe { syscall3(SYS_GETRANDOM, r1.as_mut_ptr() as u64, 32, 0) };
    let n2 = unsafe { syscall3(SYS_GETRANDOM, r2.as_mut_ptr() as u64, 32, 0) };
    if n1 != 32 || n2 != 32 || r1 == [0u8; 32] || r1 == r2 {
        return Err(format!("getrandom invalid: n1={n1} n2={n2}"));
    }

    // Alloc stress
    let mut map = BTreeMap::new();
    for i in 0u32..512 {
        map.insert(i, vec![(i & 0xff) as u8; 128]);
    }
    if map.len() != 512 || map[&511][0] != 255 {
        return Err("BTreeMap alloc check failed".into());
    }
    Ok(())
}

pub(super) fn t2_guard_page_sigsegv() -> Result<(), String> {
    let base = unsafe {
        syscall6(
            SYS_MMAP,
            0,
            8192,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            u64::MAX,
            0,
        )
    };
    if base < 0 {
        return Err(format!("mmap failed: {base}"));
    }
    let guard = (base as u64) + 4096;
    let mp = unsafe { syscall3(SYS_MPROTECT, guard, 4096, PROT_NONE) };
    if mp != 0 {
        return Err(format!("mprotect(PROT_NONE) failed: {mp}"));
    }
    // First page must remain writable
    unsafe {
        core::ptr::write_volatile(base as *mut u8, 0x5A);
        let _ = core::ptr::read_volatile(base as *const u8);
        // Guard page read MUST trigger hardware #PF -> SIGSEGV
        let v = core::ptr::read_volatile(guard as *const u8);
        core::hint::black_box(v);
    }
    Err("PROT_NONE guard page read did NOT trigger SIGSEGV".into())
}

pub(super) fn t6_dynamic_loader_and_musl() -> Result<(), String> {
    // 1. std::backtrace::Backtrace::force_capture() via frame-pointer _Unwind_Backtrace
    let bt = std::backtrace::Backtrace::force_capture();
    if bt.status() != std::backtrace::BacktraceStatus::Captured {
        return Err(format!("Backtrace::force_capture status={:?}", bt.status()));
    }
    let bt_text = format!("{bt:#}");
    let bt_frames = bt_text.lines().filter(|l| l.contains("0x")).count();
    if bt_frames < 4 {
        return Err(format!(
            "Backtrace expected >=4 captured 0x frames, got {bt_frames}: {bt_text:?}"
        ));
    }

    // 2. A program that cannot be moved (targets/x86_64-unknown-exo-fixed.json); this one can.
    for program in ["/bin/exo-compliance-fixed", "/bin/exo-compliance-runner"] {
        let output = Command::new(program).arg("--self-check").output().map_err(|e| format!("exec {program}: {e}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() || !stdout.contains("[EXO_SELF] ALL_PASS") {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("{program} failed ({}): stdout={} stderr={}", output.status, stdout.trim(), stderr.trim()));
        }
    }

    let dyn_out = Command::new("/bin/p3dyn")
        .output()
        .map_err(|e| format!("exec /bin/p3dyn: {e}"))?;
    let dyn_stdout = String::from_utf8_lossy(&dyn_out.stdout);
    if !dyn_out.status.success() || !dyn_stdout.contains("[P3_PROBE] ALL_PASS") {
        return Err(format!(
            "p3dyn failed ({}): {}",
            dyn_out.status,
            dyn_stdout.trim()
        ));
    }

    let musl_out = Command::new("/bin/p3musl")
        .output()
        .map_err(|e| format!("exec /bin/p3musl: {e}"))?;
    let musl_stdout = String::from_utf8_lossy(&musl_out.stdout);
    if !musl_out.status.success() || !musl_stdout.contains("[P3_MUSL] ALL_PASS") {
        return Err(format!(
            "p3musl failed ({}): {}",
            musl_out.status,
            musl_stdout.trim()
        ));
    }
    Ok(())
}
