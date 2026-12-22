#!/usr/bin/env python3
"""Deterministic CycloneDX 1.5 SBOM & SHA-256 manifest generator for Exo-OS.

Uses only the Python 3.11+ standard library (tomllib, hashlib, json, uuid) so it
runs identically in Linux, WSL2, and GitHub Actions with zero external installs.
"""

from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import os
import subprocess
import sys
import tomllib
import uuid
from pathlib import Path
from typing import Any

WORKSPACES: tuple[tuple[str, str], ...] = (
    ("root", "Cargo.lock"),
    ("exo-boot", "exo-boot/Cargo.lock"),
    ("libs", "libs/Cargo.lock"),
    ("wayland-rs", "libs/wayland-rs/Cargo.lock"),
    ("userspace", "userspace/Cargo.lock"),
    ("exo-compliance", "tests/exo-compliance/Cargo.lock"),
)

EXOSIG_MAGIC = b"EXOSIG01"
EXOSIG_FOOTER_LEN = 256


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def check_exosig01_footer(path: Path) -> str:
    size = path.stat().st_size
    if size < EXOSIG_FOOTER_LEN:
        return "absent"
    with path.open("rb") as fh:
        fh.seek(size - EXOSIG_FOOTER_LEN)
        footer = fh.read(EXOSIG_FOOTER_LEN)
    return "present" if footer[:8] == EXOSIG_MAGIC else "absent"


def git_info(repo_root: Path) -> tuple[str, str]:
    commit = "unknown"
    timestamp = "1970-01-01T00:00:00Z"
    try:
        commit = (
            subprocess.check_output(
                ["git", "rev-parse", "HEAD"],
                cwd=repo_root,
                stderr=subprocess.DEVNULL,
                text=True,
            )
            .strip()
        )
    except (OSError, subprocess.CalledProcessError):
        pass

    sde = os.environ.get("SOURCE_DATE_EPOCH")
    if sde and sde.isdigit():
        dt = datetime.datetime.fromtimestamp(int(sde), tz=datetime.timezone.utc)
        timestamp = dt.strftime("%Y-%m-%dT%H:%M:%SZ")
    else:
        try:
            raw = (
                subprocess.check_output(
                    ["git", "log", "-1", "--format=%cI"],
                    cwd=repo_root,
                    stderr=subprocess.DEVNULL,
                    text=True,
                )
                .strip()
            )
            dt = datetime.datetime.fromisoformat(raw).astimezone(datetime.timezone.utc)
            timestamp = dt.strftime("%Y-%m-%dT%H:%M:%SZ")
        except (OSError, subprocess.CalledProcessError, ValueError):
            pass

    return commit, timestamp


def read_root_metadata(repo_root: Path) -> tuple[str, str, str]:
    cargo_toml = tomllib.loads((repo_root / "Cargo.toml").read_text(encoding="utf-8"))
    ws_pkg = cargo_toml.get("workspace", {}).get("package", {})
    version = str(ws_pkg.get("version", "0.0.0"))
    license_id = str(ws_pkg.get("license", "GPL-3.0"))

    toolchain = "unknown"
    tc_path = repo_root / "rust-toolchain.toml"
    if tc_path.exists():
        tc_data = tomllib.loads(tc_path.read_text(encoding="utf-8"))
        toolchain = str(tc_data.get("toolchain", {}).get("channel", "unknown"))

    return version, license_id, toolchain


def parse_lock_dep_ref(dep_str: str, pkg_index: dict[str, list[str]]) -> str | None:
    parts = dep_str.split()
    if len(parts) >= 2:
        name, ver = parts[0], parts[1]
        return f"pkg:cargo/{name}@{ver}"
    if len(parts) == 1:
        candidates = pkg_index.get(parts[0], [])
        if len(candidates) == 1:
            return candidates[0]
    return None


