"""Regenerate the 7z fixtures with Python 3 and 7-Zip (`7zz`, or set SEVENZIP)."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
SEVENZIP = os.environ.get("SEVENZIP", "7zz")


def noise(length, seed):
    x = seed
    out = bytearray()
    for _ in range(length):
        x = (x * 1103515245 + 12345) & 0x7FFFFFFF
        out.append((x >> 16) & 0xFF)
    return bytes(out)


def text(length, seed):
    words = [noise(2 + i % 5, 1000 + i).hex() for i in range(32)]
    x = seed
    out = bytearray()
    line = 0
    while len(out) < length:
        picked = []
        for _ in range(3):
            x = (x * 1103515245 + 12345) & 0x7FFFFFFF
            picked.append(words[(x >> 16) % len(words)])
        out += f"{line:06} {' '.join(picked)} loads the level and its textures\n".encode()
        line += 1
    return bytes(out[:length])


# The larger tree: enough output for 7-Zip's own block size at -mx=1, 1 MiB.
LARGE = {
    "game/data/a.txt": text(600_000, 1),
    "game/data/b.txt": text(900_000, 2),
    "game/data/noise.bin": noise(40_000, 3),
    "game/data/c.txt": text(700_000, 4),
    "game/readme.txt": b"7z restart point fixture\n",
}

# The smaller tree. 7-Zip sorts a solid block by extension, so the random
# file comes last, from 450,000 on: it lies across the 524,288 mark, and the
# 128 KiB block that starts there cannot be compressed.
SMALL = {
    "game/a.txt": text(200_000, 5),
    "game/noise.bin": noise(90_000, 6),
    "game/b.txt": text(250_000, 7),
    "game/readme.txt": b"7z restart point fixture\n",
}

# Text alone, for the archive written on one thread.
PLAIN = {
    "game/a.txt": text(200_000, 5),
    "game/b.txt": text(250_000, 7),
    "game/readme.txt": b"7z restart point fixture\n",
}

# Six files for one solid block, in the order 7-Zip packs them: random
# files, which a compressor can only store, between text files. Their output
# lies at 0, 3,000, 15,000, 25,000, 39,000 and 41,000 of the block.
SOLID = {
    "game/a.bin": noise(3_000, 11),
    "game/b.bin": noise(12_000, 12),
    "game/c.txt": text(10_000, 13),
    "game/d.txt": text(14_000, 14),
    "game/e.bin": noise(2_000, 15),
    "game/f.txt": text(8_000, 16),
}

# One text file, for a block of one file.
ALONE = {
    "game/a.txt": text(30_000, 17),
}

# What the method fixtures hold, a few KiB.
TINY = {
    "game/text.txt": text(20_000, 8),
    "game/tool.exe": b"MZ" + bytes(range(256)) * 20,
}


def make(name, files, *switches):
    target = HERE / name
    target.unlink(missing_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        for path, data in files.items():
            file = Path(tmp) / path
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_bytes(data)
            # A fixed time, so a rebuilt fixture has the same header.
            os.utime(file, (1_700_000_000, 1_700_000_000))
        for folder in sorted(Path(tmp).rglob("*")):
            if folder.is_dir():
                os.utime(folder, (1_700_000_000, 1_700_000_000))
        subprocess.run(
            [SEVENZIP, "a", "-bso0", "-bsp0", str(target), "game", *switches],
            cwd=tmp,
            check=True,
        )


if shutil.which(SEVENZIP) is None:
    raise SystemExit(f"{SEVENZIP} is not on PATH")

make("resets.7z", LARGE, "-mx=1", "-mmt=4")
make("dense.7z", SMALL, "-m0=lzma2:d=64k:c=128k", "-mmt=4")
make("one-piece.7z", PLAIN, "-m0=lzma2:d=64k", "-mmt=1")
make("lzma.7z", TINY, "-m0=lzma")
make("ppmd.7z", TINY, "-m0=ppmd")
make("filter.7z", TINY, "-m0=bcj", "-m1=lzma2")
make("bcj2.7z", TINY, "-m0=bcj2", "-m1=lzma2", "-m2=lzma", "-m3=lzma", "-mb0:1", "-mb0s1:2", "-mb0s2:3")
make("encrypted.7z", TINY, "-mx=1", "-pfixture")
# 4 KiB LZMA2 blocks, so the random files lie in chunks of their own. Without
# `-ms=100f1g`, 7-Zip gives every stored file a block to itself.
make("solid-lzma2.7z", SOLID, "-m0=lzma2:d=4k:c=4k", "-mmt=2", "-ms=on")
make("solid-copy.7z", SOLID, "-m0=copy", "-ms=100f1g")
make("solid-deflate.7z", SOLID, "-m0=deflate", "-ms=on")
make("one-file.7z", ALONE, "-m0=lzma2:d=64k", "-mmt=1")
# 256 MiB of zeros, more than a block may hold in memory while it is decoded
# on several threads (crates/core/tests/sevenz_memory.rs).
ZEROS = {"game/zeros.bin": bytes(256 << 20)}
make("zeros-one-piece.7z", ZEROS, "-m0=lzma2:d=1m", "-mmt=1")
make("zeros-blocks.7z", ZEROS, "-m0=lzma2:d=1m:c=4m", "-mmt=4")
