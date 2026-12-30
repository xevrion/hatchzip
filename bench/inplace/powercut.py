"""Copy a live ext4 loop image after injected aborts, then replay and recover."""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import random
import subprocess
import tempfile
from decoder import decode_bytes, decoder_version

FRAME = 1024 * 1024
POINTS = ["after-lock", "after-hash", "after-create", "before-rename", "after-rename", "after-setup", "before-publish", "after-rename-final", "after-publish", "after-published-record", "before-cleanup", "after-unlink", "after-cleanup", "after-record-removed"]
FRAMES = ["before-frame", "mid-frame", "before-sync", "after-sync", "after-verify", "before-checkpoint", "after-checkpoint", "before-punch", "mid-punch", "before-source-sync", "after-punch"]
RESUME = ["resume-validated", "resume-synced", "resume-truncated", "resume-punched"]
STEPS = ["full-flush@inplace.json.tmp", "rename@inplace.json", "full-flush@state"]


def run(command, **kwargs):
    return subprocess.run([str(x) for x in command], check=True, **kwargs)


@contextmanager
def private_root(parent):
    root = Path(tempfile.mkdtemp(prefix="hatchzip-powercut-", dir=parent))
    try:
        yield root
    except BaseException:
        print(f"Preserved scratch directory for inspection: {root}", flush=True)
        raise
    else:
        (root / "mount").rmdir()
        root.rmdir()


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--image-parent", type=Path, required=True)
    p.add_argument("--cli", type=Path, required=True)
    p.add_argument("--zstd", type=Path)
    a = p.parse_args()
    if os.geteuid() != 0:
        p.error("requires root and loop mounts")
    parent, cli = (x.resolve(strict=True) for x in (a.image_parent, a.cli))
    zstd = a.zstd.resolve(strict=True) if a.zstd else None
    print(json.dumps({"decoder": decoder_version(zstd)}), flush=True)
    cases = [("HATCHZIP_INPLACE_CRASH", f"{x}:1", False) for x in POINTS]
    cases += [("HATCHZIP_INPLACE_CRASH", f"{x}:{i}", False) for x in FRAMES for i in (1, 2)]
    cases += [("HATCHZIP_INPLACE_CRASH", f"{x}:1", True) for x in RESUME]
    cases += [("HATCHZIP_STEP_CRASH", f"{x}@{i}", False) for x in STEPS for i in (1, 3)]
    original = random.Random(858).randbytes(3 * FRAME + 7)
    with private_root(parent) as root:
        os.chmod(root, 0o711)
        image, copy, mount = root / "original.img", root / "copy.img", root / "mount"
        mount.mkdir(mode=0o755)
        mounted = False
        try:
            for knob, value, recovery in cases:
                with image.open("wb") as f:
                    f.truncate(512 * 1024 * 1024)
                run(["mkfs.ext4", "-q", "-F", "-m", "0", "-E", "nodiscard,lazy_itable_init=0,lazy_journal_init=0", image])
                run(["mount", "-o", "loop,nosuid,nodev,noatime,commit=600", image, mount])
                mounted = True
                lab = mount / "lab"
                lab.mkdir()
                os.chown(lab, 65534, 65534)
                state = lab / "state"
                state.mkdir()
                (lab / "hatchzip-inplace-lab").touch()
                os.chown(state, 65534, 65534)
                source = lab / "input.bin"
                source.write_bytes(original)
                os.chown(source, 65534, 65534)
                with source.open("rb") as f:
                    os.fsync(f.fileno())
                for directory in (state, lab, mount):
                    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
                    try:
                        os.fsync(fd)
                    finally:
                        os.close(fd)
                env = {k: v for k, v in os.environ.items() if not k.startswith("HATCHZIP_")}
                env.update(HATCHZIP_INPLACE_LAB=str(lab), HATCHZIP_STATE_DIR=str(state), HATCHZIP_INPLACE_FRAME=str(FRAME))
                cmd = [cli, "pack", source, "--format", "zst", "--remove-sources", "--yes", "--keep-free", "0"]

                def child(args, variables):
                    return subprocess.run(["setpriv", "--reuid=65534", "--regid=65534", "--clear-groups", *map(str, args)], env=variables, capture_output=True)

                if recovery:
                    prep = child(cmd, dict(env, HATCHZIP_INPLACE_CRASH="mid-frame:2"))
                    if b"INPLACE_CRASH mid-frame:2" not in prep.stderr:
                        raise RuntimeError(f"preparation did not crash: {prep.stderr!r}")
                stopped = child(cmd + (["--resume"] if recovery else []), dict(env, **{knob: value}))
                marker = ("STEP_CRASH " if knob == "HATCHZIP_STEP_CRASH" else "INPLACE_CRASH ") + value
                if stopped.returncode == 0 or marker.encode() not in stopped.stderr:
                    raise RuntimeError(f"missing abort {marker}: {stopped.stderr!r}")
                run(["cp", "--sparse=always", "--", image, copy])
                run(["umount", "--", mount])
                mounted = False
                run(["mount", "-o", "loop,nosuid,nodev,noatime,commit=600", copy, mount])
                mounted = True
                record = state / "inplace.json"
                work = lab / "input.bin.hatchzip-inplace-source"
                part = lab / "input.bin.zst.hatchzip-inplace-part"
                final = lab / "input.bin.zst"
                if record.exists():
                    obj = json.loads(record.read_bytes())
                    state_obj = obj.get("state", obj)
                    committed, frames = state_obj["committed"], state_obj["frames"]
                    archive = part if part.exists() else final
                    if committed:
                        decoded = decode_bytes(archive.read_bytes()[:committed], zstd)
                    else:
                        decoded = b""
                    length = min(frames * FRAME, len(original))
                    if decoded != original[:length]:
                        raise RuntimeError(f"committed prefix lost at {value}")
                    remaining = work if work.exists() else source
                    if remaining.exists():
                        if remaining.read_bytes()[length:] != original[length:]:
                            raise RuntimeError(f"source suffix lost at {value}")
                    elif not state_obj["published"] or archive != final or length != len(original):
                        raise RuntimeError(f"source missing before publication at {value}")
                    result = child(cmd + ["--resume"], env)
                elif source.exists():
                    if source.read_bytes() != original:
                        raise RuntimeError(f"source lost at {value}")
                    result = child(cmd, env)
                else:
                    result = None
                if result is not None and result.returncode:
                    raise RuntimeError(f"resume failed at {value}: {result.stderr!r}")
                decoded = decode_bytes(final.read_bytes(), zstd)
                if decoded != original:
                    raise RuntimeError(f"final data mismatch at {value}")
                extracted = child([cli, "extract", final, "--yes", "--keep-free", "0", "-o", lab / "out"], env)
                if extracted.returncode or (lab / "out" / "input.bin").read_bytes() != original:
                    raise RuntimeError(f"extract failed at {value}: {extracted.stderr!r}")
                run(["umount", "--", mount])
                mounted = False
                copy.unlink()
                image.unlink()
                print(json.dumps({"point": value, "result": "recovered"}), flush=True)
        finally:
            if mounted:
                run(["umount", "--", mount])


if __name__ == "__main__":
    main()