def build_sbom(
    repo_root: Path,
    artifacts: list[Path],
) -> tuple[dict[str, Any], list[tuple[str, str]]]:
    version, license_id, toolchain = read_root_metadata(repo_root)
    commit, timestamp = git_info(repo_root)

    components_map: dict[str, dict[str, Any]] = {}
    deps_map: dict[str, set[str]] = {}
    checksum_entries: list[tuple[str, str]] = []

    missing_locks: list[str] = []
    for ws_name, rel_lock in WORKSPACES:
        lock_path = repo_root / rel_lock
        if not lock_path.exists():
            missing_locks.append(rel_lock)
            continue
        checksum_entries.append((sha256_file(lock_path), rel_lock))
        lock_data = tomllib.loads(lock_path.read_text(encoding="utf-8"))
        packages = lock_data.get("package", [])

        pkg_index: dict[str, list[str]] = {}
        for pkg in packages:
            name = str(pkg["name"])
            ver = str(pkg["version"])
            bom_ref = f"pkg:cargo/{name}@{ver}"
            pkg_index.setdefault(name, []).append(bom_ref)

        for pkg in packages:
            name = str(pkg["name"])
            ver = str(pkg["version"])
            source = pkg.get("source")
            checksum = pkg.get("checksum")
            bom_ref = f"pkg:cargo/{name}@{ver}"

            entry = components_map.get(bom_ref)
            if entry is None:
                is_first_party = source is None
                entry = {
                    "type": "library",
                    "bom-ref": bom_ref,
                    "name": name,
                    "version": ver,
                    "purl": bom_ref,
                    "scope": "required",
                    "_workspaces": set(),
                    "_origin": "first-party" if is_first_party else "external",
                    "_source": source or "workspace",
                }
                if checksum:
                    entry["hashes"] = [{"alg": "SHA-256", "content": str(checksum)}]
                if is_first_party:
                    entry["licenses"] = [{"license": {"id": license_id}}]
                components_map[bom_ref] = entry

            entry["_workspaces"].add(ws_name)
            dep_set = deps_map.setdefault(bom_ref, set())
            for dep in pkg.get("dependencies", []):
                target_ref = parse_lock_dep_ref(str(dep), pkg_index)
                if target_ref:
                    dep_set.add(target_ref)

    if missing_locks:
        raise FileNotFoundError(
            "Missing workspace Cargo.lock file(s): " + ", ".join(missing_locks)
        )

    for extra_cfg in ("rust-toolchain.toml", "deny.toml"):
        p = repo_root / extra_cfg
        if p.exists():
            checksum_entries.append((sha256_file(p), extra_cfg))

    # Finalize sorted Cargo components
    components: list[dict[str, Any]] = []
    for bom_ref in sorted(components_map):
        raw = components_map[bom_ref]
        ws_list = ",".join(sorted(raw.pop("_workspaces")))
        origin = raw.pop("_origin")
        source = raw.pop("_source")
        raw["properties"] = [
            {"name": "exo:origin", "value": origin},
            {"name": "exo:source", "value": source},
            {"name": "exo:workspaces", "value": ws_list},
        ]
        components.append(raw)

    # Optional release artifacts (kernel ELF, ISO, rootfs image)
    for art_path in sorted(artifacts, key=lambda p: p.as_posix()):
        if not art_path.exists():
            raise FileNotFoundError(f"Requested artifact not found: {art_path}")
        rel_art = (
            art_path.resolve().relative_to(repo_root.resolve()).as_posix()
            if art_path.resolve().is_relative_to(repo_root.resolve())
            else art_path.name
        )
        digest = sha256_file(art_path)
        size_bytes = art_path.stat().st_size
        checksum_entries.append((digest, rel_art))
        art_props = [
            {"name": "exo:artifact_path", "value": rel_art},
            {"name": "exo:size_bytes", "value": str(size_bytes)},
            {"name": "exo:exosig01_footer", "value": check_exosig01_footer(art_path)},
        ]
        components.append(
            {
                "type": "file",
                "bom-ref": f"artifact:{rel_art}",
                "name": art_path.name,
                "version": version,
                "hashes": [{"alg": "SHA-256", "content": digest}],
                "properties": art_props,
            }
        )

    dependencies = [
        {"ref": ref, "dependsOn": sorted(deps_map.get(ref, set()))}
        for ref in sorted(components_map)
    ]

    serial_uuid = uuid.uuid5(
        uuid.NAMESPACE_URL,
        f"https://github.com/darkfireeee/Exo-OS/sbom/{version}/{commit}",
    )

    sbom: dict[str, Any] = {
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "serialNumber": f"urn:uuid:{serial_uuid}",
        "version": 1,
        "metadata": {
            "timestamp": timestamp,
            "tools": {
                "components": [
                    {
                        "type": "application",
                        "name": "exo-os-sbom-generator",
                        "version": version,
                        "description": "Deterministic stdlib-only CycloneDX 1.5 generator (tools/generate_sbom.py)",
                    }
                ]
            },
            "component": {
                "type": "operating-system",
                "bom-ref": f"exo-os@{version}",
                "name": "Exo-OS",
                "version": version,
                "licenses": [{"license": {"id": license_id}}],
                "properties": [
                    {"name": "exo:git_commit", "value": commit},
                    {"name": "exo:rust_toolchain", "value": toolchain},
                    {"name": "exo:workspaces_indexed", "value": str(len(WORKSPACES))},
                ],
            },
        },
        "components": components,
        "dependencies": dependencies,
    }

    return sbom, checksum_entries


