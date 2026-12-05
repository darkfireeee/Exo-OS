#!/usr/bin/env python3
"""
verify_p1_exocage.py — Verification of PATCH-P1-DEBUG
Verifies that debug_assert! checks on TCB bounds have been promoted to assert!
"""
import sys, os, re

REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), '..', '..', '..'))
PATCH_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), '..'))

def load(path):
    for root in [PATCH_ROOT, REPO_ROOT]:
        p = os.path.join(root, path)
        if os.path.exists(p):
            with open(p, encoding='utf-8') as f:
                return f.read()
    raise FileNotFoundError(path)

print("=" * 60)
print("PATCH-P1-DEBUG — Vérification exocage.rs")
print("=" * 60)

src = load("kernel/src/security/exocage.rs")
ok = True

# Verify that the 4 TCB-bounds debug_assert! checks were promoted
checks = [
    # No debug_assert on TCB bounds may remain
    ("debug_assert!(offset + 8 <= 88",   False,
     "debug_assert! offset+8 ≤ 88 supprimé (write u64)"),
    ("debug_assert!(offset < 88",         False,
     "debug_assert! offset < 88 supprimé (write/read u8)"),
    # Corresponding assert! checks must exist
    (r'assert!\(offset \+ 8 <= 88',       True,
     "assert! offset+8 ≤ 88 présent (release-visible)"),
    (r'assert!\(offset < 88',             True,
     "assert! offset < 88 présent (release-visible)"),
    # The patch comment
    ("PATCH-P1-DEBUG",                    True,
     "Commentaire PATCH-P1-DEBUG présent"),
    # The threat_score debug_assert must still exist (guarded by .min(100))
    ('debug_assert!(score <= 100',        True,
     "debug_assert! threat_score conservé (clamp .min(100) présent)"),
]

for pattern, expected, msg in checks:
    if expected:
        found = bool(re.search(pattern, src)) if pattern.startswith('r\'') or '\\' in pattern else (pattern in src)
    else:
        found = bool(re.search(pattern, src)) if pattern.startswith('r\'') or '\\' in pattern else (pattern in src)
    status = "✓" if found == expected else "✗"
    if found != expected:
        ok = False
    print(f"  {status} {msg}")

# Count assert! statements for TCB bounds (must be exactly 4)
count_assert = len(re.findall(r'assert!\(offset', src))
count_debug = len(re.findall(r'debug_assert!\(offset', src))
print(f"  {'✓' if count_assert == 4 else '✗'} Exactement 4 assert! offset présents (trouvé: {count_assert})")
print(f"  {'✓' if count_debug == 0 else '✗'} Zéro debug_assert! offset restant (trouvé: {count_debug})")
if count_assert != 4 or count_debug != 0:
    ok = False

print()
print("RÉSULTAT:", "PASS ✓" if ok else "FAIL ✗")
sys.exit(0 if ok else 1)
