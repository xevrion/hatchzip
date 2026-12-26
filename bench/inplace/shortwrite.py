"""Exercise a real kernel file-size limit in a new private Linux lab."""
import argparse
import os
from pathlib import Path
import random
import resource
import signal
import subprocess
import sys
import tempfile
import shutil

from powercut import private_root, run


def full_filesystem(cli, parent):
    if os.geteuid() != 0:
        raise RuntimeError("ENOSPC experiment requires root")
    with private_root(parent) as root:
        os.chmod(root, 0o711)
        image, mount = root / "image", root / "mount"
        mount.mkdir()
        with image.open("xb") as f:
            f.truncate(128 * 1024 * 1024)
        run(["mkfs.ext4", "-q", "-F", "-m", "0", image])
        mounted = False
        try:
            run(["mount", "-o", "loop,nosuid,nodev", image, mount])
            mounted = True
            lab = mount / "lab"
            lab.mkdir()
            os.chown(lab, 65534, 65534)
            state = lab / "state"
            state.mkdir()
            (lab / "hatchzip-inplace-lab").touch()
            os.chown(state, 65534, 65534)
            source = lab / "input.bin"
            expected = random.Random(19).randbytes(3 * 1024 * 1024 + 7)
            source.write_bytes(expected)
            os.chown(source, 65534, 65534)
            env = {k: v for k, v in os.environ.items() if not k.startswith("HATCHZIP_")}
            env.update(HATCHZIP_INPLACE_LAB=str(lab), HATCHZIP_STATE_DIR=str(state), HATCHZIP_INPLACE_FRAME="1048576", HATCHZIP_FREE="1000000000")
            cmd = ["setpriv", "--reuid=65534", "--regid=65534", "--clear-groups", str(cli), "pack", str(source), "--format", "zst", "--remove-sources", "--yes", "--keep-free", "0"]
            stopped = subprocess.run(cmd, env=dict(env, HATCHZIP_INPLACE_CRASH="after-setup:1"), capture_output=True)
            if b"INPLACE_CRASH after-setup:1" not in stopped.stderr:
                raise RuntimeError(f"setup did not stop: {stopped.stderr!r}")
            filler = lab / "filler"
            with filler.open("xb") as f:
                reserve = shutil.disk_usage(lab).free - 500_000
                if reserve <= 0:
                    raise RuntimeError("unexpected image free space")
                os.posix_fallocate(f.fileno(), 0, reserve)
                os.fsync(f.fileno())
            failed = subprocess.run(cmd + ["--resume"], env=env, capture_output=True)
            if failed.returncode == 0 or b"panicked" in failed.stderr or b"no space left" not in failed.stderr.lower():
                raise RuntimeError(f"expected ENOSPC: {failed.stderr!r}")
            filler.unlink()
            run(cmd + ["--resume"], env=env)
            archive = lab / "input.bin.zst"
            run(["setpriv", "--reuid=65534", "--regid=65534", "--clear-groups", cli, "extract", archive, "--yes", "--keep-free", "0", "-o", lab / "out"], env=env)
            if (lab / "out" / source.name).read_bytes() != expected:
                raise RuntimeError("ENOSPC restored bytes differ")
            run(["umount", "--", mount])
            mounted = False
            image.unlink()
            print("ENOSPC recovery verified")
        finally:
            if mounted:
                run(["umount", "--", mount])


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--cli", type=Path, required=True)
    p.add_argument("--scratch-parent", type=Path, required=True)
    p.add_argument("--image-parent", type=Path, required=True)
    a = p.parse_args()
    if not sys.platform.startswith("linux"):
        p.error("requires Linux")
    cli = a.cli.resolve(strict=True)
    parent = a.scratch_parent.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="hatchzip-shortwrite-", dir=parent) as tmp:
        lab = Path(tmp).resolve()
        state = lab / "state"
        state.mkdir()
        (lab / "hatchzip-inplace-lab").touch()
        source = lab / "input.bin"
        expected = random.Random(18).randbytes(3 * 1024 * 1024 + 7)
        source.write_bytes(expected)
        env = {k: v for k, v in os.environ.items() if not k.startswith("HATCHZIP_")}
        env.update(HATCHZIP_INPLACE_LAB=str(lab), HATCHZIP_STATE_DIR=str(state), HATCHZIP_INPLACE_FRAME="1048576")
        cmd = [str(cli), "pack", str(source), "--format", "zst", "--remove-sources", "--yes", "--keep-free", "0"]

        # Above the 1 MiB release probe, so the short write lands in the second
        # frame, after the first was released.
        cap = 1_300_000

        def limit():
            signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
            resource.setrlimit(resource.RLIMIT_FSIZE, (cap, cap))

        failed = subprocess.run(cmd, env=env, capture_output=True, preexec_fn=limit)
        if failed.returncode == 0 or b"panicked" in failed.stderr or b"file too large" not in failed.stderr.lower():
            raise RuntimeError(f"expected EFBIG, got {failed.returncode}: {failed.stderr!r}")
        part = lab / "input.bin.zst.hatchzip-inplace-part"
        if not part.is_file() or part.stat().st_size != cap:
            raise RuntimeError("the write was not cut short in the second frame")
        subprocess.run(cmd + ["--resume"], env=env, check=True)
        archive = lab / "input.bin.zst"
        subprocess.run([str(cli), "extract", str(archive), "--yes", "--keep-free", "0", "-o", str(lab / "out")], env=env, check=True)
        if (lab / "out" / source.name).read_bytes() != expected:
            raise RuntimeError("restored bytes differ")
        print("EFBIG recovery verified")
    full_filesystem(cli, a.image_parent.resolve(strict=True))


if __name__ == "__main__":
    main()
