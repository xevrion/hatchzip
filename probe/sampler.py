"""Root sampler: every 50 ms, free space of a volume and the allocation of every file on it."""
import json, os, sys, time

mnt, log, stop = sys.argv[1:4]
with open(log, "w") as f:
    while not os.path.exists(stop):
        v = os.statvfs(mnt)
        files = {}
        for d, ds, fs in os.walk(mnt):
            for n in fs + ds:
                p = os.path.join(d, n)
                try:
                    s = os.lstat(p)
                except OSError:
                    continue
                if s.st_blocks:
                    files[os.path.relpath(p, mnt)] = (s.st_size, s.st_blocks * 512)
        v2 = os.statvfs(mnt)
        f.write(json.dumps([time.time(), v.f_bavail * v.f_frsize, v2.f_bavail * v2.f_frsize, files]) + "\n")
        f.flush()
        time.sleep(0.05)
