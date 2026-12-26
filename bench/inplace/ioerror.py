"""Fail every device write part way through a run on ext4 over dm-flakey, then remount and recover."""
import argparse
import json
import os
from pathlib import Path
import random
import subprocess
import tempfile
import time
from decoder import decode_bytes, decoder_version

FRAME = 1024 * 1024
SIZE = 24 * FRAME + 7
SECTORS = 512 * 1024 * 1024 // 512


def run(*command, **kwargs):
    return subprocess.run([str(x) for x in command], check=True, **kwargs)


def table(name, line):
    # Neither flag may flush, or the switch would write the very pages it should lose.
    run("dmsetup", "suspend", "--noflush", "--nolockfs", name)
    run("dmsetup", "load", name, "--table", line)
    run("dmsetup", "resume", name)


def frames_done(record):
    try:
        return json.loads(record.read_bytes())["state"]["frames"]
    except (OSError, ValueError, KeyError):
        return -1


def trial(a, zstd, original, root, wanted, delay):
    image, mount, name = root / "image", root / "mount", f"hatchzip-ioerror-{os.getpid()}"
    with image.open("wb") as f:
        f.truncate(SECTORS * 512)
    loop = subprocess.run(["losetup", "--find", "--show", str(image)], check=True, capture_output=True, text=True).stdout.strip()
    good = f"0 {SECTORS} linear {loop} 0"
    bad = f"0 {SECTORS} flakey {loop} 0 0 1 1 error_writes"
    device, mapped, mounted = f"/dev/mapper/{name}", False, False
    try:
        run("dmsetup", "create", name, "--table", good)
        mapped = True
        run("mkfs.ext4", "-q", "-F", "-m", "0", "-E", "nodiscard,lazy_itable_init=0,lazy_journal_init=0", device)
        run("mount", "-o", "nosuid,nodev,noatime,errors=remount-ro", device, mount)
        mounted = True
        lab = mount / "lab"
        state = lab / "state"
        state.mkdir(parents=True)
        (lab / "hatchzip-inplace-lab").touch()
        source, final = lab / "input.bin", lab / "input.bin.zst"
        work = lab / "input.bin.hatchzip-inplace-source"
        part = lab / "input.bin.zst.hatchzip-inplace-part"
        record = state / "inplace.json"
        source.write_bytes(original)
        run("sync", "-f", mount)
        env = {k: v for k, v in os.environ.items() if not k.startswith("HATCHZIP_")}
        env.update(HATCHZIP_INPLACE_LAB=str(lab), HATCHZIP_STATE_DIR=str(state), HATCHZIP_INPLACE_FRAME=str(FRAME))
        cmd = [str(a.cli), "pack", str(source), "--format", "zst", "--remove-sources", "--yes", "--keep-free", "0"]
        with subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE) as child:
            while child.poll() is None and frames_done(record) < wanted:
                time.sleep(0.0005)
            time.sleep(delay)
            table(name, bad)
            stderr = child.communicate()[1]
        if child.returncode == 0:
            return None
        if b"panicked" in stderr or child.returncode < 0:
            raise RuntimeError(f"exit {child.returncode}: {stderr!r}")
        # Drop the mounted state, so that only what reached the device is left.
        run("umount", mount)
        mounted = False
        table(name, good)
        run("mount", "-o", "nosuid,nodev,noatime,errors=remount-ro", device, mount)
        mounted = True
        frames = frames_done(record)
        if frames >= 0:
            saved = json.loads(record.read_bytes())["state"]
            length = min(frames * FRAME, SIZE)
            archive = part if part.exists() else final
            # Nothing is committed yet at zero frames, and no decoder takes empty input.
            data = archive.read_bytes()
            decoded = decode_bytes(data[:saved["committed"]], zstd) if saved["committed"] else b""
            if len(data) < saved["committed"] or decoded != original[:length]:
                raise RuntimeError(f"committed prefix lost: {saved}, archive holds {len(data)}")
            left = work if work.exists() else source
            if left.exists():
                if left.read_bytes()[length:] != original[length:]:
                    raise RuntimeError("source suffix lost")
            elif not saved["published"] or length != SIZE:
                raise RuntimeError("source missing before publication")
        resumed = subprocess.run(cmd + (["--resume"] if frames >= 0 else []), env=env, capture_output=True)
        if resumed.returncode:
            raise RuntimeError(f"recovery failed at {frames} frames: {resumed.stderr!r}")
        if decode_bytes(final.read_bytes(), zstd) != original:
            raise RuntimeError("final data mismatch")
        run(a.cli, "extract", final, "--yes", "--keep-free", "0", "-o", lab / "out", env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if (lab / "out" / "input.bin").read_bytes() != original:
            raise RuntimeError("extracted data mismatch")
        return {"frames_on_disk": frames, "error": stderr.decode(errors="replace").strip().splitlines()[-1][-160:]}
    finally:
        if mounted:
            run("umount", mount)
        if mapped:
            run("dmsetup", "remove", name)
        run("losetup", "-d", loop)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--image-parent", type=Path, required=True)
    p.add_argument("--cli", type=Path, required=True)
    p.add_argument("--zstd", type=Path)
    p.add_argument("--trials", type=int, default=40)
    a = p.parse_args()
    if os.geteuid() != 0:
        p.error("requires root, loop devices and dm-flakey")
    a.cli = a.cli.resolve(strict=True)
    zstd = a.zstd.resolve(strict=True) if a.zstd else None
    print(json.dumps({"decoder": decoder_version(zstd)}), flush=True)
    run("modprobe", "dm-flakey")
    rng = random.Random(858)
    original = rng.randbytes(SIZE)
    hit = 0
    with tempfile.TemporaryDirectory(prefix="hatchzip-ioerror-", dir=a.image_parent.resolve(strict=True)) as root:
        root = Path(root)
        (root / "mount").mkdir()
        for index in range(a.trials):
            wanted, delay = rng.randrange(0, 25), rng.random() * 0.02
            result = trial(a, zstd, original, root, wanted, delay)
            hit += result is not None
            print(json.dumps({"trial": index, "switched_after_frames": wanted, "result": result or "finished before the errors"}), flush=True)
    print(json.dumps({"trials": a.trials, "failed_and_recovered": hit}))
    if hit < a.trials // 2:
        raise SystemExit("too few trials met an I/O error")


if __name__ == "__main__":
    main()
