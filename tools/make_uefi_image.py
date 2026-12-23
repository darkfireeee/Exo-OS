#!/usr/bin/env python3
"""Builds a disk image that boots Exo-OS through exo-boot (GPT: EFI partition + ExoFS root).

    python3 tools/make_uefi_image.py --efi exo-boot.efi --kernel exo-os-kernel \\
        --rootfs exofs-root.img --out exo-os-uefi.img [--config serial_debug=true]

Needs mtools. Nothing is signed or verified here: see `make uefi-image`.
"""
from __future__ import annotations

import argparse
import shutil
import struct
import subprocess
import tempfile
import uuid
import zlib
from pathlib import Path

SECTOR = 512
MIB = 1024 * 1024
ENTRIES, ENTRY_SIZE = 128, 128
TABLE_SECTORS = ENTRIES * ENTRY_SIZE // SECTOR
ESP_SIZE = 128 * MIB
TYPE_ESP = uuid.UUID("C12A7328-F81F-11D2-BA4B-00A0C93EC93B")
# On-disk bytes. SYNC: GUID_EXOOS_ROOT in libs/exo-partition/src/guid.rs.
TYPE_EXOFS_ROOT = uuid.UUID(bytes_le=bytes.fromhex("524f58454f4f0053524f4f5400000002"))


def build_esp(out: Path, efi: Path, kernel: Path, config: list[str]) -> None:
    def run(*cmd: str) -> None:
        subprocess.run([cmd[0], "-i", str(out), *cmd[1:]], check=True)

    with out.open("wb") as fh:
        fh.truncate(ESP_SIZE)
    run("mformat", "-F", "::")
    run("mmd", "::/EFI", "::/EFI/BOOT", "::/EFI/exo-os")
    run("mcopy", str(efi), "::/EFI/BOOT/BOOTX64.EFI")
    run("mcopy", str(kernel), "::/EFI/exo-os/kernel.elf")
    if config:
        cfg = out.with_suffix(".cfg")
        cfg.write_text("\n".join(config) + "\n", "utf-8")
        run("mcopy", str(cfg), "::/EFI/exo-os/exo-boot.cfg")


def gpt(disk_sectors: int, parts: list[tuple[uuid.UUID, int, int, str]]) -> tuple[bytes, bytes]:
    """Returns (first sectors, last sectors) for partitions (type, first LBA, sectors, name)."""
    table = b"".join(
        struct.pack("<16s16sQQQ72s", kind.bytes_le, uuid.uuid4().bytes_le, first, first + count - 1, 0,
                    name.encode("utf-16-le"))
        for kind, first, count, name in parts
    ).ljust(ENTRIES * ENTRY_SIZE, b"\0")
    disk_guid = uuid.uuid4().bytes_le

    def header(own: int, other: int, table_lba: int) -> bytes:
        def pack(crc: int) -> bytes:
            return struct.pack(
                "<8sIIIIQQQQ16sQIII", b"EFI PART", 0x10000, 92, crc, 0, own, other, 2 + TABLE_SECTORS,
                disk_sectors - TABLE_SECTORS - 2, disk_guid, table_lba, ENTRIES, ENTRY_SIZE, zlib.crc32(table),
            )
        return pack(zlib.crc32(pack(0))).ljust(SECTOR, b"\0")

    size = min(disk_sectors - 1, 0xFFFFFFFF)
    mbr = bytes(446) + struct.pack("<B3sB3sII", 0, b"\0\2\0", 0xEE, b"\xff\xff\xff", 1, size)
    mbr = mbr.ljust(510, b"\0") + b"\x55\xaa"
    last = disk_sectors - 1
    return mbr + header(1, last, 2) + table, table + header(last, 1, last - TABLE_SECTORS)


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--efi", type=Path, required=True, help="exo-boot.efi")
    ap.add_argument("--kernel", type=Path, required=True, help="signed kernel ELF, symbols included")
    ap.add_argument("--rootfs", type=Path, required=True, help="ExoFS image")
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--config", action="append", default=[], metavar="KEY=VALUE", help="line of exo-boot.cfg")
    args = ap.parse_args()

    root_size = args.rootfs.stat().st_size
    root_sectors = -(-root_size // SECTOR)
    esp_first = MIB // SECTOR
    root_first = esp_first + ESP_SIZE // SECTOR
    disk_sectors = -(-(root_first + root_sectors + TABLE_SECTORS + 1) * SECTOR // MIB) * MIB // SECTOR
    head, tail = gpt(disk_sectors, [
        (TYPE_ESP, esp_first, ESP_SIZE // SECTOR, "EFI System"),
        (TYPE_EXOFS_ROOT, root_first, root_sectors, "ExoFS ROOT"),
    ])
    with tempfile.TemporaryDirectory() as tmp:
        esp = Path(tmp) / "esp.img"
        build_esp(esp, args.efi, args.kernel, args.config)
        with args.out.open("wb") as out:
            out.truncate(disk_sectors * SECTOR)
            out.write(head)
            for first, source in ((esp_first, esp), (root_first, args.rootfs)):
                out.seek(first * SECTOR)
                with source.open("rb") as fh:
                    shutil.copyfileobj(fh, out, MIB)
            out.seek(disk_sectors * SECTOR - len(tail))
            out.write(tail)
    print(f"{args.out}: {disk_sectors * SECTOR // MIB} MiB, ExoFS root at LBA {root_first}")


if __name__ == "__main__":
    main()
