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


def x86_code(length, seed):
    """Machine code as a compiler lays it out, in x86: short instructions
    and CALLs (E8) and JMPs (E9) to a few targets, whose relative offsets
    the BCJ filter turns into absolute ones."""
    x = seed
    out = bytearray()
    targets = [4096 * i + 16 for i in range(1, 40)]
    plain = [b"\x55", b"\x48\x89\xe5", b"\x48\x83\xec\x20", b"\x31\xc0", b"\xc3",
             b"\x48\x8b\x45\xf8", b"\x0f\x1f\x40\x00", b"\x89\x7d\xfc"]
    while len(out) < length:
        x = (x * 1103515245 + 12345) & 0x7FFFFFFF
        pick = (x >> 16) % 12
        if pick < 3:
            target = targets[(x >> 8) % len(targets)]
            rel = (target - (len(out) + 5)) & 0xFFFFFFFF
            out += bytes([0xE8 if pick < 2 else 0xE9]) + rel.to_bytes(4, "little")
        else:
            out += plain[pick % len(plain)]
    return bytes(out[:length])


def x86_jcc_code(length, seed):
    """x86_code with conditional jumps (0F 80 to 0F 8F) as well, which BCJ2
    converts beside CALL and JMP."""
    x = seed
    out = bytearray(x86_code(length, seed))
    for at in range(0, len(out) - 6, 97):
        x = (x * 1103515245 + 12345) & 0x7FFFFFFF
        rel = (4096 * (1 + (x >> 8) % 40) - (at + 6)) & 0xFFFFFFFF
        out[at:at + 6] = bytes([0x0F, 0x80 | ((x >> 16) & 0x0F)]) + rel.to_bytes(4, "little")
    return bytes(out[:length])


def x86_repeating_code(length):
    """Code that repeats with calls and jumps to the same few absolute
    addresses, which BCJ2 turns into identical CALL and JUMP entries: large,
    as a block must be to be streamed, but compressing to little."""
    out = bytearray()
    targets = [0x1000 * i for i in range(1, 9)]
    i = 0
    while len(out) < length:
        out += b"\x55\x48\x89\xe5\x48\x83\xec\x20"
        rel = (targets[i % 8] - (len(out) + 5)) & 0xFFFFFFFF
        out += b"\xe8" + rel.to_bytes(4, "little")
        out += b"\x31\xc0\x0f\x1f\x40\x00"
        rel = (targets[(i + 3) % 8] - (len(out) + 6)) & 0xFFFFFFFF
        out += b"\x0f\x84" + rel.to_bytes(4, "little")
        out += b"\x48\x8b\x45\xf8\xc9\xc3"
        i += 1
    return bytes(out[:length])


def arm64_code(length, seed):
    """The same in ARM64: BL and ADRP among other instructions."""
    x = seed
    out = bytearray()
    plain = [0xD503201F, 0xA9BF7BFD, 0x910003FD, 0xA8C17BFD, 0xD65F03C0, 0xF9400BE0]
    while len(out) < length:
        x = (x * 1103515245 + 12345) & 0x7FFFFFFF
        pick = (x >> 16) % 10
        pc = len(out)
        if pick < 2:
            target = 4096 * (1 + (x >> 8) % 40)
            word = 0x94000000 | (((target - pc) >> 2) & 0x03FFFFFF)
        elif pick < 3:
            page = ((8192 * (1 + (x >> 8) % 8)) >> 12) - (pc >> 12)
            word = 0x90000000 | ((page & 3) << 29) | (((page >> 2) & 0x7FFFF) << 5) | (x & 0x1F)
        else:
            word = plain[pick % len(plain)]
        out += word.to_bytes(4, "little")
    return bytes(out[:length])


def samples(length, seed):
    """32-bit samples that rise slowly, which the Delta filter turns into
    small differences."""
    x = seed
    out = bytearray()
    value = 1000
    while len(out) < length:
        x = (x * 1103515245 + 12345) & 0x7FFFFFFF
        value = (value + 3 + (x >> 16) % 5) & 0xFFFFFFFF
        out += value.to_bytes(4, "little")
    return bytes(out[:length])


