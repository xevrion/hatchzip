"""Giving APFS's extra blocks back where a file is finished, and flushing a volume once."""
import ctypes, fcntl, os, struct, subprocess, sys, tempfile, threading, time

MIB = 1 << 20
F_FULLFSYNC = 51
libc = ctypes.CDLL(None, use_errno=True)

def over(fd):
    s = os.fstat(fd)
    return (s.st_blocks * 512 - (s.st_size + 4095) // 4096 * 4096) // 1024

def new(p):
    return os.open(p, os.O_RDWR | os.O_CREAT | os.O_TRUNC, 0o644)

BLOCK = os.urandom(MIB)
def fill(fd, size, ms):
    left = size
    while left:
        k = min(left, MIB)
        os.write(fd, BLOCK[:k])
        left -= k
        if ms:
            time.sleep(ms / 1000)

def trim(fd, grow=64 * MIB):
    n = os.fstat(fd).st_size
    t = time.time()
    os.ftruncate(fd, n + grow); os.ftruncate(fd, n)
    return round((time.time() - t) * 1000, 2)

def free(d):
    v = os.statvfs(d)
    return v.f_bavail * v.f_frsize

def run(d, label):
    print(f"#### {label}")
    p = os.path.join(d, "f")
    print("-- trimmed as it is finished, before any fsync: KiB over at the end, after the trim, after 0.5 s, after fsync, ms the trim took")
    for size in [10 * MIB + 87, 30 * MIB, 60 * MIB, 100 * MIB, 100 * MIB + 87, 200 * MIB]:
        for ms in [3, 10, 30]:
            if size * ms > 3000 * MIB:
                continue
            rows = []
            for _ in range(3):
                fd = new(p); fill(fd, size, ms)
                a = over(fd); t = trim(fd); b = over(fd); time.sleep(0.5); c = over(fd); os.fsync(fd)
                rows.append((a, b, c, over(fd), t)); os.close(fd); os.unlink(p)
            print(f"  {size:>10} pause {ms:>2}: {rows}", flush=True)
    print("-- and left alone: KiB over after fsync")
    for size in [10 * MIB + 87, 30 * MIB, 60 * MIB, 100 * MIB]:
        for ms in [3, 10, 30]:
            rows = []
            for _ in range(3):
                fd = new(p); fill(fd, size, ms); os.fsync(fd)
                rows.append(over(fd)); os.close(fd); os.unlink(p)
            print(f"  {size:>10} pause {ms:>2}: {rows}", flush=True)
    print("-- how far it has to grow: KiB over before and after")
    for grow in [1, 4096, MIB, 8 * MIB, 16 * MIB, 32 * MIB, 64 * MIB]:
        fd = new(p); fill(fd, 100 * MIB, 10); os.fsync(fd)
        a = over(fd); trim(fd, grow); print(f"  by {grow}: {a} -> {over(fd)}", flush=True)
        os.close(fd); os.unlink(p)
    print("-- a point in the middle: 56 MiB, fsync, trim, 44 MiB more, trim, fsync")
    for _ in range(3):
        fd = new(p); fill(fd, 56 * MIB, 10); os.fsync(fd); a = over(fd); trim(fd); b = over(fd)
        fill(fd, 44 * MIB, 10); c = over(fd); trim(fd); os.fsync(fd)
        print("  ", a, b, c, over(fd)); os.close(fd); os.unlink(p)
    print("-- free space: KiB missing beyond the file's size after fsync, after the trim, after another fsync, after F_FULLFSYNC, after 1 s")
    for _ in range(3):
        f0 = free(d); fd = new(p); fill(fd, 100 * MIB, 10); os.fsync(fd)
        miss = lambda: (f0 - free(d) - 100 * MIB) // 1024
        a = miss(); trim(fd); b = miss(); os.fsync(fd); c = miss(); fcntl.fcntl(fd, F_FULLFSYNC); e = miss(); time.sleep(1)
        print("  ", a, b, c, e, miss()); os.close(fd); os.unlink(p); time.sleep(0.5)
    print("-- 6 files of 60 MiB at once, 5 ms pauses: KiB over at the end, after trim, after fsync")
    out = []
    def one(i):
        q = p + str(i); fd = new(q); fill(fd, 60 * MIB, 5); a = over(fd); trim(fd); b = over(fd); os.fsync(fd)
        out.append((a, b, over(fd))); os.close(fd); os.unlink(q)
    ts = [threading.Thread(target=one, args=(i,)) for i in range(6)]
    [t.start() for t in ts]; [t.join() for t in ts]
    print("  ", out, flush=True)

class Attrs(ctypes.Structure):
    _fields_ = [("count", ctypes.c_uint16), ("res", ctypes.c_uint16)] + [(n, ctypes.c_uint32) for n in ("common", "vol", "dir", "file", "fork")]

def shared(fd):
    ask = Attrs(5, 0, 0x80000000, 0, 0, 0x400, 0x8 | 0x200)
    buf = ctypes.create_string_buffer(64)
    if libc.fgetattrlist(fd, ctypes.byref(ask), buf, ctypes.c_size_t(48), ctypes.c_ulong(0x20)) != 0:
        return str(os.strerror(ctypes.get_errno()))
    alloc, private = struct.unpack_from("=qq", buf, 24)
    return alloc - private

def small(d, n=5000):
    print(f"#### {n} files of 3 KB just written: how many look shared, bytes free")
    def ask(root):
        t = time.time(); c = 0
        for i in range(n):
            fd = os.open(f"{root}/{i//500}/{i}", os.O_RDONLY); s = shared(fd); os.close(fd)
            if s != 0:
                c += 1
        return c, round(time.time() - t, 2)
    def each(root):
        t = time.time()
        for i in range(n):
            fd = os.open(f"{root}/{i//500}/{i}", os.O_RDONLY)
            if shared(fd):
                os.fsync(fd)
            os.close(fd)
        return round(time.time() - t, 2)
    def vol(flags):
        def f(root):
            fd = os.open(root, os.O_RDONLY); r = libc.fsync_volume_np(fd, flags); e = ctypes.get_errno(); os.close(fd)
            return r and os.strerror(e)
        return f
    def full(root):
        fd = os.open(root, os.O_RDONLY); fcntl.fcntl(fd, F_FULLFSYNC); os.close(fd)
    hows = [("nothing", lambda r: None), ("fsync of each", each), ("fsync_volume_np(WAIT)", vol(2)), ("fsync_volume_np(FULL|WAIT)", vol(3)), ("fsync_volume_np(0)", vol(0)), ("F_FULLFSYNC of the folder", full), ("sync()", lambda r: os.sync())]
    for k, (name, how) in enumerate(hows):
        root = f"{d}/s{k}"
        for i in range(n):
            if i % 500 == 0:
                os.makedirs(f"{root}/{i//500}")
            with open(f"{root}/{i//500}/{i}", "wb") as f:
                f.write(BLOCK[i:i + 3000])
        before = free(d); t = time.time(); r = how(root); took = round(time.time() - t, 2)
        after = free(d)
        print(f"  {name}: {took} s, returned {r}; looked shared after it, and seconds to ask: {ask(root)}; free space fell by {before-after}", flush=True)

tmp = tempfile.mkdtemp()
run(tmp, "the runner's disk")
img, mnt = tmp + "/d.sparseimage", tmp + "/mnt"
os.mkdir(mnt)
for a in (["create", "-size", "3g", "-type", "SPARSE", "-fs", "APFS", "-volname", "hzslack", img], ["attach", "-nobrowse", "-mountpoint", mnt, img]):
    subprocess.run(["hdiutil", *a], check=True, capture_output=True)
small(mnt)
small(tmp)
run(mnt, "a disk image")
subprocess.run(["hdiutil", "detach", "-force", mnt])
