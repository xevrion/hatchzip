"""Which files just written look shared on APFS, what a volume flush does to them, and unaligned growth."""
import sys
sys.argv.append("none")
src = open(__file__.replace("held.py", "finish.py")).read()
exec(src[:src.index("part = sys.argv[1]")])

def both(fd):
    ask = Attrs(5, 0, 0x80000000, 0, 0, 0x400, 0x8 | 0x200)
    buf = ctypes.create_string_buffer(64)
    if libc.fgetattrlist(fd, ctypes.byref(ask), buf, ctypes.c_size_t(48), ctypes.c_ulong(0x20)) != 0:
        return os.strerror(ctypes.get_errno())
    return struct.unpack_from("=qqQ", buf, 24)

def held(d):
    for size, n in [(3000, 3000), (30_000, 1500), (300_000, 300), (3_000_000, 60)]:
        for name in ["nothing", "each", "fsync_volume_np(WAIT)", "sync_volume_np(0)", "F_FULLFSYNC of the folder"]:
            root = tempfile.mkdtemp(dir=d)
            data = os.urandom(size)
            fds = []
            for i in range(n):
                with open(f"{root}/{i}", "wb") as f:
                    f.write(data)
            before = free(d)
            t = time.time(); needed = 0; first = None; r = None
            rfd = os.open(root, os.O_RDONLY)
            if name.startswith("fsync_volume"):
                r = libc.fsync_volume_np(rfd, 2)
            elif name.startswith("sync_volume"):
                r = libc.fsync_volume_np(rfd, 0)
            elif name.startswith("F_FULL"):
                fcntl.fcntl(rfd, F_FULLFSYNC)
            flush = time.time() - t
            os.close(rfd)
            after = free(d)
            t = time.time()
            for i in range(n):
                fd = os.open(f"{root}/{i}", os.O_RDONLY)
                got = both(fd)
                first = first or got
                if got[0] != got[1]:
                    needed += 1
                    if name == "each":
                        os.fsync(fd)
                os.close(fd)
            say(f"{n} x {size}, {name}: flush {flush:.3f} s (returned {r}), asking {time.time()-t:.3f} s, looked shared {needed}, first (allocated, private, flags) {first}, free space fell by {before-after}")
            subprocess.run(["rm", "-rf", root])

def unaligned(d):
    p = os.path.join(d, "f")
    for size in [100 * MIB + 87, 100 * MIB + 4095, 100 * MIB]:
        for grow in [1, 4096, MIB]:
            fd = new(p); fill(fd, size, 10); a = over(fd); t = trim(fd, grow); b = over(fd); os.fsync(fd)
            say(f"{size} grown by {grow}: {a} -> {b}, {over(fd)} after fsync, {t} ms"); os.close(fd); os.unlink(p)

tmp = tempfile.mkdtemp()
held(tmp)
unaligned(tmp)
