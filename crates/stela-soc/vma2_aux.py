"""Build a disposable GPT overlay with a separate 32 MiB VMA2 AUX partition.

The raw parent must stay offline and unchanged while the overlay is in use.
Pass a previously exported AUX image to carry its state to a fresh overlay.
"""
import argparse
import struct
import subprocess
import tempfile
import uuid
import zlib
from pathlib import Path


def build(args):
    base = args.base.resolve(strict=True)
    dest = args.overlay.absolute()
    if dest.exists() or dest.is_symlink() or dest.suffix != ".qcow2":
        raise ValueError("expected a new qcow2 file")
    if args.aux and args.aux.stat().st_size != 32 << 20:
        raise ValueError("expected a 32 MiB auxiliary image")
    size = base.stat().st_size
    with base.open("rb") as f:
        mbr, header, table = (bytearray(f.read(n)) for n in (512, 512, 16384))
    old = size // 512
    if (size % (1 << 20) or header[:8] != b"EFI PART" or mbr[450] != 0xee
            or struct.unpack_from("<I", header, 12)[0] != 92
            or struct.unpack_from("<QQQ", header, 24) != (1, old-1, 34)
            or struct.unpack_from("<QIII", header, 72) != (2, 128, 128, zlib.crc32(table))
            or not any(table[:16]) or any(table[128:]) or len(table) != 16384
            or not 34 <= struct.unpack_from("<Q", table, 32)[0]
            <= struct.unpack_from("<Q", table, 40)[0] <= old-34):
        raise ValueError("expected single-partition Stambha GPT")
    crc = struct.unpack_from("<I", header, 16)[0]
    struct.pack_into("<I", header, 16, 0)
    if zlib.crc32(header[:92]) != crc:
        raise ValueError("invalid primary GPT checksum")
    aux_id = uuid.uuid4()
    total = old + 65536 + 2048
    struct.pack_into("<I", mbr, 458, min(total-1, 0xffffffff))
    struct.pack_into("<16s16sQQQ72s", table, 128,
                     uuid.UUID("9280bf53-d1a5-47ec-bd32-65d34262ee84").bytes_le,
                     aux_id.bytes_le, old, old+65535, 0, "Stambha AUX".encode("utf-16le"))

    def gpt(primary):
        h = header.copy()
        struct.pack_into("<QQQQ", h, 24, 1 if primary else total-1,
                         total-1 if primary else 1, 34, total-34)
        struct.pack_into("<QIII", h, 72, 2 if primary else total-33, 128, 128, zlib.crc32(table))
        struct.pack_into("<I", h, 16, zlib.crc32(h[:92]))
        return h

    with tempfile.TemporaryDirectory(dir=dest.parent) as tmp:
        work = Path(tmp)
        disk = work / "disk.qcow2"
        subprocess.run([args.img, "create", "-f", "qcow2", "-F", "raw", "-b", base,
                        disk, str(total*512)], check=True)
        regions = [("head", 0, mbr+gpt(True)+table),
                                ("tail", (total-33)*512, table+gpt(False)),
                                ("old", (old-33)*512, bytes(33*512))]
        if args.aux:
            regions.append(("bdif-data", size, args.aux.read_bytes()))
        for name, pos, data in regions:
            (work / name).write_bytes(data)
            opts = (f"driver=raw,offset={pos},size={len(data)},file.driver=qcow2,"
                    "file.file.driver=file,file.file.filename=disk.qcow2")
            subprocess.run([args.img, "convert", "-n", "-S", "0", "-f", "raw",
                            "--target-image-opts", name, opts], cwd=work, check=True)
            subprocess.run([args.img, "compare", "-s", "--image-opts",
                            f"driver=raw,file.driver=file,file.filename={name}", opts],
                           cwd=work, check=True)
        subprocess.run([args.img, "check", "-f", "qcow2", disk], check=True)
        disk.rename(dest)
    print(f"--vma2-aux STELAANS:{aux_id}  AUX first sector {old}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path)
    parser.add_argument("overlay", type=Path)
    parser.add_argument("--img", default="qemu-img")
    parser.add_argument("--aux", type=Path)
    build(parser.parse_args())
