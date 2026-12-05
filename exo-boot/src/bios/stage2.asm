; stage2.asm — Stage 2 — Enables A20, switches to protected mode then long mode.
;
; Loaded by mbr.asm at 0x1000:0x0000 (physical address 0x10000 = 64 KB).
; Maximum size: 64 sectors × 512 = 32 KB.
;
; Execution path:
;   [16-bit Real Mode @ 0x10000]
;     → Enable A20 line
;     → Detect RAM via INT 15h E820
;     → Load kernel.elf into memory via INT 13h EDD
;     → Set up GDT + minimal IDT
;     → Switch to 32-bit protected mode
;     [32-bit Protected Mode]
;       → Enable PAE (Physical Address Extension)
;       → Set up initial page tables (identity 0–8 MB)
;       → Enable Long Mode via EFER MSR
;       → Switch to 64-bit long mode
;     [64-bit Long Mode]
;       → Initialize 64-bit segment registers
;       → Zero out exo-boot Rust BSS
;       → Call exoboot_main_bios(e820_buffer_addr, e820_count)
;
; CONTRACT WITH exoboot_main_bios() (see main.rs):
;   - Argument 1 (RDI): physical address of E820 buffer (E820Entry[] format)
;   - Argument 2 (RSI): number of E820 entries
;   - CPU in 64-bit long mode
;   - A20 enabled
;   - GDT loaded (code=0x08, data=0x10)
;   - Interrupts disabled (CLI)
;   - RSP points to __stack_top (bios.ld)
;
; KERNEL SHADOW BUFFER ADDRESSES (contract with disk.rs):
;   0x0200_0000 (2 MB): start of shadow buffer for kernel sectors

BITS 16
ORG  0x0000           ; Loaded at 0x1000:0x0000

; ─── Constants ────────────────────────────────────────────────────────────────

; Key physical addresses
E820_BUFFER_PHYS        equ 0x00050000  ; E820 buffer (320 KB, outside critical zone)
E820_MAX_ENTRIES        equ 128         ; Maximum supported E820 entries
KERNEL_SHADOW_BASE      equ 0x00200000  ; Kernel shadow buffer (2 MB physical)
KERNEL_SHADOW_LBA_START equ 2048        ; Kernel partition starting LBA
KERNEL_SECTOR_COUNT     equ 131072      ; 64 MB max in sectors (131072 × 512)

; Partition table scratch (protective MBR + GPT header + entry table).
; Loaded at LBA 0..33 for parsing by exoboot_main_bios (exo-partition, no_std,
; WITHOUT allocator). Region 384 KB, free (between E820 @0x50000 and page tables @0x70000).
; MUST match GPT_SCRATCH_BASE / GPT_SCRATCH_SECTORS in bios/disk.rs.
GPT_SCRATCH_BASE        equ 0x00060000  ; MBR+GPT scratch (384 KB physical)
GPT_SCRATCH_SECTORS     equ 34          ; MBR(1) + GPT header(1) + table(32)

; GDT Segments (32-bit protected mode)
GDT_CODE32_SEL  equ 0x08
GDT_DATA32_SEL  equ 0x10

; GDT Segments (64-bit long mode)
GDT_CODE64_SEL  equ 0x18
GDT_DATA64_SEL  equ 0x20

; ─── Stage 2 Entry (16-bit) ──────────────────────────────────────────────────
stage2_entry:
    cli
    xor  ax, ax
    mov  ds, ax
    mov  es, ax
    mov  ss, ax
    mov  sp, 0x7C00             ; Temporary stack in real mode

    ; Save the drive number
    mov  [boot_drive], dl

    ; ── Step 1: A20 Activation ──────────────────────────────────────────────────
    call enable_a20
    call test_a20
    jz   .a20_failed

    ; ── Step 2: E820 Memory Detection ───────────────────────────────────────────
    call detect_e820

    ; ── Step 3: Kernel Shadow Load ──────────────────────────────────────────────
    call load_kernel_shadow

    ; ── Step 3b: Partition Table Scratch Load (MBR + GPT) ───────────────────────
    call load_gpt_scratch

    ; ── Step 4: Switch to Protected Mode ────────────────────────────────────────
    lgdt [gdt_descriptor_32]
    mov  eax, cr0
    or   eax, 0x01              ; PE bit
    mov  cr0, eax
    jmp  GDT_CODE32_SEL:.protected_mode_entry

