"""When APFS keeps blocks past the end of a finished file, and what gives them back."""
import fcntl, os, struct, subprocess, sys, tempfile, time

MIB = 1 << 20
F_PREALLOCATE, F_NOCACHE, F_FULLFSYNC, F_PUNCHHOLE = 42, 48, 51, 99
F_BARRIERFSYNC, F_LOG2PHYS_EXT = 85, 65

def over(fd):
    s = os.fstat(fd)
    return s.st_blocks * 512 - (s.st_size + 4095) // 4096 * 4096

def prealloc(fd, n, flags):
    # fstore_t: flags, posmode, offset, length, bytesalloc
    try:
        r = fcntl.fcntl(fd, F_PREALLOCATE, struct.pack("=Iiqqq", flags, 3, 0, n, 0))
        return struct.unpack("=Iiqqq", r)[4]
    except OSError as e:
        return str(e)

def punch(fd, at, n):
    try:
        fcntl.fcntl(fd, F_PUNCHHOLE, struct.pack("=IIqq", 0, 0, at, n))
        return "ok"
    except OSError as e:
        return str(e)

def write(path, size, how, before=None):
    fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_TRUNC, 0o644)
    if before == "ftruncate":
        os.ftruncate(fd, size)
    elif before == "prealloc":
        prealloc(fd, size, 0)
    elif before == "prealloc-all":
        prealloc(fd, size, 4)
    if how == "nocache":
        fcntl.fcntl(fd, F_NOCACHE, 1)
    left, n = size, 0
    block = os.urandom(MIB)
    while left:
        k = min(left, MIB)
        os.write(fd, block[:k])
        left -= k
        n += 1
        if how.startswith("sleep"):
            time.sleep(int(how[5:]) / 1000)
        elif how.startswith("fsync") and n % int(how[5:]) == 0:
            os.fsync(fd)
    os.fsync(fd)
    return fd

def up_back(fd, size):
    os.ftruncate(fd, size + 64 * MIB); os.ftruncate(fd, size)

def up_punch_back(fd, size):
    end = (size + 4095) // 4096 * 4096
    os.ftruncate(fd, end + 64 * MIB); r = punch(fd, end, 64 * MIB); os.ftruncate(fd, size)
    return r

def punch_past(fd, size):
    return punch(fd, (size + 4095) // 4096 * 4096, 64 * MIB)

def tail_again(fd, size, sync=False):
    at = (size - 1) // 4096 * 4096
    tail = os.pread(fd, size - at, at)
    os.ftruncate(fd, at)
    if sync:
        os.fsync(fd)
    os.pwrite(fd, tail, at)

TRIMS = {
    "same-size ftruncate": lambda fd, n: os.ftruncate(fd, n),
    "ftruncate up and back": up_back,
    "punch past the end": punch_past,
    "up, punch, back": up_punch_back,
    "drop and rewrite last block": tail_again,
    "the same with fsync between": lambda fd, n: tail_again(fd, n, True),
}

def run(d, label):
    print(f"#### {label}")
    p = os.path.join(d, "f")
    hows = ["plain", "sleep10", "sleep50", "fsync1", "fsync4", "fsync16", "nocache"]
    print("over-allocation in KiB after fsync, by how it was written", hows)
    for size in [87, MIB // 2, MIB + 87, 4 * MIB, 10 * MIB + 87, 30 * MIB, 60 * MIB, 100 * MIB, 200 * MIB]:
        row = []
        for how in hows:
            if size > 100 * MIB and how == "sleep50":
                row.append("-"); continue
            fd = write(p, size, how)
            row.append(over(fd) // 1024)
            os.close(fd); os.unlink(p)
        print(f"  {size:>10}", row, flush=True)
    # The shortest way that shows it, for the rest.
    for how, size in [("fsync4", 100 * MIB), ("fsync1", 100 * MIB), ("sleep10", 100 * MIB), ("nocache", 100 * MIB + 87), ("fsync1", 9 * MIB + 87)]:
        print(f"-- {how} {size}")
        for name, trim in TRIMS.items():
            fd = write(p, size, how)
            was = over(fd)
            r = trim(fd, size)
            now = over(fd)
            os.fsync(fd)
            print(f"  {name}: {was//1024} KiB, {now//1024} after, {over(fd)//1024} after fsync {r or ''}", flush=True)
            os.close(fd); os.unlink(p)
        for before in ["ftruncate", "prealloc", "prealloc-all"]:
            fd = write(p, size, how, before)
            print(f"  written after {before}: {over(fd)//1024} KiB")
            os.close(fd); os.unlink(p)
        fd = write(p, size, how); os.close(fd)
        fd = os.open(p, os.O_RDWR); print(f"  closed and opened again: {over(fd)//1024} KiB"); os.close(fd)
        if size == 100 * MIB and how == "fsync4":
            print(subprocess.run([sys.executable, os.path.join(os.path.dirname(__file__), "extents.py"), p], capture_output=True, text=True).stdout)
        os.unlink(p)

tmp = tempfile.mkdtemp()
run(tmp, "the runner's disk")
img, mnt = tmp + "/d.sparseimage", tmp + "/mnt"
os.mkdir(mnt)
for a in (["create", "-size", "3g", "-type", "SPARSE", "-fs", "APFS", "-volname", "hzslack", img], ["attach", "-nobrowse", "-mountpoint", mnt, img]):
    subprocess.run(["hdiutil", *a], check=True, capture_output=True)
run(mnt, "a disk image")
subprocess.run(["hdiutil", "detach", "-force", mnt])