def validate_sbom(sbom: dict[str, Any]) -> None:
    if sbom.get("bomFormat") != "CycloneDX" or sbom.get("specVersion") != "1.5":
        raise ValueError("Invalid CycloneDX header")
    comps = sbom.get("components", [])
    if not comps:
        raise ValueError("SBOM contains zero components")
    refs = set()
    for comp in comps:
        ref = comp.get("bom-ref", "")
        if not ref or not comp.get("name") or not comp.get("version"):
            raise ValueError(f"Malformed component entry: {comp}")
        if ref in refs:
            raise ValueError(f"Duplicate bom-ref: {ref}")
        refs.add(ref)


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Generate deterministic CycloneDX 1.5 SBOM and SHA256SUMS for Exo-OS."
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        default=Path("target/sbom"),
        help="Directory to write exo-os-sbom.cdx.json and SHA256SUMS (default: target/sbom)",
    )
    parser.add_argument(
        "--artifact",
        type=Path,
        action="append",
        default=[],
        help="Optional built artifact (kernel ELF, ISO, rootfs image) to hash and include",
    )
    parser.add_argument(
        "--include-built-artifacts",
        action="store_true",
        help="Automatically include existing target release kernel / exo-os.iso if present",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Validate CycloneDX invariants and verify byte-for-byte deterministic generation",
    )
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    artifacts = list(args.artifact)
    if args.include_built_artifacts:
        for candidate in (
            repo_root / "target/x86_64-unknown-none/release/exo-os-kernel",
            repo_root / "exo-os.iso",
        ):
            if candidate.exists() and candidate not in artifacts:
                artifacts.append(candidate)

    sbom, checksums = build_sbom(repo_root, artifacts)
    validate_sbom(sbom)
    rendered = json.dumps(sbom, indent=2, sort_keys=False) + "\n"

    if args.check:
        sbom2, _ = build_sbom(repo_root, artifacts)
        rendered2 = json.dumps(sbom2, indent=2, sort_keys=False) + "\n"
        if rendered != rendered2:
            print("FAIL: non-deterministic SBOM output", file=sys.stderr)
            return 1

    out_dir = args.output_dir
    if not out_dir.is_absolute():
        out_dir = repo_root / out_dir
    out_dir.mkdir(parents=True, exist_ok=True)

    sbom_path = out_dir / "exo-os-sbom.cdx.json"
    sbom_path.write_text(rendered, encoding="utf-8")

    sbom_rel = (
        sbom_path.resolve().relative_to(repo_root.resolve()).as_posix()
        if sbom_path.resolve().is_relative_to(repo_root.resolve())
        else sbom_path.name
    )
    all_checksums = sorted(
        [(sha256_file(sbom_path), sbom_rel), *checksums],
        key=lambda item: item[1],
    )
    sums_path = out_dir / "SHA256SUMS"
    sums_path.write_text(
        "".join(f"{digest}  {rel}\n" for digest, rel in all_checksums),
        encoding="utf-8",
    )

    first_party = sum(
        1
        for c in sbom["components"]
        if any(p["name"] == "exo:origin" and p["value"] == "first-party" for p in c.get("properties", []))
    )
    external = sum(
        1
        for c in sbom["components"]
        if any(p["name"] == "exo:origin" and p["value"] == "external" for p in c.get("properties", []))
    )
    artifact_count = sum(1 for c in sbom["components"] if c.get("type") == "file")
    print(
        f"OK SBOM CycloneDX 1.5: {sbom_rel} "
        f"({first_party} first-party, {external} external, {artifact_count} artifacts, "
        f"{len(WORKSPACES)} workspaces)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