.a20_failed:
    mov  si, msg_a20_fail
    call print16
    jmp  .halt16

.halt16:
    cli
    hlt
    jmp  .halt16

; ─── A20 Activation ──────────────────────────────────────────────────────────
enable_a20:
    ; Method 1: BIOS INT 15h AX=2401h (Fast A20 Enable)
    mov  ax, 0x2401
    int  0x15
    jnc  .a20_ok

    ; Method 2: Keyboard Controller (Port 0x64/0x60)
    call a20_kbc
    call test_a20
    jnz  .a20_ok

    ; Method 3: Port 0x92 Fast A20 (laptops/modern chipsets)
    in   al, 0x92
    or   al, 0x02
    and  al, 0xFE               ; Do not trigger a reset (bit 0)
    out  0x92, al

.a20_ok:
    ret

a20_kbc:
    ; Wait for keyboard controller to be ready (status bit 1 = input buffer)
    call kbc_wait_input
    mov  al, 0xAD               ; Disable keyboard
    out  0x64, al
    call kbc_wait_input
    mov  al, 0xD0               ; Read output port
    out  0x64, al
    call kbc_wait_output
    in   al, 0x60
    push ax
    call kbc_wait_input
    mov  al, 0xD1               ; Write output port
    out  0x64, al
    call kbc_wait_input
    pop  ax
    or   al, 0x02               ; Enable A20
    out  0x60, al
    call kbc_wait_input
    mov  al, 0xAE               ; Re-enable keyboard
    out  0x64, al
    ret

kbc_wait_input:
    in   al, 0x64
    test al, 0x02
    jnz  kbc_wait_input
    ret

kbc_wait_output:
    in   al, 0x64
    test al, 0x01
    jz   kbc_wait_output
    ret

test_a20:
    ; A20 test: writes to 0x112345, reads at 0x012345 (addresses differing by the A20 bit)
    ; If A20 inactive → bit 20 masking → same physical addresses
    push es
    push di
    push si
    mov  ax, 0xFFFF
    mov  es, ax
    mov  di, 0x0010             ; ES:DI = 0xFFFF:0x0010 = physical 0x100000
    mov  ax, 0x0000
    mov  ds, ax
    mov  si, 0x0500             ; DS:SI = 0:0x0500 = physical 0x000500
    mov  al, [ds:si]
    push ax
    mov  al, [es:di]
    push ax
    mov  byte [ds:si], 0x00
    mov  byte [es:di], 0xFF
    mov  al, [ds:si]
    cmp  al, 0xFF               ; If A20 inactive, we would read 0xFF here too
    pop  ax
    mov  [es:di], al
    pop  ax
    mov  [ds:si], al
    pop  si
    pop  di
    pop  es
    ; ZF=0 if A20 active (the two addresses are distinct)
    ; ZF=1 if A20 inactive (the two addresses alias)
    ret

; ─── E820 Memory Detection ───────────────────────────────────────────────────
detect_e820:
    ; INT 15h AX=E820h — fills E820_BUFFER_PHYS with memory map entries
    ; E820Entry format: Base(8) + Length(8) + Type(4) + ACPI3(4) = 24 bytes
    xor  ebx, ebx               ; Continuation = 0 (first entry)
    mov  edi, E820_BUFFER_PHYS  ; Destination buffer
    xor  bp, bp                 ; Entry counter

.e820_loop:
    mov  eax, 0xE820
    mov  edx, 0x534D4150        ; 'SMAP' signature
    mov  ecx, 24                ; Entry buffer size (24 bytes includes ACPI3)
    int  0x15
    jc   .e820_done             ; Carry = end or error
    cmp  eax, 0x534D4150        ; Verify returned SMAP signature
    jne  .e820_done

    ; An entry with Length=0 is invalid — ignore it
    mov  eax, [edi + 8]
    or   eax, [edi + 12]
    jz   .e820_next

    inc  bp
    add  edi, 24                ; Advance to next buffer slot

    cmp  bp, E820_MAX_ENTRIES   ; Check buffer overflow
    jge  .e820_done

.e820_next:
    test ebx, ebx               ; EBX=0 = last entry
    jnz  .e820_loop

.e820_done:
    mov  [e820_count], bp       ; Save entry count
    ret