def make(name, files, *switches, links=None):
    target = HERE / name
    target.unlink(missing_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        for path, data in files.items():
            file = Path(tmp) / path
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_bytes(data)
            # A fixed time, so a rebuilt fixture has the same header.
            os.utime(file, (1_700_000_000, 1_700_000_000))
        for path, link_target in (links or {}).items():
            link = Path(tmp) / path
            link.parent.mkdir(parents=True, exist_ok=True)
            # A target given as bytes may be one no file name could be.
            if isinstance(link_target, bytes):
                os.symlink(link_target, os.fsencode(link))
            else:
                link.symlink_to(link_target)
            os.utime(link, (1_700_000_000, 1_700_000_000), follow_symlinks=False)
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
# A filter in front of LZMA2 with dictionary resets: 7-Zip's BCJ, ARM64 and
# Delta on the data they are made for, beside a text file.
make("bcj-resets.7z", {"game/tool.exe": x86_code(200_000, 21), "game/notes.txt": text(30_000, 22)},
     "-m0=bcj", "-m1=lzma2:d=64k:c=64k", "-mmt=4")
make("arm64-resets.7z", {"game/tool.bin": arm64_code(200_000, 23), "game/notes.txt": text(30_000, 24)},
     "-m0=arm64", "-m1=lzma2:d=64k:c=64k", "-mmt=4")
make("delta-resets.7z", {"game/samples.wav": samples(200_000, 25), "game/notes.txt": text(30_000, 26)},
     "-m0=delta:4", "-m1=lzma2:d=64k:c=64k", "-mmt=4")
# BCJ2, which splits x86 code into four streams: 7-Zip's Ultra level as it
# is, and the same chain with small LZMA2 blocks so MAIN has restart points.
# The payload is no real PE file, so 7-Zip's own analysis would not pick BCJ2
# for it; -mf=BCJ2 asks for the filter Ultra gives a real one.
make("bcj2-ultra.7z", {"game/tool.exe": x86_jcc_code(150_000, 31)}, "-mx9", "-mf=BCJ2", "-mmt=4")
make("bcj2-resets.7z", {"game/tool.exe": x86_jcc_code(200_000, 32), "game/notes.txt": text(30_000, 33)},
     "-m0=BCJ2", "-m1=LZMA2:d=64k:c=64k", "-m2=LZMA:d=64k", "-m3=LZMA:d=64k",
     "-mb0s0:1", "-mb0s1:2", "-mb0s2:3", "-mmt=4")
# Three BCJ2 blocks, one per extension (-ms=e), so the ones after the first
# start well into the archive and their streams are found by their own
# packed streams.
make("bcj2-blocks.7z", {"game/a.bin": x86_jcc_code(100_000, 43), "game/b.exe": x86_jcc_code(100_000, 44),
                        "game/c.txt": text(30_000, 45)},
     "-m0=BCJ2", "-m1=LZMA2:d=64k:c=64k", "-m2=LZMA:d=64k", "-m3=LZMA:d=64k",
     "-mb0s0:1", "-mb0s1:2", "-mb0s2:3", "-mmt=4", "-ms=e")
# The same with a symbolic link in the block, whose target the walk reads
# through BCJ2 like any other data (-snl stores the link, not its target).
make("bcj2-link.7z", {"game/tool.exe": x86_jcc_code(200_000, 34)},
     "-snl", "-m0=BCJ2", "-m1=LZMA2:d=64k:c=64k", "-m2=LZMA:d=64k", "-m3=LZMA:d=64k",
     "-mb0s0:1", "-mb0s1:2", "-mb0s2:3", "-mmt=4", links={"game/link": "tool.exe"})
# A BCJ2 block large enough for crates/cli/tests/sevenz_stream.rs to stream
# with its 1 MiB step, with a dictionary reset every 1 MiB of MAIN.
make("bcj2-stream.7z", {"game/tool.exe": x86_repeating_code(3 << 20), "game/notes.txt": text(200_000, 35)},
     "-m0=BCJ2", "-m1=LZMA2:d=1m:c=1m", "-m2=LZMA:d=64k", "-m3=LZMA:d=64k",
     "-mb0s0:1", "-mb0s1:2", "-mb0s2:3", "-mmt=4")
# bcj2-stream.7z's block with a link whose target is not UTF-8, which no
# system makes a link of: found before any of the block is freed.
make("bcj2-badlink.7z", {"game/tool.exe": x86_repeating_code(3 << 20)},
     "-snl", "-m0=BCJ2", "-m1=LZMA2:d=1m:c=1m", "-m2=LZMA:d=64k", "-m3=LZMA:d=64k",
     "-mb0s0:1", "-mb0s1:2", "-mb0s2:3", "-mmt=4", links={"game/m-link": b"\xff\xfenot utf-8"})
# 256 MiB of zeros, more than a block may hold in memory while it is decoded
# on several threads (crates/core/tests/sevenz_memory.rs).
ZEROS = {"game/zeros.bin": bytes(256 << 20)}
make("zeros-one-piece.7z", ZEROS, "-m0=lzma2:d=1m", "-mmt=1")
make("zeros-blocks.7z", ZEROS, "-m0=lzma2:d=1m:c=4m", "-mmt=4")
