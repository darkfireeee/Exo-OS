# Base check of `8aeb191c` with uncommitted changes

2026-12-23 20:10 — 57 of 57 checks pass, 2371 host tests.


Lancé sur `2e3604cc`. Depuis, seuls les contrôles des agents et le banc réseau (carte `e1000`) ont changé ; ce banc a été rejoué.
| Group | Check | Result | Seconds | Detail |
|---|---|---|---|---|
| audits | check_abi_sync | PASS | 0 |  |
| audits | check_arch_asm_border | PASS | 1 |  |
| audits | check_crate_dag | PASS | 0 |  |
| audits | check_docs_facts | PASS | 0 |  |
| audits | check_ipc_policy_mirror | PASS | 0 |  |
| audits | check_module_hygiene | PASS | 0 |  |
| audits | check_phoenix_strata | PASS | 0 |  |
| audits | check_service_order | PASS | 0 |  |
| audits | audit_constants | PASS | 1 |  |
| host | kernel | PASS | 130 | 1882 passed, 0 failed, 3 ignored |
| host | ring1-unit | PASS | 26 | 77 passed, 0 failed |
| host | syscall-abi | PASS | 1 | 5 passed, 0 failed |
| host | exo-shield | PASS | 3 | 115 passed, 0 failed |
| host | network-server | PASS | 1 | 14 passed, 0 failed |
| host | net-policy-server | PASS | 36 | 3 passed, 0 failed |
| host | compositor | PASS | 9 | 10 passed, 0 failed, 1 ignored |
| host | nvme | PASS | 1 | 29 passed, 0 failed |
| host | ahci | PASS | 1 | 18 passed, 0 failed |
| host | virtio-blk | PASS | 8 | 6 passed, 0 failed |
| host | ps2 | PASS | 0 | 8 passed, 0 failed |
| host | tty | PASS | 0 | 7 passed, 0 failed |
| host | vga | PASS | 0 | 2 passed, 0 failed |
| host | mkroot | PASS | 1 | 3 passed, 0 failed |
| host | kernel-signer | PASS | 3 | 2 passed, 0 failed |
| host | loader | PASS | 4 | 22 passed, 0 failed |
| host | libs | PASS | 87 | 167 passed, 0 failed, 3 ignored |
| host | coreutils | PASS | 1 | 1 passed, 0 failed |
| images | image-pure | PASS | 264 |  |
| images | image-compat | PASS | 256 |  |
| images | image-fault | PASS | 254 |  |
| qemu | compliance | PASS | 23 |  |
| qemu | pure-hygiene | PASS | 2 |  |
| qemu | security-audit | PASS | 19 |  |
| qemu | verified-boot | PASS | 102 |  |
| qemu | storage | PASS | 157 |  |
| qemu | network | PASS | 279 |  |
| qemu | phoenix-faults | PASS | 23 |  |
| qemu | phoenix-smp-cold | PASS | 24 |  |
| qemu | phoenix-gi05 | PASS | 39 |  |
| qemu | phoenix-switch-4cpu | PASS | 30 | VERDICT: SURVIVED |
| qemu | phoenix-ud2-1cpu | PASS | 27 | VERDICT: SURVIVED |
| qemu | phoenix-ud2-4cpu | PASS | 27 | VERDICT: SURVIVED |
| qemu | phoenix-pf-4cpu | PASS | 26 | VERDICT: SURVIVED |
| qemu | phoenix-panic-4cpu | PASS | 27 | VERDICT: SURVIVED |
| qemu | phoenix-server-4cpu | PASS | 32 | VERDICT: SURVIVED |
| qemu | phoenix-text-4cpu | PASS | 37 | VERDICT: SURVIVED |
| qemu | phoenix-uptr-4cpu | PASS | 95 | VERDICT: SURVIVED |
| qemu | phoenix-counters-4cpu | PASS | 76 | VERDICT: SURVIVED |
| qemu | phoenix-heal-4cpu | PASS | 37 | VERDICT: SURVIVED |
| qemu | phoenix-heal-cold-4cpu | PASS | 28 | VERDICT: SURVIVED |
| qemu | phoenix-deadlock-2cpu | PASS | 39 | VERDICT: SURVIVED |
| qemu | phoenix-loop-1cpu | PASS | 39 | VERDICT: SURVIVED |
| qemu | phoenix-deadlock-lock-4cpu | PASS | 90 | EXPECTED HALT: explicit reason given |
| qemu | phoenix-loop-lock-4cpu | PASS | 90 | EXPECTED HALT: explicit reason given |
| qemu | phoenix-lock-4cpu | PASS | 88 | EXPECTED HALT: explicit reason given |
| qemu | phoenix-irq-4cpu | PASS | 83 | EXPECTED HALT: explicit reason given |
| qemu | phoenix-mirror-4cpu | PASS | 87 | EXPECTED HALT: explicit reason given |
