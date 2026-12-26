# ─── Exo-OS Makefile ──────────────────────────────────────────────────────────
# Usage: make <target>
#
# Full build workflow:
#   make build   → compile the ELF kernel (cargo, x86_64-unknown-none)
#   make iso     → build exo-os.iso (GRUB 2 Multiboot2, grub-mkrescue)
#   make qemu    → launch QEMU from the ISO (x86_64, 4 GiB RAM, stdio serial output)
#   make run     → alias for qemu

.PHONY: all build build-rootfs-binaries build-musl-exo rootfs-image release iso iso-phoenix-resurrection iso-release-phoenix-resurrection iso-phoenix-fault-test qemu qemu-e1000 qemu-virtio-net qemu-nographic-virtio-net qemu-headless-safe-virtio-net run clean check fmt test test-exofs test-userspace test-drivers test-loader qemu-shell-smoke qemu-compliance qemu-security-audit qemu-phoenix-bench qemu-phoenix-faults qemu-phoenix-smp-cold qemu-phoenix-gi05 qemu-phoenix-kvm info help qemu-headless-safe qemu-phoenix-resurrection qemu-release-phoenix-resurrection keygen-kernel keygen-tls-roots keygen-net-pacts sign-kernel verify-kernel iso-signed-test _sign_kernel _system_key _seal_root sbomuefi-image test-verified-boot

# ── Tools & Security Profiles (S1: 1 repo, 2 profiles, 0 forks) ──────────────
EXO_PROFILE ?= pure
ifneq ($(filter pure compat,$(EXO_PROFILE)),$(EXO_PROFILE))
$(error EXO_PROFILE must be 'pure' (default) or 'compat', got: '$(EXO_PROFILE)')
endif

CARGO          = cargo
KERNEL_DIR     = kernel
ISO_WORKDIR    = iso_build
ISO_OUTPUT     = exo-os.iso
ISO_EXOFS_DISK ?= target/iso/exofs-root.img
ISO_EXOFS_DISK_SIZE ?= 64M
BAREMETAL_TARGET ?= x86_64-unknown-none
ifeq ($(EXO_PROFILE),pure)
KERNEL_PROFILE_FEATURES ?= strict_exec_signatures
else
KERNEL_PROFILE_FEATURES ?=
endif
KERNEL_EXTRA_FEATURES ?=
# Day of these sources: no clock can be right before it. The day only: a commit does not build all again.
export EXO_BUILD_DATE ?= $(shell echo $$(( $$(git log -1 --format=%ct 2>/dev/null || echo 1767225600) / 86400 * 86400 )))
# PEM bundle of TLS trust anchors, packed and signed into /etc/exo-tls/roots.signed (empty: none).
EXO_TLS_ROOTS ?=
EXO_TLS_ROOTS_SEED ?= .secrets/tls_roots.seed
EXO_TLS_ROOTS_PUBKEY_RS = libs/exo-tls-client/src/roots_pubkey.rs
# Network/TLS plan phase 4: network policy source and its signing seed.
EXO_NET_PACTS ?= config/exonet/pacts.conf
EXO_NET_PACTS_SEED ?= .secrets/net_pacts.seed
EXO_NET_PACTS_PUBKEY_RS = libs/exo-netpolicy/src/pacts_pubkey.rs
KERNEL_ALL_FEATURES = $(strip $(KERNEL_PROFILE_FEATURES) $(KERNEL_EXTRA_FEATURES))
ifneq ($(KERNEL_ALL_FEATURES),)
KERNEL_FEATURE_FLAGS = --features "$(KERNEL_ALL_FEATURES)"
else
KERNEL_FEATURE_FLAGS =
endif
USERSPACE_TARGET_JSON ?= $(abspath x86_64-exo-userspace.json)
USERSPACE_TARGET_DIR  ?= x86_64-exo-userspace
EXO_STD_TARGET_JSON   ?= $(abspath x86_64-unknown-exo.json)
EXO_STD_TARGET_DIR    ?= x86_64-unknown-exo
# Programs that cannot be moved: nothing of the system is one, but the kernel starts them.
EXO_STD_FIXED_TARGET_JSON ?= $(abspath targets/x86_64-unknown-exo-fixed.json)
EXO_STD_FIXED_TARGET_DIR  ?= x86_64-unknown-exo-fixed
LOADER_TARGET_JSON    ?= $(abspath x86_64-exo-loader.json)
LOADER_TARGET_DIR     ?= x86_64-exo-loader
CARGO_TEST_FLAGS = -Z panic-abort-tests
CARGO_BAREMETAL_FLAGS = --offline -Z build-std=core,alloc,compiler_builtins -Z build-std-features=compiler-builtins-mem
CARGO_USERSPACE_FLAGS = --offline -Z build-std=core,alloc,compiler_builtins -Z build-std-features=compiler-builtins-mem -Z json-target-spec
CARGO_EXO_STD_FLAGS = --offline -Z build-std=core,alloc,std,panic_abort -Z build-std-features=compiler-builtins-mem -Z json-target-spec --config 'patch.crates-io.libc.path="$(abspath libs/vendors/libc)"'
HOST_TEST_TARGET ?= x86_64-unknown-linux-gnu
HOST_TEST_OVERRIDES = --target $(HOST_TEST_TARGET)

# Kernel signature (verified boot exo-verity / exo-boot). Private key lives in
# .secrets/ (gitignored); public key is embedded in the bootloader.
KERNEL_SIGNER_SEED ?= .secrets/kernel_signing.seed
KERNEL_SIGNER      = $(CARGO) run --locked -q -p exo-kernel-signer --
# exo-boot refuses a kernel, and a kernel refuses programs, older than this number says.
SECURITY_VERSION  := $(shell grep -v '^\#' config/security-version)

# Kernel built by cargo (in workspace target/)
KERNEL_BIN_DBG  = target/x86_64-unknown-none/debug/exo-os-kernel
KERNEL_BIN_REL  = target/x86_64-unknown-none/release/exo-os-kernel
KERNEL_A_DBG    = target/exophoenix/kernel-a-debug.elf
KERNEL_A_REL    = target/exophoenix/kernel-a-release.elf
ROOTFS_RAW_DIR = target/$(USERSPACE_TARGET_DIR)/debug
ROOTFS_STD_RAW_DIR = target/$(EXO_STD_TARGET_DIR)/debug
ROOTFS_STD_FIXED_RAW_DIR = target/$(EXO_STD_FIXED_TARGET_DIR)/debug
ROOTFS_LOADER_RAW_DIR = target/$(LOADER_TARGET_DIR)/debug
ROOTFS_STAGING_DIR = target/exofs-rootfs
COREUTILS_MANIFEST = userspace/apps/coreutils/Cargo.toml
COMPLIANCE_MANIFEST = tests/exo-compliance/Cargo.toml
STRIP_TOOL ?= $(shell command -v llvm-strip 2>/dev/null || command -v strip 2>/dev/null || echo :)
ROOTFS_SERVER_PACKAGES = \
	-p exo-init-server \
	-p exo-ipc-router \
	-p exo-memory-server \
	-p exo-vfs-server \
	-p exo-crypto-server \
	-p exo-device-server \
	-p exo-virtio-drivers \
	-p exo-e1000-driver \
	-p exo-virtio-net-driver \
	-p exo-loopback-driver \
	-p exo-network-server \
	-p exo-scheduler-server \
	-p exo-input-server \
	-p exo-fb-server \
	-p exo-tty-server \
	-p exo-ps2-input \
	-p exo-shield \
	-p exo-audio-server \
	-p exo-usb-server
ROOTFS_SERVER_FEATURES = -F exo-network-server/baremetal-bin
# The tests of conformity need `root` at the console. A system for people does not have it.
ifneq ($(P3_PROBE)$(COMPLIANCE_PROBE),)
ROOTFS_SERVER_FEATURES += -F exo-init-server/root-session
endif
ROOTFS_SBIN_BINS = \
	exo-init-server \
	exo-ipc-router \
	exo-memory-server \
	exo-vfs-server \
	exo-crypto-server \
	exo-device-server \
	exo-virtio-drivers \
	exo-e1000-driver \
	exo-virtio-net-driver \
	exo-loopback-driver \
	exo-network-server \
	exo-scheduler-server \
	exo-input-server \
	exo-fb-server \
	exo-tty-server \
	exo-ps2-input \
	exo-shield \
	exo-audio-server \
	exo-usb-server
