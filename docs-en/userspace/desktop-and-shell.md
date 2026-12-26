# Desktop Environment, Framebuffer, and Shell

Exo-OS v0.2.0 ("Strata") splits graphics into a **Stratum 1 hardware-facing framebuffer guardian** (`servers/fb_server`) and a **Stratum 2 isolated Wayland & desktop compositor** (`servers/exo_compositor`, zero direct MMIO, built on Rust `std` and `libs/exo-ui`). Alongside the graphical desktop runs the `std`-powered interactive shell (`servers/exosh`).

---

## 1. Display Stack Separation

```text
Wayland Clients (exosh, future GUI apps)
        │  /run/user/wayland-0 (AF_UNIX + SCM_RIGHTS + wl_shm)
        ▼
┌──────────────────────────────────────────────────────────┐
│ Stratum 2: servers/exo_compositor (std, ZERO MMIO)       │
│   Window manager, dock, launcher, topbar, built-in apps  │
│   UI toolkit: libs/exo-ui  ·  60 Hz frame pacing         │
└───────────────────────────┬──────────────────────────────┘
                            │ SurfaceGrant + DamageRect IPC
                            ▼
┌──────────────────────────────────────────────────────────┐
│ Stratum 1: servers/fb_server (#![no_std], MMIO guardian) │
│   Shadow RAM backbuffer, damage flush, emergency VT100   │
│   Cursor sprite, fallback shell                          │
└───────────────────────────┬──────────────────────────────┘
                            │ Scanout / Flush
                            ▼
                virtio_drivers (VirtIO-GPU) / Linear FB
```

### 1.1 Stratum 1 — `servers/fb_server/`

Package `exo-fb-server` (`#![no_std]`, zero heap allocation), depending on `exo-syscall-abi` and `exo-font`. It is the sole MMIO guardian for the framebuffer and also provides an emergency display server (see [`../servers/fb-server.md`](../servers/fb-server.md) for the complete hardened IPC protocol and security invariants).

Verified modules in `servers/fb_server/src/`:
- `lib.rs` — Public `#![no_std]` service library (`FbService`, Zero-Trust confinement gate, and `dispatch_request_with()`).
- `main.rs` — Framebuffer mapping (`SYS_FRAMEBUFFER_INFO`, `SYS_MMIO_MAP`), endpoint `20` registration, IPC loop (`IPC_RECV_TIMEOUT_MS = 16`, `BATCH_DRAIN_MAX = 64`, `ring1_panic_exit_handler!`).
- `protocol.rs` — Canonical opcodes (`FB_MSG_HEARTBEAT`, `FB_MSG_STATS`), `validate_reply_endpoint()`, stale-payload-safe receive, and bit-1-safe bounded replies (`12 ms`).
- `framebuffer.rs` — 24/32-bit geometry validation, MMIO + shadow RAM backbuffer, bounds-checked damage flush, and VirtIO-GPU status probe.
- `surface_table.rs` — Typed `SurfaceGrant` / `DamageRect` scanout table with paired local+remote unmapping and per-PID quotas.
- `vt_console.rs` — ANSI VT100 emergency/boot terminal console.
- `cursor.rs` — 12x18 shadow-composited cursor sprite and pointer interaction state.
- `desktop.rs` — Stratum 1 fallback desktop shell and RTC/telemetry HUD.

Full Wayland wire protocol and `/run/user/wayland-0` socket serving live exclusively in Stratum 2 (`exo_compositor`).

### 1.2 Stratum 2 — `servers/exo_compositor/`

Package `exo-compositor` (Rust `std`, zero MMIO), compiled at `opt-level = 3` in dev profile (see root `Cargo.toml`). Depends on `exo-syscall-abi` and `exo-ui`. Binds `/run/user/wayland-0` with `epoll` (`MAX_WAYLAND_CLIENTS = 8`, `MAX_RX_BUF = 8192`) and targets 60 Hz frame pacing (`TARGET_FRAME_NS = 16_666_667`).

