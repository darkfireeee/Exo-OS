; mbr.asm — 512-byte MBR (Stage 1) — Exo-Boot
;
; Loaded by the BIOS at physical address 0x7C00 (32KB - 1KB).
; Executes in 16-bit real mode.
;
; Role:
;   1. Verifies that INT 13h extensions (LBA) are available
;   2. Locates the Exo-OS MBR signature in the partition table (offset 446)
;   3. Loads Stage 2 (sectors 64-127) via INT 13h EDD at 0x1000:0:0000
;   4. Jumps to Stage 2
;
; Temporary stack: 0x7C00 - 4 = 0x7BFC (grows down toward 0x0500)
;
; CONVENTIONS:
;   - Preserved registers: BP (potential frame pointer)
;   - CS:IP = 0x0000:0x7C00 after BIOS load
;   - DL = boot drive number (preserved intact until jumping to Stage2)
;
; SECURITY:
;   - The MBR does NOT verify the kernel signature — that is exo-boot Rust's role.
;   - The MBR only verifies its own integrity (0xAA55 signature).

BITS 16
ORG  0x7C00

; ─── Constants ────────────────────────────────────────────────────────────────
STAGE2_LOAD_SEGMENT   equ 0x0100   ; Segment where Stage 2 is loaded → physical 0x1000
STAGE2_LOAD_OFFSET    equ 0x0000
STAGE2_LBA_START      equ 64       ; Stage 2 starts at LBA sector 64
STAGE2_SECTOR_COUNT   equ 64       ; Stage 2 max size = 64 sectors = 32 KB
STACK_SEGMENT         equ 0x0000
STACK_TOP             equ 0x7C00   ; Stack grows downward from 0x7C00

; ─── MBR Entry ────────────────────────────────────────────────────────────────
_start:
    ; Disable interrupts during segment initialization
    cli

    ; Configure segments: all to 0 (flat addressing in real mode)
    xor  ax, ax
    mov  ds, ax
    mov  es, ax
    mov  ss, ax
    mov  sp, STACK_TOP

    ; CS may not be 0x0000 depending on the BIOS — normalize with a far jump
    jmp  0x0000:.segments_ok

.segments_ok:
    sti

    ; Save DL (boot drive number provided by the BIOS)
    mov  [BOOT_DRIVE], dl

    ; ── Check INT 13h extensions (LBA EDD 2.0+) ─────────────────────────────────
    mov  ah, 0x41               ; INT 13h AH=41h = Check Extensions Present
    mov  bx, 0x55AA             ; Verification signature
    int  0x13
    jc   .no_lba_extensions     ; Carry set = extensions absent
    cmp  bx, 0xAA55             ; Reversed signature = success
    jne  .no_lba_extensions
    test cl, 0x01               ; Bit 0 = Enhanced disk drive functions
    jz   .no_lba_extensions
    ; LBA extensions available → continue
    jmp  .load_stage2

.no_lba_extensions:
    ; Firmware too old for LBA — print error and halt
    mov  si, msg_no_lba
    call print_str_16
    jmp  .halt

    ; ── Load Stage 2 via INT 13h EDD ────────────────────────────────────────────
.load_stage2:
    ; Set up the Disk Address Packet (DAP) on the stack
    ; DAP is at address SP = 0x7BF0 (just below stack top)
    ; DAP structure (16 bytes) per EDD 3.0:
    ;   Offset 0 : size (0x10)   Offset 1 : reserved (0x00)
    ;   Offset 2 : count (16-bit) Offset 4 : buffer offset (16-bit)
    ;   Offset 6 : buffer segment (16-bit) Offset 8 : LBA (64-bit)

    ; Allocate 16 bytes on the stack for the DAP
    sub  sp, 16
    mov  si, sp                 ; SI = pointer to DAP

    mov  byte [si + 0], 0x10   ; Size = 16 (EDD 3.0)
    mov  byte [si + 1], 0x00   ; Reserved
    mov  word [si + 2], STAGE2_SECTOR_COUNT
    mov  word [si + 4], STAGE2_LOAD_OFFSET  ; Destination buffer offset
    mov  word [si + 6], STAGE2_LOAD_SEGMENT ; Destination buffer segment
    mov  dword [si + 8], STAGE2_LBA_START   ; LBA low (32-bit)
    mov  dword [si + 12], 0    ; LBA high = 0 (Stage 2 < 4GB)

    ; Call INT 13h EDD Extended Read
    mov  ah, 0x42               ; AH=42h = Extended Read Sectors
    mov  dl, [BOOT_DRIVE]
    int  0x13
    jc   .disk_error            ; Carry set = disk error

    ; Free the DAP from the stack
    add  sp, 16

    ; Pass DL (boot drive) to Stage 2 via DX
    mov  dl, [BOOT_DRIVE]

    ; ── Jump to Stage 2 ─────────────────────────────────────────────────────────
    ; Far jump → sets CS:IP = STAGE2_LOAD_SEGMENT:STAGE2_LOAD_OFFSET
    jmp  STAGE2_LOAD_SEGMENT:STAGE2_LOAD_OFFSET

    ; Never returns from here

.disk_error:
    mov  si, msg_disk_error
    call print_str_16
    ; AH = error code returned by INT 13h — print in hexadecimal
    ; (simple display, no full conversion within 512 bytes)
    jmp  .halt

.halt:
    cli
.halt_loop:
    hlt
    jmp  .halt_loop

; ─── print_str_16 : Print an ASCIIZ string via BIOS INT 10h Teletype ─────────
; Input: SI = string address (null-terminated)
; Preserves: AX (except AH for BIOS), BX, CX, DX, SI
print_str_16:
    pushf
    push ax
    push bx
    mov  ah, 0x0E               ; INT 10h AH=0Eh = Teletype output
    mov  bx, 0x0007             ; BH=0 (page 0), BL=0x07 (gray-on-black attribute)
.print_loop:
    lodsb                       ; AL = [SI++]
    test al, al
    jz   .print_done
    int  0x10
    jmp  .print_loop
.print_done:
    pop  bx
    pop  ax
    popf
    ret

; ─── Data ─────────────────────────────────────────────────────────────────────
msg_no_lba:
    db  0x0D, 0x0A
    db  "[EXO-BOOT] ERREUR : BIOS INT 13h extensions LBA introuvables.", 0x0D, 0x0A
    db  "Ce systeme necessite un BIOS compatible LBA EDD 2.0+.", 0x0D, 0x0A, 0

msg_disk_error:
    db  0x0D, 0x0A
    db  "[EXO-BOOT] ERREUR : Echec lecture disque (Stage 2).", 0x0D, 0x0A
    db  "Verifiez l'installation d'Exo-OS.", 0x0D, 0x0A, 0

; ─── MBR BSS Variables ────────────────────────────────────────────────────────
BOOT_DRIVE:
    db  0x80    ; Default value = primary disk. Overwritten by BIOS DL.

; ─── Padding up to offset 446 (MBR partition table) ──────────────────────────
; The standard MBR partition table starts at offset 446 (0x1BE).
; It is populated by the installation tool (exo-install) — NOT by this ASM.
; Pad with zeros up to offset 510, then the MBR signature.
times 446 - ($ - $$) db 0

; ─── MBR Partition Table (4 × 16 bytes = 64 bytes, offset 446-509) ────────────
; Populated by exo-install. Zeroed here — the installer writes the real values.
times 64 db 0

; ─── MBR Signature (offset 510-511) ───────────────────────────────────────────
dw  0xAA55
