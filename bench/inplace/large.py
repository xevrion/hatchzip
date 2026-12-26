"""Run a regenerable in-place test inside a newly created private directory."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import random
import platform
import sys
import shutil
import subprocess
import tempfile
import time

from decoder import count_frames, decoder_version, open_decoder

BLOCK = 32 * 1024 * 1024
LIMIT = 500_000_000


def blocks(size, kind):
    for offset in range(0, size, BLOCK):
        n = min(BLOCK, size - offset)
        random_part = n if kind == "noise" else n // 2
        data = random.Random(offset + 158).randbytes(random_part)
        text = b"HatchZip deterministic test fixture.\n"
        yield data + (text * ((n - random_part) // len(text) + 1))[:n - random_part]


def compare(stream, size, kind):
    digest = hashlib.sha256()
    for expected in blocks(size, kind):
        chunks = []
        left = len(expected)
        while left:
            chunk = stream.read(left)
            if not chunk:
                break
            chunks.append(chunk)
            left -= len(chunk)
        actual = b"".join(chunks)
        if actual != expected:
            raise RuntimeError("byte comparison failed")
        digest.update(actual)
    if stream.read(1):
        raise RuntimeError("extra output bytes")
    return digest.hexdigest()


def run_lab(cli, zstd, parent, size, kind, pressure, keep_free, fractions):
    wall_start = time.monotonic()
    cli, parent = cli.resolve(strict=True), parent.resolve(strict=True)
    zstd = zstd.resolve(strict=True) if zstd else None
    lab = Path(tempfile.mkdtemp(prefix="hatchzip-inplace-", dir=parent)).resolve()
    try:
        decoder = decoder_version(zstd)
        state = lab / "state"
        state.mkdir()
        (lab / "hatchzip-inplace-lab").touch()
        source = lab / "input.bin"
        work = lab / "input.bin.hatchzip-inplace-source"
        part = lab / "input.bin.zst.hatchzip-inplace-part"
        archive = lab / "input.bin.zst"
        free = lambda: shutil.disk_usage(lab).free
        if size is None:
            size = free() - 480_000_000
        if size <= 0 or free() < size + 400_000_000:
            raise RuntimeError("insufficient free space for fixture and reserve")
        result = {"input_bytes": size, "fixture": kind, "binary_sha256": hashlib.file_digest(cli.open("rb"), "sha256").hexdigest()}
        start = time.monotonic()
        digest = hashlib.sha256()
        with source.open("xb") as f:
            for block in blocks(size, kind):
                f.write(block)
                digest.update(block)
            f.flush()
            os.fsync(f.fileno())
        result.update(input_sha256=digest.hexdigest(), fixture_seconds=time.monotonic()-start, initial_free=free())
        print(json.dumps({"fixture_bytes": size, "available_after_fixture": result["initial_free"]}), flush=True)
        if pressure and not 400_000_000 <= result["initial_free"] <= LIMIT:
            raise RuntimeError("fixture did not leave 400 to 500 MB free")
        env = {k: v for k, v in os.environ.items() if not k.startswith("HATCHZIP_")}
        env.update(HATCHZIP_INPLACE_LAB=str(lab), HATCHZIP_STATE_DIR=str(state))
        command = [str(cli), "pack", str(source), "--format", "zst", "--remove-sources", "--yes", "--keep-free", str(keep_free)]
        minimum = free()
        timings, kills = [], []
        for fraction in [*fractions, None]:
            started = time.monotonic()
            cmd = command + (["--resume"] if kills else [])
            with subprocess.Popen(cmd, cwd=lab, env=env, stdin=subprocess.DEVNULL) as child:
                killed = False
                while child.poll() is None:
                    minimum = min(minimum, free())
                    # The archive's length, not the record: on Windows a program that has the
                    # record open as it is replaced stops the run.
                    written = part.stat().st_size if fraction is not None and part.exists() else 0
                    if fraction is not None and written >= size * fraction:
                        child.kill()
                        child.wait()
                        killed = True
                        checkpoint = json.loads((state / "inplace.json").read_bytes())["state"]
                        observed = min(checkpoint["frames"] * checkpoint["frame"], size)
                        kills.append({"archive_fraction": fraction, "input_committed_bytes": observed, "free": free()})
                        break
                    if time.monotonic() - started > 7200:
                        child.kill()
                        raise TimeoutError("pack")
                    time.sleep(.01)
                if (fraction is not None and not killed) or (fraction is None and child.returncode != 0):
                    raise RuntimeError(f"unexpected pack exit {child.returncode}, kill={killed}")
            timings.append(time.monotonic()-started)
        result.update(kill_points=kills, pack_seconds=timings, min_observed_free=minimum, archive_bytes=archive.stat().st_size)
        start = time.monotonic()
        result["decoder"] = decoder
        with open_decoder(archive, zstd) as decoded:
            result["reference_sha256"] = compare(decoded, size, kind)
        result["reference_seconds"] = time.monotonic()-start
        result["frame_count"] = count_frames(archive)
        start = time.monotonic()
        with subprocess.Popen([str(cli), "extract", str(archive), "--yes", "--keep-free", "0", "-o", str(lab / "out")], env=env) as child:
            while child.poll() is None:
                minimum = min(minimum, free())
                if time.monotonic() - start > 7200:
                    child.kill()
                    raise TimeoutError("extract")
                time.sleep(.01)
            if child.returncode:
                raise RuntimeError(f"extract exited {child.returncode}")
        result["min_observed_free"] = min(minimum, free())
        result["extract_seconds"] = time.monotonic()-start
        with (lab / "out" / source.name).open("rb") as restored:
            result["restored_sha256"] = compare(restored, size, kind)
        if result["restored_sha256"] != result["input_sha256"] or result["reference_sha256"] != result["input_sha256"]:
            raise RuntimeError("hash mismatch")
        result.update(system=platform.platform(),
                      wall_seconds=time.monotonic() - wall_start)
        if hasattr(os, "statvfs"):
            result["allocation_unit"] = os.statvfs(lab).f_frsize
        if sys.platform.startswith("linux"):
            result["filesystem"] = subprocess.run(["stat", "-f", "-c", "%T", str(lab)], capture_output=True, text=True, check=True).stdout.strip()
        print(json.dumps(result), flush=True)
    except BaseException:
        print(f"Preserved lab: {lab}", file=sys.stderr, flush=True)
        raise
    else:
        shutil.rmtree(lab)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--cli", type=Path, required=True)
    p.add_argument("--zstd", type=Path)
    p.add_argument("--scratch-parent", type=Path, required=True)
    p.add_argument("--size", type=int)
    p.add_argument("--fixture", choices=["mixed", "noise"], required=True)
    p.add_argument("--pressure", action="store_true")
    p.add_argument("--keep-free", type=int, default=0)
    p.add_argument("--kills", default="0.05,0.15,0.30", help="comma-separated archive lengths, as fractions of the input size")
    a = p.parse_args()
    try:
        fractions = [float(x) for x in a.kills.split(",")] if a.kills else []
    except ValueError:
        p.error("--kills must contain fractions")
    if a.keep_free < 0 or any(not 0 < x < 1 for x in fractions) or fractions != sorted(set(fractions)):
        p.error("--keep-free must be nonnegative and --kills strictly increasing fractions between 0 and 1")
    run_lab(a.cli, a.zstd, a.scratch_parent, a.size, a.fixture, a.pressure or a.size is None, a.keep_free, fractions)


if __name__ == "__main__":
    main()
