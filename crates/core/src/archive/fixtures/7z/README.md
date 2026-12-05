# 7z fixtures

Made on macOS with the real 7-Zip, `7zz` 26.05 (arm64), and Python 3.15.2.
`generate.py` rebuilds them from deterministic payloads: run it from any
folder with `7zz` on PATH, or set `SEVENZIP` to the 7-Zip executable. The
files get a fixed modified time, and a second run on the same machine gave
the same bytes for every archive but `encrypted.7z`, whose AES
initialization vector is random.

They exist for the LZMA2 chunk map (`archive/lzma2.rs`) and for what
`hatchzip check` says about restart points. Every archive is one solid
block with its header after it. "Restart points" counts the chunks that
reset the dictionary after the block's start, which are the places a fresh
decoder can begin.

| File | 7-Zip switches | Size | Output | Methods | Restart points |
|---|---|---|---|---|---|
| `resets.7z` | `-mx=1 -mmt=4` | 275,959 B | 2,240,025 B | LZMA2, 256 KiB dictionary | 2, at 1 MiB and 2 MiB of output: 7-Zip's own block size at this level. One of the 8 chunks is stored (`0x02`), which is not a restart point. |
| `dense.7z` | `-m0=lzma2:d=64k:c=128k -mmt=4` | 136,921 B | 540,025 B | LZMA2, 64 KiB dictionary | 4, every 128 KiB of output (`c=` sets the block size). The last one is an uncompressed chunk (`0x01`): that block starts inside the random file. |
| `one-piece.7z` | `-m0=lzma2:d=64k -mmt=1` | 44,439 B | 450,025 B | LZMA2, 64 KiB dictionary | None: one thread writes the stream in one piece. |
| `lzma.7z` | `-m0=lzma` | 2,834 B | 25,122 B | LZMA | Not mapped: LZMA has no chunks. |
| `ppmd.7z` | `-m0=ppmd` | 2,033 B | 25,122 B | PPMd | Not mapped. |
| `filter.7z` | `-m0=bcj -m1=lzma2` | 2,842 B | 25,122 B | x86 BCJ, then LZMA2 | Not mapped: a filter in front of LZMA2. |
| `bcj2.7z` | `-m0=bcj2 -m1=lzma2 -m2=lzma -m3=lzma -mb0:1 -mb0s1:2 -mb0s2:3` | 2,884 B | 25,122 B | BCJ2 over LZMA2 and two LZMA streams, four packed streams | Not mapped. |
| `encrypted.7z` | `-mx=1 -pfixture` | 2,966 B | 25,122 B | LZMA2, then AES-256 | Not mapped. The password is `fixture`; the header is not encrypted. |

`resets.7z` holds three text files, a 40,000-byte random file and a short
readme in `game/` and `game/data/`. `dense.7z` holds two text files, a
90,000-byte random file and the readme; `one-piece.7z` the same without the
random file. The others hold 20,000 bytes of text and a 5,122-byte
`tool.exe` (`MZ` and a byte ramp).

The tests decode `resets.7z`, `dense.7z` and `one-piece.7z` the ordinary way,
then again from every restart point with a fresh decoder that is given only
the bytes from that point on, and compare. If a fixture is regenerated with
another 7-Zip version, the offsets the tests assert may move; the table is
what 26.05 wrote.