ROOTFS_BIN_BINS = \
	basename \
	calendar \
	cat \
	chmod \
	clear \
	cp \
	cut \
	date \
	dd \
	dirname \
	echo \
	env \
	false \
	find \
	grep \
	head \
	ipc-stat \
	kill \
	ls \
	meminfo \
	mkdir \
	mv \
	ps \
	pwd \
	rm \
	rmdir \
	seq \
	sleep \
	sort \
	stat \
	sync \
	syscall-stat \
	tail \
	tee \
	top \
	touch \
	tr \
	tree \
	true \
	uname \
	uniq \
	uptime \
	wc \
	whoami \
	id

# ── QEMU ─────────────────────────────────────────────────────────────────────
# Automatic WSLg graphical display detection on Windows 11
ifeq ($(DISPLAY),)
ifneq ($(wildcard /tmp/.X11-unix/X0),)
export DISPLAY := :0
endif
endif
# FIX-WSLG-GTK: under WSLg, GTK3's native Wayland backend in QEMU eventually freezes
# input/display and crashes with "Gdk-Message: Error 71 (Protocol error) dispatching
# to Wayland display". Forcing GDK_BACKEND=x11 routes QEMU via XWayland (DISPLAY=:0)
# stably while preserving cursor and interactive window behavior.
ifeq ($(GDK_BACKEND),)
ifneq ($(wildcard /mnt/wslg/.),)
export GDK_BACKEND := x11
endif
endif

# Common QEMU parameters (modern Q35 machine, 4 GiB, ISO boot)
QEMU = qemu-system-x86_64
# Automatic KVM acceleration with split IOAPIC (required for PS/2 IRQ1/IRQ12) — override: QEMU_MACHINE_FLAGS="-machine q35"
QEMU_MACHINE_FLAGS ?= $(shell [ -r /dev/kvm ] && [ -w /dev/kvm ] && echo "-machine q35,accel=kvm,kernel-irqchip=split -cpu host -smp 2" || echo "-machine q35")
QEMU_COMMON_FLAGS  = $(QEMU_MACHINE_FLAGS)
QEMU_COMMON_FLAGS += -m 4G
QEMU_COMMON_FLAGS += -boot d
# Note: -no-reboot / -no-shutdown are reserved for headless/CI profiles (QEMU_HEADLESS_SAFE_FLAGS)
# so that Shutdown (ACPI S5) and Reboot (0xCF9) genuinely work in `make qemu`.
# FIX-PERF: Do not trace all interrupts (-d int) continuously to avoid
# massive slowdown of QEMU CPU emulation on disk under WSL.
ifneq ($(QEMU_INT_TRACE),)
QEMU_COMMON_FLAGS += -d int,cpu_reset -D /tmp/qemu-exoos.log
endif
# Debug output on port 0xE9 → file /tmp/e9k.txt (QEMU debugcon)
QEMU_COMMON_FLAGS += -debugcon file:/tmp/e9k.txt
# isa-debug-exit: allows the OS to signal an exit code to QEMU
QEMU_COMMON_FLAGS += -device isa-debug-exit,iobase=0xf4,iosize=0x04
# QMP socket for interactive control and screenshots
QEMU_COMMON_FLAGS += -qmp unix:/tmp/qmp-sock,server,nowait

# Interactive GTK display (native ExoOS cursor hidden/captured cleanly with no double cursor)
ifneq ($(DISPLAY),)
QEMU_DISPLAY_FLAGS ?= -display gtk
else
QEMU_DISPLAY_FLAGS ?=
endif

# Canonical interactive graphical variant (VirtIO-GPU PCI 1.2 + 1920x1080 VBE framebuffer)
QEMU_VGA_FLAGS ?= -device virtio-vga,xres=1920,yres=1080
QEMU_FLAGS = $(QEMU_COMMON_FLAGS) $(QEMU_VGA_FLAGS) $(QEMU_DISPLAY_FLAGS) -serial stdio

# Headless terminal variant (automatic console/monitor multiplexing on stdio)
QEMU_NOGRAPHIC_FLAGS = $(QEMU_COMMON_FLAGS) -nographic

# "Zero-surprise" headless variant: no shared stdio.
# Uses dedicated log files to avoid the conflict
# "cannot use stdio by multiple character devices".
QEMU_SAFE_SERIAL_LOG ?= /tmp/exoos-serial.log
QEMU_SAFE_INT_LOG    ?= /tmp/exoos-qemu-int.log
QEMU_SAFE_E9_LOG     ?= /tmp/exoos-e9.log
QEMU_EXOFS_DISK      ?= target/qemu/exofs-root.img
QEMU_EXOFS_DISK_SIZE ?= 512M
QEMU_EXOFS_DRIVE_FLAGS = -drive if=none,file=$(QEMU_EXOFS_DISK),format=raw,id=exofs0,cache=writeback -device virtio-blk-pci,drive=exofs0,disable-modern=on,disable-legacy=off,indirect_desc=off,event_idx=off,queue-size=16
QEMU_E1000_NET_FLAGS    = -netdev user,id=exoe1000 -device e1000,netdev=exoe1000,mac=02:45:58:4f:00:02
QEMU_VIRTIO_NET_FLAGS   = -netdev user,id=exovirtio -device virtio-net-pci-non-transitional,netdev=exovirtio,mac=02:45:58:4f:00:01
QEMU_CANONICAL_NET_FLAGS = $(QEMU_VIRTIO_NET_FLAGS) $(QEMU_E1000_NET_FLAGS)
QEMU_NET_FLAGS          ?= $(QEMU_CANONICAL_NET_FLAGS)
ifeq ($(strip $(QEMU_NET_FLAGS)),)
override QEMU_NET_FLAGS := $(QEMU_CANONICAL_NET_FLAGS)
endif

# Audio configuration (Intel HDA + Sound Chime)
export PULSE_SERVER ?= $(shell if [ -z "$$PULSE_SERVER" ] && [ -S "/mnt/wslg/PulseServer" ]; then echo "unix:/mnt/wslg/PulseServer"; else echo "$$PULSE_SERVER"; fi)
QEMU_AUDIO_DRIVER ?= $(shell if [ -n "$$PULSE_SERVER" ] || [ -S "/mnt/wslg/PulseServer" ]; then echo pa; else echo none; fi)
ifeq ($(QEMU_AUDIO_DRIVER),pa)
QEMU_AUDIO_FLAGS   = -audiodev pa,id=snd0,out.mixing-engine=on -device intel-hda -device hda-duplex,audiodev=snd0
else
QEMU_AUDIO_FLAGS   = -audiodev none,id=snd0 -device intel-hda -device hda-duplex,audiodev=snd0
endif

# USB configuration (xHCI Host Controller + Mass Storage)
QEMU_USB_DISK      ?= target/qemu/usb.img
QEMU_USB_FLAGS     = -device qemu-xhci,id=xhci -drive if=none,id=usbdisk,file=$(QEMU_USB_DISK),format=raw -device usb-storage,bus=xhci.0,drive=usbdisk

QEMU_HEADLESS_SAFE_FLAGS  = -machine q35
QEMU_HEADLESS_SAFE_FLAGS += -m 4G
QEMU_HEADLESS_SAFE_FLAGS += -boot d
QEMU_HEADLESS_SAFE_FLAGS += -vga std
QEMU_HEADLESS_SAFE_FLAGS += -serial file:$(QEMU_SAFE_SERIAL_LOG)
QEMU_HEADLESS_SAFE_FLAGS += -no-reboot
QEMU_HEADLESS_SAFE_FLAGS += -no-shutdown
QEMU_HEADLESS_SAFE_FLAGS += -d int,cpu_reset -D $(QEMU_SAFE_INT_LOG)
QEMU_HEADLESS_SAFE_FLAGS += -debugcon file:$(QEMU_SAFE_E9_LOG)
QEMU_HEADLESS_SAFE_FLAGS += -device isa-debug-exit,iobase=0xf4,iosize=0x04