; ─── Kernel Shadow Load via INT 13h EDD ──────────────────────────────────────
load_kernel_shadow:
    ; Loads kernel sectors into memory at KERNEL_SHADOW_BASE.
    ; This region will be read by Rust (disk.rs) in long mode.
    ; Load in batches of 63 sectors (safe limit for some firmware).
    mov  cx, KERNEL_SECTOR_COUNT / 63   ; Number of full batches
    mov  edx, KERNEL_SHADOW_LBA_START
    mov  edi, KERNEL_SHADOW_BASE

.shadow_loop:
    push cx
    push edx
    push edi

    ; Build the DAP on the stack
    sub  sp, 16
    mov  si, sp
    mov  byte  [si + 0], 0x10
    mov  byte  [si + 1], 0x00
    mov  word  [si + 2], 63             ; 63 sectors per batch
    mov  word  [si + 4], di             ; Destination offset (segment:offset)
    mov  ax, edi
    shr  ax, 4
    mov  word  [si + 6], ax             ; Segment = address >> 4
    mov  dword [si + 8], edx            ; LBA low
    mov  dword [si + 12], 0             ; LBA high
    mov  ah, 0x42
    mov  dl, [boot_drive]
    int  0x13
    add  sp, 16

    pop  edi
    pop  edx
    pop  cx

    add  edx, 63
    add  edi, 63 * 512
    loop .shadow_loop
    ret

; ─── GPT/MBR Scratch Load (LBA 0..33) via INT 13h EDD ────────────────────────
; Loads the partition table (protective MBR + GPT header + 32 entry sectors)
; into GPT_SCRATCH_BASE. Read later by exoboot_main_bios via exo-partition
; no-alloc primitives (same structures as kernel + UEFI).
; 34 sectors (< 127) → a single EDD read suffices.
load_gpt_scratch:
    sub  sp, 16
    mov  si, sp
    mov  byte  [si + 0], 0x10                        ; DAP size (EDD 3.0)
    mov  byte  [si + 1], 0x00                         ; reserved
    mov  word  [si + 2], GPT_SCRATCH_SECTORS         ; sector count
    mov  word  [si + 4], (GPT_SCRATCH_BASE & 0xFFFF) ; destination offset
    mov  word  [si + 6], (GPT_SCRATCH_BASE >> 4)     ; destination segment
    mov  dword [si + 8], 0                            ; LBA low = 0 (MBR)
    mov  dword [si + 12], 0                           ; LBA high
    mov  ah, 0x42
    mov  dl, [boot_drive]
    int  0x13
    add  sp, 16
    ret

; ─── print16 : Print ASCIIZ string in real mode ─────────────────────────────
print16:
    lodsb
    test al, al
    jz   .done
    mov  ah, 0x0E
    mov  bx, 7
    int  0x10
    jmp  print16
.done:
    ret

; ─── Messages ──────────────────────────────────────────────────────────────────
msg_a20_fail:
    db  "EXO-BOOT: A20 activation failed -- halted", 0x0D, 0x0A, 0

; ─── Variables ─────────────────────────────────────────────────────────────────
boot_drive  db  0x80
e820_count  dw  0

; ─── 32-bit GDT (used for the transition) ────────────────────────────────────
ALIGN 8
gdt_table_32:
    dq  0x0000000000000000   ; Null descriptor
    dq  0x00CF9A000000FFFF   ; Code32: base=0, lim=4GB, P=1, DPL=0, S=1, Type=0xA(code rx)
    dq  0x00CF92000000FFFF   ; Data32: base=0, lim=4GB, P=1, DPL=0, S=1, Type=0x2(data rw)
    dq  0x00AF9A000000FFFF   ; Code64: L=1 (long mode), P=1, DPL=0
    dq  0x00AF92000000FFFF   ; Data64: same, for data accesses

gdt_descriptor_32:
    dw  ($ - gdt_table_32 - 1)
    dd  gdt_table_32

