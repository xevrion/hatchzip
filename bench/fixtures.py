#!/usr/bin/env python3
"""Generate, extract and verify one fixture at a time on macOS or Linux."""

import argparse
import csv
import ctypes
import hashlib
import os
from pathlib import Path
import platform
import plistlib
import random
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import zipfile
import zlib

MIB = 1 << 20
SIZES = {"small": (96, 2000), "medium": (512, 12500), "full": (4096, 100000)}
CASES = ("random", "text", "tiny", "photos")
FORMATS = ("deflate", "store", "7z", "tar.zst", "tar.xz")
MAC = sys.platform == "darwin"


def generate(root, case, size):
    mib, count = SIZES[size]
    rng = random.Random(42)
    if case == "tiny":
        for i in range(count):
            folder = root / f"d{i // 500:04}"
            folder.mkdir(exist_ok=True)
            (folder / f"{i}.txt").write_bytes(f"record {i}\n".encode() * (1 + i % 64))
    elif case == "photos":
        # Vary the file sizes and pair each simulated JPEG with a small sidecar.
        remaining = mib
        while remaining:
            n = min(remaining, rng.randint(1, 7))
            (root / f"{remaining}.jpg").write_bytes(rng.randbytes(n * MIB))
            (root / f"{remaining}.txt").write_text(f"Exposure 1/{remaining} s\n")
            remaining -= n
    else:
        with (root / "data").open("wb") as output:
            for i in range(mib):
                if case == "random":
                    output.write(rng.randbytes(MIB))
                else:
                    line = f"Batch {i}: processed records in ascending order.\n".encode()
                    output.write((line * (MIB // len(line) + 1))[:MIB])


def manifest(root):
    hashes = {}
    for path in root.rglob("*"):
        if path.is_symlink():
            raise ValueError(f"unexpected link: {path}")
        if path.is_file():
            digest = hashlib.sha256()
            with path.open("rb") as stream:
                for chunk in iter(lambda: stream.read(MIB), b""):
                    digest.update(chunk)
            hashes[path.relative_to(root)] = (path.stat().st_size, digest.digest())
    return hashes


def pack(fmt, source, files, archive, seven):
    if fmt in ("deflate", "store"):
        method = zipfile.ZIP_DEFLATED if fmt == "deflate" else zipfile.ZIP_STORED
        with zipfile.ZipFile(archive, "w", method, compresslevel=6) as output:
            for name in sorted(files):
                output.write(source / name, name)
        return f"zipfile {fmt} (level 6 for deflate)"
    if fmt == "7z":
        cmd = [seven, "a", "-t7z", "-m0=LZMA2", "-mx=1", "-ms=4g", "-mmt=1",
               "../" + archive.name, "."]
        subprocess.run(cmd, cwd=source, stdout=subprocess.DEVNULL, check=True)
        return "cd source && " + shlex.join(cmd)
    cmd = ["zstd", "-q", "-c"] if fmt == "tar.zst" else ["xz", "-1", "-T1", "-c"]
    with archive.open("wb") as output, subprocess.Popen(
        cmd, stdin=subprocess.PIPE, stdout=output
    ) as compressor:
        with compressor.stdin, tarfile.open(fileobj=compressor.stdin, mode="w|") as tar:
            for name in sorted(files):
                tar.add(source / name, arcname=str(name))
        if compressor.wait():
            raise RuntimeError(f"{cmd[0]} failed")
    return f"tarfile | {shlex.join(cmd)} > {archive.name}"


def commands(fmt, name, seven):
    yield "in-place", ["hatchzip", "extract", "-y", "-q", name, "-o", "out"]
    yield "keep", ["hatchzip", "extract", "--keep-archive", "-q", name, "-o", "out"]
    if fmt in ("deflate", "store"):
        yield "unzip", ["unzip", "-q", name, "-d", "out"]
        if MAC:
            yield "ditto", ["ditto", "-x", "-k", name, "out"]
    if fmt in ("deflate", "store", "7z"):
        yield seven, [seven, "x", "-bd", "-y", "-oout", name]
    if shutil.which("bsdtar") or not fmt.startswith("tar."):
        yield "bsdtar", ["bsdtar", "-xf", name, "-C", "out"]
    else:
        yield "tar", ["tar", "-xf", name, "-C", "out"]


def writes(pid):
    # Read the exited child's counters before wait4 releases the process.
    if MAC:
        # Darwin sys/resource.h, rusage_info_v2: UUID and 18 uint64 fields,
        # ending with ri_diskio_byteswritten.
        info = (ctypes.c_uint64 * 20)()
        if ctypes.CDLL(None).proc_pid_rusage(pid, 2, info) == 0:
            return info[-1]
    else:
        try:
            for line in Path(f"/proc/{pid}/io").read_text().splitlines():
                if line.startswith("write_bytes:"):
                    return int(line.split()[1])
        except OSError:
            pass
    return ""


def measure(cmd, work):
    stop = threading.Event()
    start_free = lowest = shutil.disk_usage(work).free

    def sample():
        nonlocal lowest
        while not stop.wait(0.005):
            lowest = min(lowest, shutil.disk_usage(work).free)

    sampler = threading.Thread(target=sample)
    sampler.start()
    try:
        start = time.monotonic()
        with subprocess.Popen(cmd, cwd=work, stdin=subprocess.DEVNULL,
                              stdout=subprocess.DEVNULL) as proc:
            # Older macOS Python builds expose wait4 but not waitid.
            if hasattr(os, "waitid"):
                os.waitid(os.P_PID, proc.pid, os.WEXITED | os.WNOWAIT)
            else:
                _, status, usage = os.wait4(proc.pid, 0)
            elapsed = time.monotonic() - start
            stop.set()
            end_free = shutil.disk_usage(work).free
            written = ""
            if hasattr(os, "waitid"):
                written = writes(proc.pid)
                _, status, usage = os.wait4(proc.pid, 0)
            proc.returncode = os.waitstatus_to_exitcode(status)
    finally:
        stop.set()
        sampler.join()
    if proc.returncode:
        raise subprocess.CalledProcessError(proc.returncode, cmd)
    return dict(seconds=round(elapsed, 6), rss_bytes=usage.ru_maxrss * (1 if MAC else 1024),
                written_bytes=written, start_free=start_free, min_free=min(lowest, end_free),
                extra_bytes=start_free - min(lowest, end_free))


def identify(*cmd):
    if shutil.which(cmd[0]):
        result = subprocess.run(cmd, capture_output=True, text=True, errors="replace")
        if result.returncode == 0 and result.stdout.strip():
            return result.stdout.strip().splitlines()[0]
    return "unknown"


def machine(work, seven):
    if MAC:
        cpu = identify("sysctl", "-n", "machdep.cpu.brand_string")
        device = subprocess.check_output(["df", "-P", work], text=True).splitlines()[-1].split()[0]
        info = plistlib.loads(subprocess.check_output(["diskutil", "info", "-plist", device]))
        fs = info.get("FilesystemName", "unknown")
        disk = {True: "SSD", False: "rotational"}.get(info.get("SolidState"), "unknown")
    else:
        cpu = next((line.split(":", 1)[1].strip() for line in Path("/proc/cpuinfo").read_text()
                    .splitlines() if line.startswith("model name")), platform.machine())
        fs = identify("findmnt", "-no", "FSTYPE", "-T", work)
        device = identify("findmnt", "-no", "SOURCE", "-T", work)
        disk = {"0": "non-rotational", "1": "rotational"}.get(
            identify("lsblk", "-ndo", "ROTA", device), "unknown")
    versions = [f"Python {platform.python_version()}", f"zlib {zlib.ZLIB_RUNTIME_VERSION}"]
    for tool in ("hatchzip", seven, "unzip", "bsdtar", "tar", "xz", "zstd"):
        if shutil.which(tool):
            flags = {seven: [], "unzip": ["-v"]}.get(tool, ["--version"])
            versions.append(identify(tool, *flags))
    if MAC:
        versions.append("system ditto on macOS " + platform.mac_ver()[0])
    return dict(os=platform.platform(), cpu=cpu, disk=disk, filesystem=fs,
                commit=identify("git", "rev-parse", "HEAD"), versions=" | ".join(versions))


def results(args, root, seven):
    for case in args.case or CASES:
        with tempfile.TemporaryDirectory(dir=root) as folder:
            work = Path(folder)
            source = work / "source"
            source.mkdir()
            generate(source, case, args.size)
            expected = manifest(source)
            for fmt in args.format or FORMATS:
                dependency = {"7z": seven, "tar.zst": "zstd", "tar.xz": "xz"}.get(fmt)
                if dependency and not shutil.which(dependency):
                    print(f"Skipping {fmt}: missing {dependency}", file=sys.stderr)
                    continue
                suffix = "zip" if fmt in ("deflate", "store") else fmt
                archive = work / ("fixture." + suffix)
                recipe = pack(fmt, source, expected, archive, seven)
                length = archive.stat().st_size
                # Consume the original last. An APFS clone would pin its blocks.
                inplace, *others = commands(fmt, archive.name, seven)
                for label, cmd in [*others, inplace]:
                    if not shutil.which(cmd[0]):
                        print(f"Skipping {label}: missing {cmd[0]}", file=sys.stderr)
                        continue
                    print(case, fmt, label, flush=True)
                    output = work / "out"
                    output.mkdir()
                    metrics = measure(cmd, work)
                    if manifest(output) != expected:
                        raise ValueError(f"{case} {fmt} {label}: output differs")
                    if archive.exists() != (label != "in-place"):
                        raise ValueError(f"{label}: unexpected archive state")
                    shutil.rmtree(output)
                    yield dict(size=args.size, case=case, format=fmt, tool=label,
                               files=len(expected), output_bytes=sum(n for n, _ in expected.values()),
                               archive_bytes=length, **metrics, sha256="pass",
                               pack=recipe, command=shlex.join(cmd))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--size", choices=SIZES, default="small")
    parser.add_argument("--case", choices=CASES, action="append")
    parser.add_argument("--format", choices=FORMATS, action="append")
    parser.add_argument("--work", type=Path, default=Path.cwd())
    parser.add_argument("--output", type=Path, default=Path("fixtures.csv"))
    args = parser.parse_args()
    if not MAC and not sys.platform.startswith("linux"):
        parser.error("this benchmark supports macOS and Linux")
    os.environ["PATH"] = os.pathsep.join(map(os.path.abspath, os.get_exec_path()))
    for key in list(os.environ):
        if key.startswith("HATCHZIP_"):
            del os.environ[key]
    if not shutil.which("hatchzip"):
        parser.error("put the release hatchzip binary on PATH")
    seven = "7zz" if shutil.which("7zz") else "7z"
    with tempfile.TemporaryDirectory(dir=args.work.resolve()) as folder, args.output.open(
        "x", newline="", encoding="utf-8"
    ) as stream:
        root = Path(folder)
        os.environ["HATCHZIP_STATE_DIR"] = str(root / "state")
        metadata = machine(root, seven)
        writer = None
        for row in results(args, root, seven):
            if writer is None:
                writer = csv.DictWriter(stream, [*row, *metadata], lineterminator="\n")
                writer.writeheader()
            writer.writerow({**row, **metadata})
            stream.flush()


if __name__ == "__main__":
    main()
