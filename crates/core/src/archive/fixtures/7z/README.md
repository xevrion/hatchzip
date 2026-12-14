# 7z fixtures

Made on macOS with the real 7-Zip, `7zz` 26.05 (arm64), and Python 3.15.2.
`generate.py` rebuilds them from deterministic payloads: run it from any
folder with `7zz` on PATH, or set `SEVENZIP` to the 7-Zip executable. The
files get a fixed modified time, and a second run on the same machine gave
the same bytes for every archive but `encrypted.7z`, whose AES
initialization vector is random.

The ones in the table below exist for the LZMA2 chunk map
(`archive/lzma2.rs`) and for what `hatchzip check` says about restart
points; the four under [Blocks to damage](#blocks-to-damage) for
`--skip-damaged`. Every archive is one solid block with its header after it. "Restart points" counts the chunks that
reset the dictionary after the block's start, which are the places a fresh
decoder can begin.

| File | 7-Zip switches | Size | Output | Methods | Restart points |
|---|---|---|---|---|---|
| `resets.7z` | `-mx=1 -mmt=4` | 275,959 B | 2,240,025 B | LZMA2, 256 KiB dictionary | 2, at 1 MiB and 2 MiB of output: 7-Zip's own block size at this level. One of the 8 chunks is stored (`0x02`), which is not a restart point. |
| `dense.7z` | `-m0=lzma2:d=64k:c=128k -mmt=4` | 136,921 B | 540,025 B | LZMA2, 64 KiB dictionary | 4, every 128 KiB of output (`c=` sets the block size). The last one is an uncompressed chunk (`0x01`): that block starts inside the random file. |
| `one-piece.7z` | `-m0=lzma2:d=64k -mmt=1` | 44,439 B | 450,025 B | LZMA2, 64 KiB dictionary | None: one thread writes the stream in one piece. |
| `lzma.7z` | `-m0=lzma` | 2,834 B | 25,122 B | LZMA | Not mapped: LZMA has no chunks. |
| `ppmd.7z` | `-m0=ppmd` | 2,033 B | 25,122 B | PPMd | Not mapped. |
| `filter.7z` | `-m0=bcj -m1=lzma2` | 2,842 B | 25,122 B | x86 BCJ, then LZMA2 | None: one thread writes the stream in one piece. |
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

## Filters in front of LZMA2

Made with `7zz` 26.06 (arm64). Each is one solid block of a 200,000-byte
file the filter is made for and a 30,000-byte text file, `notes.txt`,
which the filter goes over too: it applies to the whole block. The 64 KiB
LZMA2 blocks put a restart point every 64 KiB of the filter's input. The
tests walk each from every point with the filter state the walk from the
start saved there.

| File | 7-Zip switches | Size | Filter, on |
|---|---|---|---|
| `bcj-resets.7z` | `-m0=bcj -m1=lzma2:d=64k:c=64k -mmt=4` | 57,204 B | x86 BCJ, on `tool.exe`: x86-like code with CALL and JMP to a few targets |
| `arm64-resets.7z` | `-m0=arm64 -m1=lzma2:d=64k:c=64k -mmt=4` | 44,693 B | ARM64, on `tool.bin`: ARM64 words with BL and ADRP |
| `delta-resets.7z` | `-m0=delta:4 -m1=lzma2:d=64k:c=64k -mmt=4` | 25,734 B | Delta, distance 4, on `samples.wav`: slowly rising 32-bit numbers |

## BCJ2

Made with `7zz` 26.06 (arm64), each one solid block whose `tool.exe` is
x86-like code with CALL, JMP and conditional jumps (`0F 8x`). 7-Zip's own
analysis gives a file BCJ2 at Ultra only when it is a real executable, so
`bcj2-ultra.7z` asks for the filter with `-mf=BCJ2`; the chain it gets is
Ultra's. In both, the packed streams lie in the order MAIN (LZMA2), RC
(stored), CALL (LZMA), JUMP (LZMA), so MAIN comes first.

| File | 7-Zip switches | Size | Methods | MAIN restart points |
|---|---|---|---|---|
| `bcj2-ultra.7z` | `-mx9 -mf=BCJ2 -mmt=4`, 150,000 bytes | 44,253 B | BCJ2, LZMA2 (192 KiB dictionary), LZMA twice (lc0 lp2) | None at this size |
| `bcj2-resets.7z` | `-m0=BCJ2 -m1=LZMA2:d=64k:c=64k -m2=LZMA:d=64k -m3=LZMA:d=64k -mb0s0:1 -mb0s1:2 -mb0s2:3 -mmt=4`, 200,000 bytes and a 30,000-byte `notes.txt` | 59,178 B | BCJ2 over LZMA2 and two LZMA streams | Every 64 KiB of MAIN |
| `bcj2-stream.7z` | `-m0=BCJ2 -m1=LZMA2:d=1m:c=1m -m2=LZMA:d=64k -m3=LZMA:d=64k -mb0s0:1 -mb0s1:2 -mb0s2:3 -mmt=4`, on 3 MiB of code that repeats and 200,000 bytes of text | 21,522 B | BCJ2 over LZMA2 and two LZMA streams | Every 1 MiB of MAIN. Large enough for `crates/cli/tests/sevenz_stream.rs` to stream with its 1 MiB step |
| `bcj2-link.7z` | the switches of `bcj2-resets.7z` and `-snl`, on 200,000 bytes of code and `game/link`, a symbolic link to `tool.exe` | 55,385 B | BCJ2 over LZMA2 and two LZMA streams | Every 64 KiB of MAIN; the link's target is read through BCJ2 |
| `bcj2-blocks.7z` | the switches of `bcj2-resets.7z` and `-ms=e`, on two 100,000-byte files of code and 30,000 bytes of text | 76,812 B | Three BCJ2 blocks, one per extension | Every 64 KiB of MAIN in the two blocks of code; none in the text one |
| `bcj2-badlink.7z` | the switches of `bcj2-stream.7z` and `-snl`, on 3 MiB of code that repeats and `game/m-link`, a link whose 11-byte target is not UTF-8 | 1,747 B | BCJ2 over LZMA2 and two LZMA streams | Every 1 MiB of MAIN. The link is found before anything of MAIN is freed |

## Blocks too large to decode ahead

`crates/core/tests/sevenz_memory.rs` decodes these two with a worker given
four threads and counts the memory taken. Each holds `game/zeros.bin`,
268,435,456 zero bytes, in one LZMA2 block with a 1 MiB dictionary. They
were made with `7zz` 26.06 (arm64).

| File | 7-Zip switches | Size | Restart points |
|---|---|---|---|
| `zeros-one-piece.7z` | `-m0=lzma2:d=1m -mmt=1` | 39,329 B | None |
| `zeros-blocks.7z` | `-m0=lzma2:d=1m:c=4m -mmt=4` | 44,143 B | One every 4 MiB of output |

## Blocks to damage

`solid-lzma2.7z`, `solid-copy.7z` and `solid-deflate.7z` hold the same six
files in one solid block, and no test changes the files here: `crates/cli/tests/damaged.rs`
copies one, changes a byte of the copy, and extracts it with and without
`--skip-damaged`. The files are random ones, which a compressor can only
store, between text files:

| File | Size | Output of the block |
|---|---|---|
| `game/a.bin` | 3,000 B, random | 0 to 3,000 |
| `game/b.bin` | 12,000 B, random | 3,000 to 15,000 |
| `game/c.txt` | 10,000 B, text | 15,000 to 25,000 |
| `game/d.txt` | 14,000 B, text | 25,000 to 39,000 |
| `game/e.bin` | 2,000 B, random | 39,000 to 41,000 |
| `game/f.txt` | 8,000 B, text | 41,000 to 49,000 |

| File | 7-Zip switches | Size | Method |
|---|---|---|---|
| `solid-lzma2.7z` | `-m0=lzma2:d=4k:c=4k -mmt=2 -ms=on` | 23,171 B | LZMA2, 4 KiB dictionary, a new block of chunks every 4 KiB of output |
| `solid-copy.7z` | `-m0=copy -ms=100f1g` | 49,224 B | Copy. With `-ms=on` alone 7-Zip gives every stored file a block of its own; a size makes it solid |
| `solid-deflate.7z` | `-m0=deflate -ms=on` | 21,704 B | Deflate, 21,477 packed bytes |
| `one-file.7z` | `-m0=lzma2:d=64k -mmt=1` | 3,629 B | LZMA2, 3,466 packed bytes. Holds only `game/a.txt`, 30,000 bytes of text, in a block of its own |

The packed data of each begins at byte 32 of the archive. In
`solid-copy.7z` it is the files themselves, so byte `32 + n` of the archive
is byte `n` of the block's output. `solid-lzma2.7z` has twelve chunks, each
4,096 bytes of output but the last (3,944), with their control bytes at
these archive offsets:

| Chunk | Control byte at | Kind | Output |
|---|---|---|---|
| 1 | 32 | stored (`0x01`) | 0 |
| 2 | 4,131 | stored (`0x01`) | 4,096 |
| 3 | 8,230 | stored (`0x01`) | 8,192 |
| 4 | 12,329 | LZMA (`0xE0`) | 12,288 |
| 5 | 15,441 | LZMA (`0xE0`) | 16,384 |
| 6 | 16,148 | LZMA (`0xE0`) | 20,480 |
| 7 | 16,864 | LZMA (`0xE0`) | 24,576 |
| 8 | 17,592 | LZMA (`0xE0`) | 28,672 |
| 9 | 18,320 | LZMA (`0xE0`) | 32,768 |
| 10 | 19,043 | LZMA (`0xE0`) | 36,864 |
| 11 | 21,514 | LZMA (`0xE0`) | 40,960 |
| 12 | 22,267 | LZMA (`0xE0`) | 45,056 |

What the tests change, and what 7-Zip 26.05 (`7zz x`) and HatchZip with
`--skip-damaged` then give. "Whole" is byte for byte the file above.

| Archive | Byte changed | What it hits | `7zz x` | `hatchzip extract --skip-damaged` |
|---|---|---|---|---|
| `solid-lzma2.7z` | 4,634, by `0x01` | Byte 1,596 of `b.bin`, inside the stored chunk 2: only that byte of the output changes, and the decoder does not fail | `CRC Failed` for `b.bin`, written with its 12,000 bytes, one of them wrong. The other five whole | `b.bin.damaged` with the same 12,000 bytes. The other five whole. 1 entry listed |
| `solid-lzma2.7z` | 18,320, by `0xE3` | The control byte of chunk 9 becomes `0x03`, which is no chunk: the decoder fails 7,768 bytes into `d.txt` | `Data Error` for `d.txt`, `e.bin` and `f.txt`. `a.bin`, `b.bin`, `c.txt` whole, 7,768 bytes of `d.txt`, nothing of the last two | `a.bin`, `b.bin`, `c.txt` whole, `d.txt.damaged` with 7,168 bytes, nothing of the last two. 3 entries listed |
| `solid-lzma2.7z` | 22,267, by `0xE3` | The same in chunk 12: the decoder fails 4,056 bytes into `f.txt`, the last file | `Data Error` for `f.txt`. The other five whole, 4,056 bytes of `f.txt` | The other five whole, `f.txt.damaged` with 3,072 bytes. 1 entry listed |
| `solid-copy.7z` | 3,532, by `0x01` | Byte 500 of `b.bin` | `CRC Failed` for `b.bin`, written with one wrong byte. The other five whole | `b.bin.damaged` with the same 12,000 bytes. The other five whole. 1 entry listed |
| `solid-copy.7z` | 41,132, by `0x01` | Byte 100 of `f.txt`, the last file | `CRC Failed` for `f.txt`, written with one wrong byte. The other five whole | `f.txt.damaged` with the same 8,000 bytes. The other five whole. 1 entry listed |
| `solid-lzma2.7z` | 22,970 and 22,973, by `0x01` | Inside the last bytes of the stream: lzma-rust2 fails in the read that hands out the last bytes of `f.txt` | `Data Error` for the block, all six whole | Stops as on any other error, nothing cut, no `.damaged` file. Every file it wrote is whole |
| `solid-lzma2.7z` | 22,974, by `0x01` | The LZMA2 end marker, the last byte of the stream: the decoder fails once every file is out | `Data Error` for the block, all six whole | The same |
| `one-file.7z` | 3,494, 3,496 and 3,497 (the end marker), by `0x01` | The last bytes of the stream, as above | `Data Error`, `a.txt` whole | The same |
| `solid-deflate.7z` | 21,508, by `0x01` | The last byte of the Deflate stream: the decoder fails once every file is out | `Data Error` for the block, all six whole | The same |

HatchZip saves less of a file its decoder fails in than 7-Zip writes,
because it asks the decoder for 1,024 bytes at a time and a decoder that
fails inside a read returns nothing of that read: what is saved ends less
than 1,024 bytes before the point where the data stops decoding.
