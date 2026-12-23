"""The body of a_kept_tar_gz_finishes_on_exactly_the_planned_space, sampled."""
import json, os, shutil, subprocess, sys, tempfile, time

exe, seconds = sys.argv[1], float(sys.argv[2])
here = os.path.dirname(os.path.abspath(__file__))
MB = 1e6

def sh(*a, **k):
    return subprocess.run(a, check=True, capture_output=True, text=True, **k)

def free(m):
    v = os.statvfs(m)
    return v.f_bavail * v.f_frsize

def hdi(*a):
    for i in range(5):
        r = subprocess.run(["hdiutil", *a], capture_output=True, text=True)
        if r.returncode == 0:
            return
        time.sleep(2)
    raise SystemExit(r.stderr)

env = dict(os.environ, HATCHZIP_STATE_DIR=tempfile.mkdtemp())
base = tempfile.mkdtemp()
src = os.path.join(base, "src")
os.makedirs(src + "/t")
for i in range(3):
    with open(f"{src}/t/f{i}.bin", "wb") as f:
        for _ in range(100):
            f.write(os.urandom(1 << 20))
gz = os.path.join(base, "t.tar.gz")
sh("sh", "-c", 'tar -C "$1" -cf - t | gzip -1 > "$2"', "sh", src, gz)
shutil.rmtree(src)

start, n = time.time(), 0
while time.time() - start < seconds:
    n += 1
    tmp = tempfile.mkdtemp()
    img, mnt = tmp + "/disk.sparseimage", tmp + "/mnt"
    os.mkdir(mnt)
    hdi("create", "-size", "3g", "-type", "SPARSE", "-fs", "APFS", "-volname", "hz715", img)
    hdi("attach", "-nobrowse", "-mountpoint", mnt, img)
    open(mnt + "/.metadata_never_index", "w").close()
    log, stop = tmp + "/log", tmp + "/stop"
    root = subprocess.Popen(["sudo", "python3", here + "/sampler.py", mnt, log, stop])
    ar = mnt + "/t.tar.gz"
    # As fs::copy does it: fcopyfile.
    sh("cp", gz, ar)
    t_copied, f_copied = time.time(), free(mnt)
    r = subprocess.run([exe, "check", "--json", "--keep-archive", ar], capture_output=True, text=True, env=env)
    needed = json.loads(r.stdout)["archives"][0]["space_plan"]["needed_bytes"]
    f0, t0 = free(mnt), time.time()
    r = subprocess.run([exe, "extract", "-y", "-q", "--keep-archive", ar, "-o", mnt + "/out",
                        "--keep-free", str(f0 - needed)], capture_output=True, text=True, env=env)
    t1 = time.time()
    f1 = free(mnt)
    time.sleep(1.5)
    f2 = free(mnt)
    open(stop, "w").close()
    root.wait()
    rows = [json.loads(l) for l in open(log)]
    base_row = min(rows, key=lambda x: abs(x[0] - t0))
    def cost(row):
        """What the volume lost since t0, split into output, archive, system files and unexplained."""
        out = arch = system = extra = 0
        for p, (size, blocks) in row[3].items():
            was = base_row[3].get(p, (0, 0))[1]
            if p.startswith("out") or "hatchzip" in p:
                out += blocks - was
                extra += blocks - min(blocks, (size + 4095) // 4096 * 4096)
            elif p == "t.tar.gz":
                arch += blocks - was
            else:
                system += blocks - was
        lost = f0 - row[1]
        return lost, out, extra, arch, system, lost - out - arch - system
    print(f"== run {n} exit {r.returncode} in {t1-t0:.1f}s needed {needed/MB:.1f} "
          f"free: copied {f_copied/MB:.1f} at start {f0/MB:.1f} after {f1/MB:.1f} settled {f2/MB:.1f}", flush=True)
    arsize, arblocks = base_row[3].get("t.tar.gz", (0, 0))
    print(f"   archive size {arsize} blocks {arblocks} over {arblocks-arsize}")
    during = [x for x in rows if t0 <= x[0] <= t1]
    if during:
        for name, k in [("extra in output", 2), ("archive grew", 3), ("system files", 4), ("unexplained", 5)]:
            worst = max(during, key=lambda x: cost(x)[k])
            c = [f"{v/MB:.2f}" for v in cost(worst)]
            print(f"   worst {name}: {c[k]} MB at +{worst[0]-t0:.2f}s  lost/out/extra/arch/system/unexplained {c}")
        last = during[-1]
        print("   at the end:", [f"{v/MB:.2f}" for v in cost(last)])
    last = during[-1] if during else rows[-1]
    print("   files:", {p: b for p, (s, b) in sorted(last[3].items(), key=lambda x: -x[1][1])[:14]})
    if r.returncode:
        print("   " + r.stderr.replace("\n", "\n   "))
        prev = None
        for x in during[:: max(1, len(during) // 60)]:
            c = [f"{v/MB:7.2f}" for v in cost(x)]
            print(f"   +{x[0]-t0:6.2f}s", *c)
    subprocess.run(["hdiutil", "detach", "-force", mnt], capture_output=True)
    shutil.rmtree(tmp, ignore_errors=True)
