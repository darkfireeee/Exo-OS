#!/usr/bin/env python3
"""
verify_p0_phoenix.py — Verification of PATCH-P0-PHOENIX
Verifies that ExoPhoenix recovery works in production
without depending on TEST_ARMED.
"""
import sys, os, re

REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), '..', '..', '..'))
PATCH_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), '..'))

def check_file(path, description, checks):
    """Exécute une liste de vérifications sur un fichier."""
    full_path = os.path.join(PATCH_ROOT, path)
    if not os.path.exists(full_path):
        full_path = os.path.join(REPO_ROOT, path)
    if not os.path.exists(full_path):
        print(f"  ✗ Fichier introuvable: {path}")
        return False
    with open(full_path, encoding='utf-8') as f:
        src = f.read()
    ok = True
    for pattern, expected, msg in checks:
        found = bool(re.search(pattern, src, re.MULTILINE))
        status = "✓" if found == expected else "✗"
        if found != expected:
            ok = False
        print(f"  {status} {msg}")
    return ok

print("=" * 60)
print("PATCH-P0-PHOENIX — Vérification resurrection.rs")
print("=" * 60)

path = "kernel/src/exophoenix/resurrection.rs"
checks = [
    # The new phoenix_ready logic must be present
    (r'let phoenix_ready\s*=\s*PHOENIX_STATE\.load\(Ordering::Acquire\)', True,
     "phoenix_ready vérifie PHOENIX_STATE.load()"),
    # test_triggered must replace the direct swap
    (r'let test_triggered\s*=\s*TEST_ARMED\.swap\(false,\s*Ordering::AcqRel\)', True,
     "test_triggered = TEST_ARMED.swap(false, ...)"),
    # The combined condition must use both variables
    (r'if !phoenix_ready && !test_triggered', True,
     "Condition combinée !phoenix_ready && !test_triggered"),
    # The old direct guard must no longer exist (standalone line with TEST_ARMED gate)
    (r'^\s+if !TEST_ARMED\.swap\(false,\s*Ordering::AcqRel\)\s*\{\s*\n\s+return false;\s*\n\s+\}',
     False, "Ancien guard TEST_ARMED direct supprimé"),
    # Final call to recover_kernel_a still present
    (r'recover_kernel_a\(reason,\s*frame\)', True,
     "recover_kernel_a() toujours appelé en sortie"),
    # PATCH comment present
    (r'PATCH-P0-PHOENIX', True,
     "Commentaire PATCH-P0-PHOENIX présent"),
]

ok = check_file(path, "resurrection.rs", checks)
print()
print("RÉSULTAT:", "PASS ✓" if ok else "FAIL ✗")
sys.exit(0 if ok else 1)
