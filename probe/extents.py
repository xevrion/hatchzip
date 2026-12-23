"""Data and holes of a file, its allocation, and the physical extents (F_LOG2PHYS_EXT)."""
import ctypes, fcntl, os, struct, sys

fd = os.open(sys.argv[1], os.O_RDONLY)
s = os.fstat(fd)
print("size", s.st_size, "allocated", s.st_blocks * 512)
pos = 0
while pos < s.st_size:
    try:
        d = os.lseek(fd, pos, 4)
    except OSError:
        print("hole", pos, "to end")
        break
    if d > pos:
        print("hole", pos, d, d - pos)
    h = os.lseek(fd, d, 3)
    print("data", d, h, h - d)
    pos = h
F_LOG2PHYS_EXT = 65
pos, total = 0, 0
while pos < s.st_size + (64 << 20):
    buf = struct.pack("=Iqq", 0, 1 << 40, pos)
    try:
        r = fcntl.fcntl(fd, F_LOG2PHYS_EXT, buf)
    except OSError as e:
        if pos >= s.st_size:
            break
        pos += 4096
        continue
    _, n, dev = struct.unpack("=Iqq", r)
    if n <= 0:
        break
    print("extent", pos, pos + n, n, "at", dev)
    if dev >= 0:
        total += n
    pos += n
print("extents total", total)