; ═══════ Switch to 32-bit Protected Mode ══════════════════════════════════════
BITS 32
.protected_mode_entry:
    ; Configure 32-bit segment registers
    mov  ax, GDT_DATA32_SEL
    mov  ds, ax
    mov  es, ax
    mov  fs, ax
    mov  gs, ax
    mov  ss, ax
    mov  esp, 0x7C000           ; Temporary 32-bit stack at 496 KB

    ; ── Enable PAE + prepare long mode ──────────────────────────────────────────
    ; Set up minimal page tables for switching to long mode.
    ; Identity-maps the first 8 MB (sufficient for the bootloader).
    call setup_identity_page_tables

    ; Enable PAE in CR4
    mov  eax, cr4
    or   eax, (1 << 5)          ; CR4.PAE = 1
    mov  cr4, eax

    ; Load PML4 into CR3
    mov  eax, PML4_PHYS_BASE
    mov  cr3, eax

    ; Enable Long Mode in EFER MSR (MSR 0xC0000080)
    mov  ecx, 0xC0000080
    rdmsr
    or   eax, (1 << 8)          ; EFER.LME = 1
    wrmsr

    ; Enable paging + Long Mode (cr0.PG + cr0.PE already set)
    mov  eax, cr0
    or   eax, (1 << 31)         ; CR0.PG = 1 → enables paging + effective Long Mode
    mov  cr0, eax

    ; 64-bit far jump to flush the pipeline and enter Long Mode
    jmp  GDT_CODE64_SEL:long_mode_entry

; ─── Identity Page Table Construction (0–8 MB) ───────────────────────────────
; Uses 2 MB large pages (PD entries with PS bit = 1).
; Places the tables at fixed addresses in low memory.
PML4_PHYS_BASE     equ 0x00070000   ; PML4 @ 448 KB
PDPT_PHYS_BASE     equ 0x00071000   ; PDPT @ 449 KB
PD_PHYS_BASE       equ 0x00072000   ; PD   @ 450 KB

setup_identity_page_tables:
    ; Zero out the 3 tables (3 × 4 KB)
    mov  edi, PML4_PHYS_BASE
    xor  eax, eax
    mov  ecx, 3 * 1024          ; 3 pages × 1024 DWORDs
    rep  stosd

    ; PML4[0] → PDPT (present, writable, user)
    mov  edi, PML4_PHYS_BASE
    mov  eax, PDPT_PHYS_BASE | 0x3   ; P=1, RW=1
    mov  [edi], eax

    ; PDPT[0] → PD (present, writable)
    mov  edi, PDPT_PHYS_BASE
    mov  eax, PD_PHYS_BASE | 0x3
    mov  [edi], eax

    ; PD[0..3] → 4 × 2 MB large pages (0–8 MB), identity
    ; Each PD entry: address + PS(bit7) + RW(bit1) + P(bit0)
    mov  edi, PD_PHYS_BASE
    mov  eax, 0x0000083         ; Base=0, PS=1, RW=1, P=1
    mov  ecx, 4                 ; 4 entries = 4 × 2 MB = 8 MB
.pd_loop:
    mov  [edi], eax
    add  eax, 0x200000          ; +2 MB
    add  edi, 8                 ; PD entry = 8 bytes
    loop .pd_loop
    ret

; ═══════ 64-bit Long Mode ═════════════════════════════════════════════════════
BITS 64
long_mode_entry:
    ; Configure 64-bit segments
    mov  ax, GDT_DATA64_SEL
    mov  ds, ax
    mov  es, ax
    mov  fs, ax
    mov  gs, ax
    mov  ss, ax

    ; 64-bit stack: uses __stack_top from bios.ld (defined extern)
    extern __stack_top
    mov  rsp, __stack_top

    ; ── Zero out exo-boot Rust BSS ──────────────────────────────────────────────
    extern __bss_start
    extern __bss_end
    mov  rdi, __bss_start
    xor  rax, rax
.bss_zero:
    cmp  rdi, __bss_end
    jge  .bss_done
    mov  [rdi], rax
    add  rdi, 8
    jmp  .bss_zero
.bss_done:

    ; ── Call exoboot_main_bios(e820_buffer, count) ──────────────────────────────
    ; System V AMD64 calling convention:
    ;   RDI = first argument (e820_buffer_addr)
    ;   RSI = second argument (e820_count)
    mov  rdi, E820_BUFFER_PHYS
    movzx rsi, word [e820_count]    ; ZX to convert u16 → u64

    ; Call Rust entry point
    extern exoboot_main_bios
    call exoboot_main_bios

    ; Must never return
    cli
.hang:
    hlt
    jmp  .hang