Verified modules in `servers/exo_compositor/src/`:
- **Core:** `main.rs`, `assets.rs` (embedded fonts/icons/wallpapers), `i18n.rs` (EN/FR live switching), `keymap.rs` (AZERTY/QWERTY/BÉPO), `fb_grant_client.rs` (IPC bridge to `fb_server`, `input_server`, and `init_server` power actions), `net_diag.rs`, `shm_pool.rs`, `wl_protocol.rs`.
- **Desktop shell (`desktop/`):** `mod.rs`, `dialogs.rs`, `dock.rs`, `input.rs`, `launcher.rs`, `render.rs`, `state.rs`, `topbar.rs`, `window.rs`.
- **Telemetry & benchmarking:** `telemetry/` and `bench/`.
- **Built-in applications (`apps/`):**
  - `files/` (`events.rs`, `inspector.rs`, `mod.rs`, `nav.rs`, `ops.rs`, `view.rs`) — ExoFS file explorer with BLAKE3 inspector.
  - `editor.rs` — Text editor with selection and clipboard shortcuts.
  - `settings/` (`appearance.rs`, `input_locale.rs`, `mod.rs`, `shell.rs`, `system_sec.rs`) — Themes, wallpapers, accents, locale, keyboard layout, security controls.
  - `monitor/` (`bench_view.rs`, `mod.rs`, `overview.rs`, `processes.rs`, `shell.rs`) — Live system monitor and ExoBench profiler.
  - `terminal/` (`mod.rs`, `shell_exec.rs`, `view.rs`) — Integrated terminal app.
  - `games/` (`minesweeper.rs`, `mod.rs`, `snake.rs`) — 2D Minesweeper and Snake.

### 1.3 UI Toolkit — `libs/exo-ui/`

Shared 2D UI crate in `libs/` (compiled at `opt-level = 3` in root `Cargo.toml` dev profile). Actual modules in `libs/exo-ui/src/`:
- `lib.rs`, `color.rs`, `font.rs`, `text_edit.rs`
- `canvas/`, `charts/`, `widgets/`

---

## 2. Interactive Shell — `servers/exosh/`

Package `exo-exosh` (Rust `std`), depending on `exo-syscall-abi`, `exo-libc`, `wayland-backend`, `wayland-client`, `wayland-server`, and `wayland-protocols` (`features = ["client", "server"]`).

Verified modules in `servers/exosh/src/`:
- `main.rs` — Attaches stdio to TTY, registers readiness endpoint, seeds `XDG_RUNTIME_DIR=/run` and `WAYLAND_DISPLAY=wayland-0`, registers the `exosh` Wayland surface, and runs the interactive line loop.
- `terminal.rs` — Interactive line editing and Wayland surface registration.
- `exec.rs` — Process execution, pipelines, and redirections.
- `types.rs`, `util.rs` — Shell state and parsing helpers.
- `builtins/` — `exo/`, `fs/`, `bench.rs`, `mod.rs`, `net.rs`, `proc.rs`.

Features include:
- Unix pipelines (`cmd1 | cmd2`), redirections (`>`, `>>`, `<`, `2>`), quoting, and environment variables (`$?`, `$PWD`, `$HOME`).
- Interactive line editing: history (`Up`/`Down`), cursor navigation (`Left`/`Right`), tab completion, `Ctrl+L`, `Ctrl+C`.
- `exo wayland` builtin to run the live multi-threaded `wayland-rs` client–compositor roundtrip verification.

---

## 3. Native Display Protocol Spec vs Current Implementation

`docs/archive/Vision v0.2.0/SPEC-EXO-DISPLAY-PROTOCOL-STRATA.md` defines the target **Strata capability display format** for native Exo-OS tools (no POSIX `rwx` or `uid:gid`):

```text
<type> <rights> <flags>   <token>  <epoch>    <size>       <hash-short>  <name>
```

- **Object type char:** `d` (dir), `b` (blob), `r` (relation), `s` (secret), `x` (executable code), `c` (config), `?` (unknown).
- **7-bit rights mask:** `rwxlksd` (`read`, `write`, `exec`, `list`, `link`, `seal`, `derive`).
- **Status flags:** `[sealed]`, `[✓sig]`, `[enc]`, `[pin]`, `[snap]`, `[ghost]`, `[usb]`, `[scanned ✓]`, `[scanned ⚠]`.
- **Short token:** `@` followed by the last 4 hex digits of the `CapToken`.
- **Target commands:** `exo ls`, `exo ls -l`, `exo stat <obj>`, `exo cap list --pid <pid>`.

> **Status note:** That specification is a **target design format**; POSIX-compat `ls` in `userspace/apps/coreutils` exists alongside `exo` for Unix compatibility.