$(QEMU_EXOFS_DISK): rootfs-image

$(QEMU_USB_DISK):
	@mkdir -p target/qemu
	@echo "$(BLUE)[usb] Creating virtual USB drive image: $(QEMU_USB_DISK)...$(NC)"
	@dd if=/dev/zero of=$(QEMU_USB_DISK) bs=1M count=32 2>/dev/null || true
	@mkfs.vfat -F 32 $(QEMU_USB_DISK) 2>/dev/null || mkfs.fat $(QEMU_USB_DISK) 2>/dev/null || true

# Colors
BLUE   = \033[0;34m
GREEN  = \033[0;32m
YELLOW = \033[0;33m
RED    = \033[0;31m
CYAN   = \033[0;36m
NC     = \033[0m

# ── Targets ──────────────────────────────────────────────────────────────────

all: iso

## 1a. Build Ring 1 binaries installed in the root ExoFS image
build-rootfs-binaries:
	@echo "$(BLUE)[rootfs] Building Ring 1 servers for /sbin, /bin, and /lib...$(NC)"
	@bash scripts/prepare_exo_rust_src.sh "$(CURDIR)/target/exo-rust-src/library"
	@$(CARGO) build --locked $(ROOTFS_SERVER_PACKAGES) $(ROOTFS_SERVER_FEATURES) --target $(USERSPACE_TARGET_JSON) $(CARGO_USERSPACE_FLAGS)
	@__CARGO_TESTS_ONLY_SRC_ROOT="$(CURDIR)/target/exo-rust-src/library" $(CARGO) build --locked -p exo-exosh -p exo-compositor -p exo-net-policy-server --target $(EXO_STD_TARGET_JSON) $(CARGO_EXO_STD_FLAGS)
	@__CARGO_TESTS_ONLY_SRC_ROOT="$(CURDIR)/target/exo-rust-src/library" $(CARGO) build --locked --manifest-path $(COREUTILS_MANIFEST) --bins --target-dir target --target $(EXO_STD_TARGET_JSON) $(CARGO_EXO_STD_FLAGS)
	@if [ "$(EXO_PROFILE)" = "compat" ] || [ -n "$(P3_PROBE)$(COMPLIANCE_PROBE)" ]; then \
		$(CARGO) build --locked -p exo-loader --features dynamic_linking --target $(LOADER_TARGET_JSON) $(CARGO_USERSPACE_FLAGS); \
	fi
	@rm -rf "$(ROOTFS_STAGING_DIR)" 2>/dev/null || (sleep 1 && rm -rf "$(ROOTFS_STAGING_DIR)") || true
	@mkdir -p "$(ROOTFS_STAGING_DIR)/sbin" "$(ROOTFS_STAGING_DIR)/bin" "$(ROOTFS_STAGING_DIR)/lib" "$(ROOTFS_STAGING_DIR)/mnt" "$(ROOTFS_STAGING_DIR)/tmp" "$(ROOTFS_STAGING_DIR)/apps" "$(ROOTFS_STAGING_DIR)/run" "$(ROOTFS_STAGING_DIR)/etc/exo-desktop" "$(ROOTFS_STAGING_DIR)/etc/exoshield" "$(ROOTFS_STAGING_DIR)/usr/share/themes/exo-strata" "$(ROOTFS_STAGING_DIR)/usr/share/icons/exo-strata" "$(ROOTFS_STAGING_DIR)/home/user/Desktop" "$(ROOTFS_STAGING_DIR)/home/user/Documents" "$(ROOTFS_STAGING_DIR)/home/user/Notes" "$(ROOTFS_STAGING_DIR)/home/user/Downloads" "$(ROOTFS_STAGING_DIR)/home/user/Pictures" "$(ROOTFS_STAGING_DIR)/home/user/Projects"
	@# TLS plan phase 3: signed trust-anchor store (EXOROOT1 + EXOSIG01 Ed25519 footer).
	@if [ -n "$(EXO_TLS_ROOTS)" ]; then \
		if [ -f "$(EXO_TLS_ROOTS_SEED)" ]; then \
			mkdir -p target/exo-tls "$(ROOTFS_STAGING_DIR)/etc/exo-tls" && \
			$(CARGO) run --locked -q -p exo-tls-roots -- pack "$(EXO_TLS_ROOTS)" target/exo-tls/roots.signed && \
			$(KERNEL_SIGNER) sign target/exo-tls/roots.signed --seed "$(EXO_TLS_ROOTS_SEED)" && \
			cp target/exo-tls/roots.signed "$(ROOTFS_STAGING_DIR)/etc/exo-tls/roots.signed" || exit 1; \
		else \
			echo "$(YELLOW)[tls] Key missing ($(EXO_TLS_ROOTS_SEED)) — root store NOT staged (make keygen-tls-roots).$(NC)"; \
		fi; \
	fi
	@printf "# Welcome to ExoOS 0.2.0\n\nYour personal workspace /home/user is fully writable.\nYou can create, edit, and save files in Documents, Notes, Desktop, or Projects.\n" > "$(ROOTFS_STAGING_DIR)/home/user/Documents/Welcome.txt"
	@printf "// ExoOS Notes\nType your text here and press Ctrl+S to save.\n" > "$(ROOTFS_STAGING_DIR)/home/user/Notes/Notes.txt"
	@cp config/users/passwd config/users/group "$(ROOTFS_STAGING_DIR)/etc/"
	@cp config/exoshield/rules "$(ROOTFS_STAGING_DIR)/etc/exoshield/"
	@printf "[compositor]\nbackend = \"virtio-gpu+vesa-shadow\"\nsocket = \"/run/user/wayland-0\"\ntheme = \"exo-strata\"\ncursor_size = 64\n" > "$(ROOTFS_STAGING_DIR)/etc/exo-desktop/wayland.conf"
	@printf "[theme]\nname = \"Exo-Strata Aurora\"\nwallpaper_top = \"#0d2642\"\nwallpaper_mid = \"#113256\"\nwallpaper_bottom = \"#0a1e36\"\naccent = \"#00c5ff\"\nwindow_border = \"#2e77b0\"\n" > "$(ROOTFS_STAGING_DIR)/usr/share/themes/exo-strata/theme.toml"
	@printf "cursor_pointer_64x64_argb8888\nicon_terminal_32x32\nicon_exodoctor_32x32\nicon_calendar_32x32\nicon_exofs_32x32\n" > "$(ROOTFS_STAGING_DIR)/usr/share/icons/exo-strata/icons.manifest"
	@for bin in $(ROOTFS_SBIN_BINS); do \
		cp "$(ROOTFS_RAW_DIR)/$$bin" "$(ROOTFS_STAGING_DIR)/sbin/$$bin"; \
		if [ "$(STRIP_TOOL)" != ":" ]; then "$(STRIP_TOOL)" --strip-all "$(ROOTFS_STAGING_DIR)/sbin/$$bin" 2>/dev/null || true; fi; \
	done
	@# Network/TLS plan phase 4: the network policy Arbiter (std).
	@cp "$(ROOTFS_STD_RAW_DIR)/exo-net-policy-server" "$(ROOTFS_STAGING_DIR)/sbin/exo-net-policy-server"
	@if [ "$(STRIP_TOOL)" != ":" ]; then "$(STRIP_TOOL)" --strip-all "$(ROOTFS_STAGING_DIR)/sbin/exo-net-policy-server"; fi
	@if command -v llvm-strip >/dev/null 2>&1; then \
		llvm-strip --strip-sections "$(ROOTFS_STAGING_DIR)/sbin/exo-net-policy-server"; \
	elif strip --help 2>/dev/null | grep -q -- '--strip-section-headers'; then \
		strip --strip-section-headers "$(ROOTFS_STAGING_DIR)/sbin/exo-net-policy-server"; \
	fi
	@# Network/TLS plan phase 4: signed network policy (EXOPACT1 + EXOSIG01 Ed25519 footer).
	@if [ -f "$(EXO_NET_PACTS_SEED)" ]; then \
		mkdir -p target/exonet "$(ROOTFS_STAGING_DIR)/etc/exonet" && \
		$(CARGO) run --locked -q -p exo-net-pacts -- pack "$(EXO_NET_PACTS)" target/exonet/pacts.signed && \
		$(KERNEL_SIGNER) sign target/exonet/pacts.signed --seed "$(EXO_NET_PACTS_SEED)" && \
		cp target/exonet/pacts.signed "$(ROOTFS_STAGING_DIR)/etc/exonet/pacts.signed" || exit 1; \
	else \
		echo "$(YELLOW)[netpolicy] Key missing ($(EXO_NET_PACTS_SEED)) — policy NOT staged: network frozen (loopback only) until signed (make keygen-net-pacts).$(NC)"; \
	fi
	@# S5B: Stage isolated Stratum 2 Wayland compositor (`exo-compositor`, std, zero MMIO)
	@cp "$(ROOTFS_STD_RAW_DIR)/exo-compositor" "$(ROOTFS_STAGING_DIR)/sbin/exo-compositor"
	@if [ "$(STRIP_TOOL)" != ":" ]; then "$(STRIP_TOOL)" --strip-all "$(ROOTFS_STAGING_DIR)/sbin/exo-compositor"; fi
	@if command -v llvm-strip >/dev/null 2>&1; then \
		llvm-strip --strip-sections "$(ROOTFS_STAGING_DIR)/sbin/exo-compositor"; \
	elif strip --help 2>/dev/null | grep -q -- '--strip-section-headers'; then \
		strip --strip-section-headers "$(ROOTFS_STAGING_DIR)/sbin/exo-compositor"; \
	fi
	@# The ELF loader only needs program headers: section headers are dropped (llvm-strip /
	@# GNU strip >= 2.41) to shrink the blob.
	@for bin in exosh $(ROOTFS_BIN_BINS); do \
		cp "$(ROOTFS_STD_RAW_DIR)/$$bin" "$(ROOTFS_STAGING_DIR)/bin/$$bin"; \
		if [ "$(STRIP_TOOL)" != ":" ]; then "$(STRIP_TOOL)" --strip-all "$(ROOTFS_STAGING_DIR)/bin/$$bin"; fi; \
		if command -v llvm-strip >/dev/null 2>&1; then \
			llvm-strip --strip-sections "$(ROOTFS_STAGING_DIR)/bin/$$bin"; \
		elif strip --help 2>/dev/null | grep -q -- '--strip-section-headers'; then \
			strip --strip-section-headers "$(ROOTFS_STAGING_DIR)/bin/$$bin"; \
		else \
			echo "ERROR: neither llvm-strip nor GNU strip >= 2.41 is installed" >&2; \
			exit 1; \
		fi; \
	done
	@if [ "$(EXO_PROFILE)" = "compat" ] || [ -n "$(P3_PROBE)$(COMPLIANCE_PROBE)" ]; then \
		cp "$(ROOTFS_LOADER_RAW_DIR)/exo-loader" "$(ROOTFS_STAGING_DIR)/lib/ld-exo.so"; \
		if [ "$(STRIP_TOOL)" != ":" ]; then "$(STRIP_TOOL)" --strip-all "$(ROOTFS_STAGING_DIR)/lib/ld-exo.so" 2>/dev/null || true; fi; \
		printf "# ExoShield default confinement policy for exo compat run\npromises=0x1e45f\npledge = stdio,rpath,wpath,cpath,tmppath,unix,exec,shm,signal,tty,futex\nforbid_inet = true\nforbid_abstract_unix = true\nforbid_ring1_critical_ipc = true\nforbid_endpoints = device_server,crypto_server,memory_server,init_server\n" > "$(ROOTFS_STAGING_DIR)/etc/exoshield/compat_default.policy"; \
	fi
	@if [ "$(EXO_PROFILE)" = "compat" ] && [ -z "$(P3_PROBE)$(COMPLIANCE_PROBE)" ]; then \
		echo "$(BLUE)[rootfs] EXO_PROFILE=compat: building musl-exo (/lib/libc.a + /lib/ld-exo.so)$(NC)"; \
		bash scripts/build_musl_exo.sh && \
		if [ -f target/musl-exo/sysroot/lib/libc.so ]; then cp target/musl-exo/sysroot/lib/libc.so "$(ROOTFS_STAGING_DIR)/lib/"; fi; \
	fi
	@if [ -n "$(P3_PROBE)$(COMPLIANCE_PROBE)" ]; then \
		echo "$(BLUE)[rootfs] P3_PROBE=1: Phase 3 probes (ld-exo.so + musl-exo) in /bin and /lib$(NC)"; \
		bash scripts/build_musl_exo.sh && bash scripts/build_p3_probe.sh && \
		cp target/p3-probe/p3dyn target/p3-probe/p3musl "$(ROOTFS_STAGING_DIR)/bin/" && \
		cp target/p3-probe/libp3a.so target/p3-probe/libp3b.so target/p3-probe/libp3c.so "$(ROOTFS_STAGING_DIR)/lib/"; \
	fi
	@if [ "$(EXO_PROFILE)" = "pure" ] && [ -z "$(P3_PROBE)$(COMPLIANCE_PROBE)" ]; then \
		rm -f "$(ROOTFS_STAGING_DIR)/lib/libc.a" "$(ROOTFS_STAGING_DIR)/lib/libc.so" "$(ROOTFS_STAGING_DIR)/lib/"crt*.o "$(ROOTFS_STAGING_DIR)/lib/ld-exo.so" "$(ROOTFS_STAGING_DIR)/bin/p3dyn" "$(ROOTFS_STAGING_DIR)/bin/p3musl" "$(ROOTFS_STAGING_DIR)/lib/libp3"*.so; \
		rm -rf target/rootfs-pure-staging && cp -a "$(ROOTFS_STAGING_DIR)" target/rootfs-pure-staging; \
	fi
	@if [ -n "$(COMPLIANCE_PROBE)" ]; then \
		echo "$(BLUE)[rootfs] COMPLIANCE_PROBE=1: building /bin/exo-compliance-runner + /bin/exo-compliance-fixed$(NC)"; \
		__CARGO_TESTS_ONLY_SRC_ROOT="$(CURDIR)/target/exo-rust-src/library" $(CARGO) build --locked --manifest-path $(COMPLIANCE_MANIFEST) --bins --target-dir target --target $(EXO_STD_TARGET_JSON) $(CARGO_EXO_STD_FLAGS) && \
		cp "$(ROOTFS_STD_RAW_DIR)/exo-compliance-runner" "$(ROOTFS_STAGING_DIR)/bin/exo-compliance-runner" && \
		__CARGO_TESTS_ONLY_SRC_ROOT="$(CURDIR)/target/exo-rust-src/library" $(CARGO) build --locked --manifest-path $(COMPLIANCE_MANIFEST) --bins --target-dir target --target $(EXO_STD_FIXED_TARGET_JSON) $(CARGO_EXO_STD_FLAGS) && \
		cp "$(ROOTFS_STD_FIXED_RAW_DIR)/exo-compliance-runner" "$(ROOTFS_STAGING_DIR)/bin/exo-compliance-fixed" && \
		for cbin in exo-compliance-runner exo-compliance-fixed; do \
			if [ "$(STRIP_TOOL)" != ":" ]; then "$(STRIP_TOOL)" --strip-all "$(ROOTFS_STAGING_DIR)/bin/$$cbin"; fi && \
			if command -v llvm-strip >/dev/null 2>&1; then \
				llvm-strip --strip-sections "$(ROOTFS_STAGING_DIR)/bin/$$cbin"; \
			elif strip --help 2>/dev/null | grep -q -- '--strip-section-headers'; then \
				strip --strip-section-headers "$(ROOTFS_STAGING_DIR)/bin/$$cbin"; \
			fi; \
		done; \
	fi
	@echo "$(GREEN)[OK] Rootfs staging ready: $(ROOTFS_STAGING_DIR)$(NC)"

build-musl-exo:
	@echo "$(BLUE)[musl-exo] Building C sysroot (libc.a + crt1/Scrt1/rcrt1)...$(NC)"
	@bash scripts/build_musl_exo.sh

rootfs-image: build-rootfs-binaries
	@$(MAKE) --no-print-directory _seal_root
	@echo "$(BLUE)[rootfs] Creating ExoFS image: $(QEMU_EXOFS_DISK) ($(QEMU_EXOFS_DISK_SIZE))$(NC)"
	@mkdir -p $(dir $(QEMU_EXOFS_DISK))
	@$(CARGO) run --locked -p exofs-mkroot -- --image "$(QEMU_EXOFS_DISK)" --size "$(QEMU_EXOFS_DISK_SIZE)" --root "$(ROOTFS_STAGING_DIR)"

## 1. Debug kernel build (fast, full symbols)
build: _system_key
	@echo "$(BLUE)[1/2] Building clean ExoPhoenix Kernel A (release, profile=$(EXO_PROFILE))...$(NC)"
	@mkdir -p target/exophoenix
	@cd $(KERNEL_DIR) && $(WITH_SYSTEM_KEY) EXOPHOENIX_BUILD_ROLE=A $(CARGO) build --locked --release --target $(BAREMETAL_TARGET) $(CARGO_BAREMETAL_FLAGS) $(KERNEL_FEATURE_FLAGS)
	@cmp -s $(KERNEL_BIN_REL) $(KERNEL_A_DBG) || cp $(KERNEL_BIN_REL) $(KERNEL_A_DBG)
	@echo "$(BLUE)[2/2] Building Kernel B with embedded Kernel A image (debug, profile=$(EXO_PROFILE))...$(NC)"
	@cd $(KERNEL_DIR) && $(WITH_SYSTEM_KEY) KERNEL_A_IMAGE_PATH="$(abspath $(KERNEL_A_DBG))" EXOPHOENIX_RESCUE_TEST="$(EXOPHOENIX_RESCUE_TEST)" $(CARGO) build --locked --target $(BAREMETAL_TARGET) $(CARGO_BAREMETAL_FLAGS) $(KERNEL_FEATURE_FLAGS)
	@echo "$(GREEN)[OK] Kernel built: $(KERNEL_BIN_DBG)$(NC)"
	@$(MAKE) --no-print-directory _sign_kernel KERNEL_BIN=$(KERNEL_BIN_DBG)

## 2. Release kernel build (optimized, LTO, smaller)
release: _system_key
	@echo "$(BLUE)[1/2] Building clean ExoPhoenix Kernel A (release, profile=$(EXO_PROFILE))...$(NC)"
	@mkdir -p target/exophoenix
	@cd $(KERNEL_DIR) && $(WITH_SYSTEM_KEY) EXOPHOENIX_BUILD_ROLE=A $(CARGO) build --locked --release --target $(BAREMETAL_TARGET) $(CARGO_BAREMETAL_FLAGS) $(KERNEL_FEATURE_FLAGS)
	@cp $(KERNEL_BIN_REL) $(KERNEL_A_REL)
	@echo "$(BLUE)[2/2] Building Kernel B with embedded Kernel A image (release, profile=$(EXO_PROFILE))...$(NC)"
	@cd $(KERNEL_DIR) && $(WITH_SYSTEM_KEY) KERNEL_A_IMAGE_PATH="$(abspath $(KERNEL_A_REL))" EXOPHOENIX_RESCUE_TEST="$(EXOPHOENIX_RESCUE_TEST)" $(CARGO) build --locked --release --target $(BAREMETAL_TARGET) $(CARGO_BAREMETAL_FLAGS) $(KERNEL_FEATURE_FLAGS)
	@echo "$(GREEN)[OK] Kernel built: $(KERNEL_BIN_REL)$(NC)"
	@$(MAKE) --no-print-directory _sign_kernel KERNEL_BIN=$(KERNEL_BIN_REL)

# ── Kernel signature (verified boot — exo-verity / exo-boot) ──────────────────
## Generate the kernel signing keypair (private → .secrets/, gitignored).
## Generate the TLS root-store signing keypair (private → .secrets/, public → exo-tls-client).
keygen-tls-roots:
	@$(KERNEL_SIGNER) keygen --seed "$(EXO_TLS_ROOTS_SEED)" --pubkey-rs "$(EXO_TLS_ROOTS_PUBKEY_RS)" --pubkey-const TLS_ROOTS_PUBLIC_KEY

## Network policy signing key (phase 4): seed in .secrets/, public key rewritten in exo-netpolicy
keygen-net-pacts:
	@$(KERNEL_SIGNER) keygen --seed "$(EXO_NET_PACTS_SEED)" --pubkey-rs "$(EXO_NET_PACTS_PUBKEY_RS)" --pubkey-const NET_PACTS_PUBLIC_KEY

keygen-kernel:
	@$(KERNEL_SIGNER) keygen

## Sign the existing debug kernel ELF (EXOSIG01 footer = Ed25519 over SHA-512).
sign-kernel:
	@$(MAKE) --no-print-directory _sign_kernel KERNEL_BIN=$(KERNEL_BIN_DBG)

## Verify the debug kernel ELF signature (exit ≠ 0 if not Verified).
verify-kernel:
	@$(KERNEL_SIGNER) verify $(KERNEL_BIN_DBG)

## Generate deterministic CycloneDX 1.5 SBOM + SHA256SUMS (target/sbom/).
sbom:
	@python3 tools/generate_sbom.py --include-built-artifacts --check

# Internal: what the kernel is built with to check the disk by itself when GRUB, that checks nothing,
# has started it. Empty without the private key: the kernel then runs whatever is on the disk.
SYSTEM_KEY_FILE = $(abspath target/exophoenix/system-key)
WITH_SYSTEM_KEY = EXO_SYSTEM_KEY="$$(cat $(SYSTEM_KEY_FILE))"
_system_key:
	@mkdir -p $(dir $(SYSTEM_KEY_FILE))
	@if [ -f "$(KERNEL_SIGNER_SEED)" ]; then \
		$(KERNEL_SIGNER) system-key --seed "$(KERNEL_SIGNER_SEED)" --security-version $(SECURITY_VERSION) > $(SYSTEM_KEY_FILE) || exit 1; \
	else \
		printf '' > $(SYSTEM_KEY_FILE); \
	fi

# Internal: signs the list of the programs and settings in $(ROOTFS_STAGING_DIR) if the private key exists.
_seal_root:
	@rm -f "$(ROOTFS_STAGING_DIR)/etc/exo/system.signed"
	@if [ -f "$(KERNEL_SIGNER_SEED)" ]; then \
		$(KERNEL_SIGNER) seal-root "$(ROOTFS_STAGING_DIR)" --seed "$(KERNEL_SIGNER_SEED)" --security-version $(SECURITY_VERSION) || exit 1; \
	else \
		echo "$(YELLOW)[sign] Key missing ($(KERNEL_SIGNER_SEED)) — programs NOT signed: a kernel verified by exo-boot refuses them.$(NC)"; \
	fi

# Internal: signs $(KERNEL_BIN) if the private key exists, otherwise warns (permissive dev mode).
_sign_kernel:
	@if [ -f "$(KERNEL_SIGNER_SEED)" ]; then \
		echo "$(BLUE)[sign] Ed25519 signing kernel: $(KERNEL_BIN)$(NC)"; \
		$(KERNEL_SIGNER) sign "$(KERNEL_BIN)" --seed "$(KERNEL_SIGNER_SEED)" --security-version $(SECURITY_VERSION) || exit 1; \
	else \
		echo "$(YELLOW)[sign] Key missing ($(KERNEL_SIGNER_SEED)) — kernel UNSIGNED (permissive dev mode).$(NC)"; \
		echo "$(YELLOW)        Generate it: make keygen-kernel$(NC)"; \
	fi

# ── ISO target (debug) ────────────────────────────────────────────────────────
## 3. Build bootable ISO image with GRUB 2 (Multiboot2)
iso: build rootfs-image
	@echo "$(BLUE)[2/2] Building GRUB 2 ISO (Multiboot2)...$(NC)"
	@$(MAKE) --no-print-directory _make_iso KERNEL_BIN=$(KERNEL_BIN_DBG)
	@echo "$(GREEN)[OK] ISO created: $(ISO_OUTPUT)$(NC)"
	@ls -lh $(ISO_OUTPUT)

## 3b. Build release ISO image
iso-release: release rootfs-image
	@echo "$(BLUE)[2/2] Building release ISO...$(NC)"
	@$(MAKE) --no-print-directory _make_iso KERNEL_BIN=$(KERNEL_BIN_REL)
	@echo "$(GREEN)[OK] Release ISO created: $(ISO_OUTPUT)$(NC)"
	@ls -lh $(ISO_OUTPUT)

## 3c. Debug ISO with ExoPhoenix self-destruct/resurrection enabled
iso-phoenix-resurrection:
	@$(MAKE) --no-print-directory iso EXOPHOENIX_RESCUE_TEST=1 KERNEL_EXTRA_FEATURES=qemu-compliance-exit ISO_OUTPUT=exo-os-phoenix.iso

## 3d. Release ISO with ExoPhoenix self-destruct/resurrection enabled
iso-release-phoenix-resurrection:
	@$(MAKE) --no-print-directory iso-release EXOPHOENIX_RESCUE_TEST=1 KERNEL_EXTRA_FEATURES=qemu-compliance-exit ISO_OUTPUT=exo-os-phoenix-release.iso

# Internal sub-target: assembles the ISO from the provided KERNEL_BIN parameter.
_make_iso:
	@rm -rf $(ISO_WORKDIR)
	@mkdir -p $(ISO_WORKDIR)/boot/grub
	@cp $(KERNEL_BIN) $(ISO_WORKDIR)/boot/exo-os-kernel
	@# FIX-BOOT-LEGACY: strip the kernel embedded in the ISO. The debug kernel (~53 MiB,
	@# including ~38 MiB of non-allocatable .debug sections) pushes program segments
	@# to high file offsets; legacy BIOS (SeaBIOS IDE, Bochs) fails to read them via
	@# INT 13h → reset during BIOS phase, kernel never loaded (q35/AHCI succeeded,
	@# masking the bug). Stripping (allocatable sections only) moves segments back to
	@# the start of the file → bootable on legacy PCs. Symbols remain in $(KERNEL_BIN)
	@# (target/, NOT stripped) for gdb (same addresses).
	@$(STRIP_TOOL) --strip-all $(ISO_WORKDIR)/boot/exo-os-kernel 2>/dev/null || true
	@cp bootloader/grub.cfg $(ISO_WORKDIR)/boot/grub/grub.cfg
	@echo "$(BLUE)[rootfs] Creating ExoFS ramdisk image for ISO: $(ISO_EXOFS_DISK) ($(ISO_EXOFS_DISK_SIZE))$(NC)"
	@mkdir -p target/iso
	@$(MAKE) --no-print-directory _seal_root
	@$(CARGO) run --locked -p exofs-mkroot -- --image "$(ISO_EXOFS_DISK)" --size "$(ISO_EXOFS_DISK_SIZE)" --root "$(ROOTFS_STAGING_DIR)"
	@cp "$(ISO_EXOFS_DISK)" "$(ISO_WORKDIR)/boot/exofs-root.img"
	@grub-mkrescue -o $(ISO_OUTPUT) $(ISO_WORKDIR) \
	    --compress=xz 2>&1 | grep -v "^$$" || true
	@rm -rf $(ISO_WORKDIR)

# ── Verified boot (UEFI firmware → exo-boot → signed kernel) ──────────────────
EXO_BOOT_EFI  = exo-boot/target/x86_64-unknown-uefi/release/exo-boot.efi
KERNEL_PUBKEY = exo-boot/src/kernel_loader/signing_key.rs
UEFI_IMAGE   ?= exo-os-uefi.img
# Optional: your own UEFI Secure Boot key and certificate (PEM), enrolled in the firmware `db`.
EXO_SB_KEY   ?=
EXO_SB_CERT  ?=

## Build a disk image that boots through exo-boot. Needs the kernel signing key, and mtools.
uefi-image: iso-release
	@$(KERNEL_SIGNER) verify $(KERNEL_BIN_REL) --pubkey-rs $(KERNEL_PUBKEY) || { \
		echo "$(YELLOW)exo-boot would refuse this kernel: it is not signed with the key of $(KERNEL_PUBKEY).$(NC)"; exit 1; }
	@cd exo-boot && $(CARGO) build --locked --release --target x86_64-unknown-uefi
	@if [ -n "$(EXO_SB_KEY)" ]; then \
		sbsign --key "$(EXO_SB_KEY)" --cert "$(EXO_SB_CERT)" --output $(EXO_BOOT_EFI) $(EXO_BOOT_EFI); \
	else \
		echo "$(YELLOW)[uefi] exo-boot.efi is not signed: UEFI Secure Boot must stay off (EXO_SB_KEY, EXO_SB_CERT).$(NC)"; \
	fi
	@python3 tools/make_uefi_image.py --efi $(EXO_BOOT_EFI) --kernel $(KERNEL_BIN_REL) --rootfs $(ISO_EXOFS_DISK) --out $(UEFI_IMAGE)

## Release ISO whose kernel checks the disk by itself, with a throwaway key (run_signed_iso_check.py).
SIGNED_ISO    ?= target/verify/signed.iso
THROWAWAY_SEED = target/verify/throwaway.seed
iso-signed-test:
	@mkdir -p target/verify
	@$(KERNEL_SIGNER) keygen --force --seed $(THROWAWAY_SEED) --pubkey-rs target/verify/throwaway.rs > /dev/null
	@$(MAKE) --no-print-directory iso-release KERNEL_SIGNER_SEED=$(THROWAWAY_SEED) ISO_OUTPUT=$(SIGNED_ISO)

## Boot signed, altered and unsigned kernels in QEMU, with and without Secure Boot (throwaway keys).
test-verified-boot:
	@python3 scripts/qemu/run_verified_boot.py

# ── QEMU Launch ───────────────────────────────────────────────────────────────
## 4. Launch Exo-OS in QEMU (from debug ISO)
qemu: iso $(QEMU_EXOFS_DISK) $(QEMU_USB_DISK)
	@echo "$(CYAN)Launching canonical QEMU (persistent ExoFS + VirtIO-net + e1000 + Intel-HDA + xHCI USB) — Ctrl+C to quit$(NC)"
	@echo "$(YELLOW)Interrupt log: /tmp/qemu-exoos.log$(NC)"
	@echo "$(BLUE)Net flags: $(QEMU_NET_FLAGS)$(NC)"
	PULSE_SERVER=$(PULSE_SERVER) $(QEMU) $(QEMU_FLAGS) $(QEMU_EXOFS_DRIVE_FLAGS) $(QEMU_NET_FLAGS) $(QEMU_AUDIO_FLAGS) $(QEMU_USB_FLAGS) -cdrom $(ISO_OUTPUT)

## 4a. Launch QEMU with Intel e1000 network transport
qemu-e1000: qemu

## 4a. Launch QEMU with VirtIO PCI network transport
qemu-virtio-net: qemu

## 4b. Launch in release mode
qemu-release: iso-release $(QEMU_EXOFS_DISK) $(QEMU_USB_DISK)
	@echo "$(CYAN)Launching QEMU (release)$(NC)"
	PULSE_SERVER=$(PULSE_SERVER) $(QEMU) $(QEMU_FLAGS) $(QEMU_EXOFS_DRIVE_FLAGS) $(QEMU_NET_FLAGS) $(QEMU_AUDIO_FLAGS) $(QEMU_USB_FLAGS) -cdrom $(ISO_OUTPUT)

## 4c. Launch QEMU without graphical window (headless server, multiplexed on stdio)
qemu-nographic: iso $(QEMU_EXOFS_DISK) $(QEMU_USB_DISK)
	@echo "$(CYAN)Launching headless QEMU (text output multiplexed on stdio)$(NC)"
	$(QEMU) $(QEMU_NOGRAPHIC_FLAGS) $(QEMU_EXOFS_DRIVE_FLAGS) $(QEMU_NET_FLAGS) $(QEMU_AUDIO_FLAGS) $(QEMU_USB_FLAGS) -cdrom $(ISO_OUTPUT)

qemu-nographic-virtio-net: qemu-nographic

## 4d. Launch "zero-surprise" headless QEMU (dedicated log files)
qemu-headless-safe: iso $(QEMU_EXOFS_DISK) $(QEMU_USB_DISK)
	@echo "$(CYAN)Launching safe headless QEMU (file logs, no shared stdio)$(NC)"
	@echo "$(YELLOW)Serial  : $(QEMU_SAFE_SERIAL_LOG)$(NC)"
	@echo "$(YELLOW)INT log : $(QEMU_SAFE_INT_LOG)$(NC)"
	@echo "$(YELLOW)E9 log  : $(QEMU_SAFE_E9_LOG)$(NC)"
	$(QEMU) $(QEMU_HEADLESS_SAFE_FLAGS) $(QEMU_EXOFS_DRIVE_FLAGS) $(QEMU_NET_FLAGS) $(QEMU_AUDIO_FLAGS) $(QEMU_USB_FLAGS) -cdrom $(ISO_OUTPUT) -display none

qemu-headless-safe-virtio-net: qemu-headless-safe

## 4e. Run the ExoPhoenix resurrection test in headless QEMU
qemu-phoenix-resurrection: iso-phoenix-resurrection $(QEMU_EXOFS_DISK)
	@echo "$(CYAN)Launching QEMU ExoPhoenix resurrection test$(NC)"
	@echo "$(YELLOW)Serial  : $(QEMU_SAFE_SERIAL_LOG)$(NC)"
	@echo "$(YELLOW)INT log : $(QEMU_SAFE_INT_LOG)$(NC)"
	@echo "$(YELLOW)E9 log  : $(QEMU_SAFE_E9_LOG)$(NC)"
	$(QEMU) $(QEMU_HEADLESS_SAFE_FLAGS) $(QEMU_EXOFS_DRIVE_FLAGS) $(QEMU_NET_FLAGS) -cdrom exo-os-phoenix.iso -display none

## 4f. Run the ExoPhoenix resurrection test in release headless mode
qemu-release-phoenix-resurrection: iso-release-phoenix-resurrection $(QEMU_EXOFS_DISK)
	@echo "$(CYAN)Launching QEMU ExoPhoenix resurrection test (release)$(NC)"
	@echo "$(YELLOW)Serial  : $(QEMU_SAFE_SERIAL_LOG)$(NC)"
	@echo "$(YELLOW)INT log : $(QEMU_SAFE_INT_LOG)$(NC)"
	@echo "$(YELLOW)E9 log  : $(QEMU_SAFE_E9_LOG)$(NC)"
	$(QEMU) $(QEMU_HEADLESS_SAFE_FLAGS) $(QEMU_EXOFS_DRIVE_FLAGS) $(QEMU_NET_FLAGS) -cdrom exo-os-phoenix-release.iso -display none

run: qemu

# ── Tests & Quality ───────────────────────────────────────────────────────────
## Lint check (clippy)
check:
	@echo "$(BLUE)Running clippy check...$(NC)"
	@cd $(KERNEL_DIR) && EXOPHOENIX_BUILD_ROLE=A $(CARGO) clippy --locked --target $(BAREMETAL_TARGET) $(CARGO_BAREMETAL_FLAGS)
	@echo "$(GREEN)[OK]$(NC)"

## Format code
fmt:
	@echo "$(BLUE)Formatting...$(NC)"
	@cd $(KERNEL_DIR) && $(CARGO) fmt
	@echo "$(GREEN)[OK]$(NC)"

## Unit tests (host, not bare-metal)
test:
	@echo "$(BLUE)Checking invariants (audit_constants, service_order, phoenix_strata)...$(NC)"
	@python3 tools/audit_constants.py --fail-on-warn
	@python3 tools/check_service_order.py
	@python3 tools/check_phoenix_strata.py
	@echo "$(BLUE)Running unit tests...$(NC)"
	@cd $(KERNEL_DIR) && EXOPHOENIX_BUILD_ROLE=A $(CARGO) test --locked --lib $(CARGO_TEST_FLAGS) $(HOST_TEST_OVERRIDES)

## Targeted ExoFS tests (fixes duplicate-core via panic-abort-tests)
test-exofs:
	@echo "$(BLUE)Running ExoFS tests (filter fs::exofs::)...$(NC)"
	@cd $(KERNEL_DIR) && EXOPHOENIX_BUILD_ROLE=A $(CARGO) test --locked --lib $(CARGO_TEST_FLAGS) $(HOST_TEST_OVERRIDES) fs::exofs::

test-drivers:
	@echo "$(BLUE)Running shell/QEMU driver tests...$(NC)"
	@$(CARGO) test --locked --manifest-path drivers/input/ps2/Cargo.toml
	@$(CARGO) test --locked --manifest-path drivers/tty/Cargo.toml
	@$(CARGO) test --locked --manifest-path drivers/storage/virtio_blk/Cargo.toml

test-loader:
	@echo "$(BLUE)Running ELF loader tests...$(NC)"
	@$(CARGO) test --locked --manifest-path loader/Cargo.toml

test-userspace:
	@echo "$(BLUE)Running userspace shell/coreutils tests...$(NC)"
	@cd userspace && $(CARGO) test --locked --workspace

qemu-shell-smoke: iso $(QEMU_EXOFS_DISK)
	@echo "$(CYAN)QEMU shell smoke test with persistent virtio disk$(NC)"
	@bash scripts/qemu/shell_smoke_qmp.sh "$(QEMU_EXOFS_DISK)"

qemu-compliance:
	@echo "$(CYAN)Automated QEMU compliance matrix (T0 -> T6, compat profile + qemu-compliance-exit)$(NC)"
	@$(MAKE) --no-print-directory iso EXO_PROFILE=compat COMPLIANCE_PROBE=1 P3_PROBE=1 KERNEL_EXTRA_FEATURES=qemu-compliance-exit
	@python3 scripts/qemu/run_compliance_matrix.py "$(QEMU_EXOFS_DISK)"

qemu-security-audit:
	@echo "$(CYAN)Automated adversarial security audit (S0 pure hygiene -> S1..S6 + VAR-01..VAR-18 live QEMU)$(NC)"
	@$(MAKE) --no-print-directory release rootfs-image EXO_PROFILE=pure COMPLIANCE_PROBE= P3_PROBE= KERNEL_EXTRA_FEATURES=
	@mkdir -p target/exophoenix && cp $(KERNEL_BIN_REL) target/exophoenix/pure-release-kernel.elf
	@python3 scripts/qemu/run_security_audit.py --s0-only --pure-kernel target/exophoenix/pure-release-kernel.elf
	@$(MAKE) --no-print-directory iso EXO_PROFILE=compat COMPLIANCE_PROBE=1 P3_PROBE=1 KERNEL_EXTRA_FEATURES=qemu-compliance-exit
	@python3 scripts/qemu/run_security_audit.py --skip-s0 --disk "$(QEMU_EXOFS_DISK)" --iso "$(ISO_OUTPUT)"

qemu-phoenix-bench:
	@echo "$(CYAN)ExoPhoenix 3-Strata O(1) & SLA <= 1s benchmark (Case A vs Case B)$(NC)"
	@$(MAKE) --no-print-directory iso-release EXO_PROFILE=compat COMPLIANCE_PROBE=1 P3_PROBE=1 KERNEL_EXTRA_FEATURES=qemu-compliance-exit
	@python3 scripts/qemu/run_phoenix_bench.py --release --disk "$(QEMU_EXOFS_DISK)" --iso "$(ISO_OUTPUT)"

iso-phoenix-fault-test:
	@echo "$(CYAN)Building ExoPhoenix qualification ISO (--release + phoenix-fault-injection + qemu-compliance-exit)$(NC)"
	@mkdir -p target/qemu
	@$(MAKE) --no-print-directory iso-release EXO_PROFILE=compat COMPLIANCE_PROBE=1 P3_PROBE=1 KERNEL_EXTRA_FEATURES="qemu-compliance-exit phoenix-fault-injection" ISO_OUTPUT=target/qemu/exo-os-fault-test.iso

qemu-phoenix-faults: iso-phoenix-fault-test
	@echo "$(CYAN)ExoPhoenix Qualification Sprint A: F0 (pure hygiene) + F1 (panic, ExoNmi IST deadlock, .text self-healing)$(NC)"
	@python3 scripts/qemu/run_phoenix_qualification.py --suite faults --accel auto --smp 4 --disk "$(QEMU_EXOFS_DISK)" --iso target/qemu/exo-os-fault-test.iso

qemu-phoenix-smp-cold: iso-phoenix-fault-test
	@echo "$(CYAN)ExoPhoenix Qualification Sprint B: F2 (SMP -smp 4 + CORR-33) + F3 (Cold Respawn R0->R1->R2 + TCP/Wayland)$(NC)"
	@python3 scripts/qemu/run_phoenix_qualification.py --suite smp-cold --accel auto --smp 4 --disk "$(QEMU_EXOFS_DISK)" --iso target/qemu/exo-os-fault-test.iso

qemu-phoenix-gi05: iso-phoenix-fault-test
	@echo "$(CYAN)ExoPhoenix Qualification Sprint C: F4..F9 (FPU/SSE, mid-Epoch ExoFS, Crypto T20-001, DMA/IOMMU, Watchdog 10s, ExoVeil/P0/50 cycles)$(NC)"
	@python3 scripts/qemu/run_phoenix_qualification.py --suite gi05 --accel auto --smp 4 --disk "$(QEMU_EXOFS_DISK)" --iso target/qemu/exo-os-fault-test.iso

qemu-phoenix-kvm: iso-phoenix-fault-test
	@echo "$(CYAN)ExoPhoenix Tier 2 Qualification: F0..F9 under QEMU KVM + Intel VT-d (-smp 4, --release)$(NC)"
	@python3 scripts/qemu/run_phoenix_qualification.py --suite all --accel kvm --smp 4 --disk "$(QEMU_EXOFS_DISK)" --iso target/qemu/exo-os-fault-test.iso --log-out target/qemu/phoenix-kvm-vtd.log

# ── Cleanup ───────────────────────────────────────────────────────────────────
clean:
	@echo "$(YELLOW)Cleaning...$(NC)"
	@cd $(KERNEL_DIR) && $(CARGO) clean
	@rm -rf $(ISO_WORKDIR) $(ISO_OUTPUT) /tmp/qemu-exoos.log $(QEMU_SAFE_SERIAL_LOG) $(QEMU_SAFE_INT_LOG) $(QEMU_SAFE_E9_LOG)
	@echo "$(GREEN)[OK]$(NC)"

# ── Info ──────────────────────────────────────────────────────────────────────
info:
	@echo "$(CYAN)"
	@echo "  ___                 ___  ____  "
	@echo " |  _| _  _____     / _ \\/ ___| "
	@echo " | |_ \\ \\/ / _ \\___| | | \\___ \\"
	@echo " |  _| >  < (_) |___| |_| |___) |"
	@echo " |___//_/\\_\\___/     \\___/|____/ "
	@echo "$(NC)"
	@echo "$(BLUE)Exo-OS — Build Information$(NC)"
	@echo "  Kernel dir : $(KERNEL_DIR)"
	@echo "  Target     : x86_64-unknown-none"
	@echo "  ISO        : $(ISO_OUTPUT)"
	@echo ""
	@echo "$(BLUE)Debug kernel size:$(NC)"
	@ls -lh $(KERNEL_BIN_DBG) 2>/dev/null || echo "  (not built yet)"
	@echo "$(BLUE)Release kernel size:$(NC)"
	@ls -lh $(KERNEL_BIN_REL) 2>/dev/null || echo "  (not built yet)"
	@echo ""
	@echo "$(BLUE)GRUB : $(shell grub-mkrescue --version 2>/dev/null || echo not installed)$(NC)"
	@echo "$(BLUE)QEMU : $(shell qemu-system-x86_64 --version 2>/dev/null | head -1 || echo not installed)$(NC)"

# The builds never use the network. After a fresh clone, this downloads what each `Cargo.lock` names, and
# what the standard library needs: it is built from its sources.
.PHONY: fetch
fetch:
	@for manifest in $(patsubst %.lock,%.toml,$(shell git ls-files '*Cargo.lock')) \
		$(shell rustc --print sysroot)/lib/rustlib/src/rust/library/Cargo.toml; do \
		$(CARGO) fetch --locked --manifest-path $$manifest || exit 1; \
	done

help:
	@echo "$(CYAN)Exo-OS — Makefile Targets$(NC)"
	@echo ""
	@echo "$(GREEN)  make fetch$(NC)         Download the dependencies (once, after a fresh clone)"
	@echo "$(GREEN)  make build$(NC)         Build the kernel (debug)"
	@echo "$(GREEN)  make release$(NC)       Build the kernel (optimized release)"
	@echo "$(GREEN)  make iso$(NC)           Build exo-os.iso (debug)"
	@echo "$(GREEN)  make iso-release$(NC)   Build exo-os.iso (release)"
	@echo "$(GREEN)  make qemu$(NC)          Launch Exo-OS with persistent ExoFS + VirtIO-net + e1000"
	@echo "$(GREEN)  make qemu-e1000$(NC)    Compatibility alias to make qemu"
	@echo "$(GREEN)  make qemu-virtio-net$(NC) Compatibility alias to make qemu"
	@echo "$(GREEN)  make qemu-release$(NC)  Launch Exo-OS in QEMU (release)"
	@echo "$(GREEN)  make qemu-nographic$(NC)Launch without graphical window"
	@echo "$(GREEN)  make qemu-headless-safe$(NC) Launch headless with dedicated logs"
	@echo "$(GREEN)  make clean$(NC)         Clean build artifacts"
	@echo "$(GREEN)  make check$(NC)         Run clippy check"
	@echo "$(GREEN)  make test$(NC)          Run kernel unit tests (panic-abort-tests)"
	@echo "$(GREEN)  make test-exofs$(NC)    Run filtered ExoFS tests"
	@echo "$(GREEN)  make sbom$(NC)          Generate CycloneDX 1.5 SBOM + SHA256SUMS"
	@echo "$(GREEN)  make info$(NC)          Show build information"
	@echo ""
	@echo "$(GREEN)Testing:$(NC)"
	@echo "  make bootimage  - Create a bootable image"
	@echo "  make qemu       - Launch with persistent ExoFS disk + canonical network"
	@echo "  make test-ps    - Test with PowerShell script"
	@echo ""
	@echo "$(GREEN)Code Quality:$(NC)"
	@echo "  make check      - Run checks (clippy + format)"
	@echo "  make fmt        - Format code"
	@echo "  make warnings   - Show warnings"
	@echo ""
	@echo "$(GREEN)Utilities:$(NC)"
	@echo "  make info       - Show build info"
	@echo "  make help       - Show this help"
	@echo ""
	@echo "$(YELLOW)Note:$(NC) Some commands require:"
	@echo "  - bootimage: $(YELLOW)cargo install bootimage$(NC)"
	@echo "  - QEMU: $(YELLOW)https://qemu.org$(NC)"
