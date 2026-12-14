#!/usr/bin/env python3
"""Extraction benchmark for HatchZip against the system's own tools (macOS).

  python3 bench/bench.py gen    WORK            # test data, about 2 GiB plus a 1 GiB image
  python3 bench/bench.py pack   WORK            # the archives, from the test data
  python3 bench/bench.py run    WORK HATCHZIP   # 3 cold runs of every tool on every archive
  python3 bench/bench.py report WORK [FILE]     # Markdown tables from WORK/results.jsonl

Each run copies one archive into an APFS disk image, detaches and attaches the
image so nothing of it is in the page cache, then runs one command in the image
with a thread reading the volume's free space (statvfs, as df does) every 100 ms.
The image holds nothing else, so its free space moves only with the run.
Standard library only. See docs/benchmarks.md.
"""

import hashlib
import json
import os
import random
import resource
import shutil
import statistics
import subprocess
import sys
import threading
import time

MIB = 1 << 20
SEED = 20261212


# ---------------------------------------------------------------- data

def make_corpus(rng, size):
    """Word salad with some code-like lines: compresses like real text and source."""
    syll = ["ka", "to", "ri", "en", "su", "mo", "la", "pe", "di", "na", "ve", "or",
            "th", "an", "is", "st", "re", "co", "de", "un"]
    words = ["".join(rng.choice(syll) for _ in range(rng.randint(1, 4))) for _ in range(3000)]
    out, n = [], 0
    while n < size:
        if rng.random() < 0.3:
            line = "    let %s = %s(%s, %d);\n" % (rng.choice(words), rng.choice(words),
                                                  rng.choice(words), rng.randint(0, 9999))
        else:
            line = " ".join(rng.choice(words) for _ in range(rng.randint(4, 16))).capitalize() + ".\n"
        out.append(line)
        n += len(line)
    return "".join(out).encode()


def write_disk_image(path, size, rng, corpus):
    """A VM-disk-like file: 1 MiB blocks, mostly zeros, the rest text or random."""
    zeros = bytes(MIB)
    with open(path, "wb") as f:
        for _ in range(size // MIB):
            r = rng.random()
            if r < 0.55:
                f.write(zeros)
            elif r < 0.80:
                off = rng.randrange(len(corpus) - MIB)
                f.write(corpus[off:off + MIB])
            else:
                f.write(os.urandom(MIB))


# Shrinks the test data: file counts and the large files' sizes are multiplied by it.
# SCALE=0.2 gives a tree of about 460 MB and a 205 MiB image, for quick comparisons.
SCALE = float(os.environ.get("SCALE", 1))


def gen(work):
    rng = random.Random(SEED)
    tree = os.path.join(work, "data", "tree")
    if os.path.exists(tree):
        sys.exit(f"{tree} exists; remove it first")
    corpus = make_corpus(rng, 16 * MIB)
    # Many small files: text and source, 64 B to 256 KiB, log-uniform, in nested folders.
    for i in range(round(14000 * SCALE)):
        d = os.path.join(tree, "docs", f"d{i % 40:02d}", f"s{(i // 40) % 25:02d}")
        os.makedirs(d, exist_ok=True)
        size = int(2 ** rng.uniform(6, 18))
        off = rng.randrange(len(corpus) - size)
        with open(os.path.join(d, f"f{i:05d}.txt"), "wb") as f:
            f.write(corpus[off:off + size])
    # Already compressed media: random bytes. 150 photos of 1 to 4 MiB, 3 videos of 256 MiB.
    os.makedirs(os.path.join(tree, "photos"))
    for i in range(round(150 * SCALE)):
        with open(os.path.join(tree, "photos", f"img{i:03d}.jpg"), "wb") as f:
            f.write(os.urandom(rng.randint(1 * MIB, 4 * MIB)))
    os.makedirs(os.path.join(tree, "videos"))
    for i in range(3):
        with open(os.path.join(tree, "videos", f"clip{i}.mp4"), "wb") as f:
            for _ in range(round(256 * SCALE)):
                f.write(os.urandom(MIB))
    os.makedirs(os.path.join(tree, "vm"))
    write_disk_image(os.path.join(tree, "vm", "disk.img"), round(640 * SCALE) * MIB, rng, corpus)
    # The single stream: a 1 GiB disk image.
    write_disk_image(os.path.join(work, "data", "disk.img"), round(1024 * SCALE) * MIB, rng, corpus)
    data = os.path.join(work, "data")
    manifest = {"tree": listing(data, "tree"), "img": listing(data, "disk.img")}
    json.dump(manifest, open(os.path.join(data, "manifest.json"), "w"))
    t = manifest["tree"]
    sizes = [v[0] for v in t.values() if isinstance(v[0], int)]
    print(f"tree: {len(sizes)} files, {sum(sizes) / MIB:.0f} MiB")


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while b := f.read(MIB):
            h.update(b)
    return h.hexdigest()


def listing(base, top):
    """{path relative to base: [size, sha256]} for every file under base/top (or the file
    itself), with folders and other entries listed as [kind, None], so a misplaced, missing,
    extra or changed file makes two listings differ."""
    out = {}
    root = os.path.join(base, top)
    if os.path.isfile(root):
        return {top: [os.path.getsize(root), sha256(root)]}
    for dp, dns, fns in os.walk(root):
        for n in dns + fns:
            p = os.path.join(dp, n)
            rel = os.path.relpath(p, base)
            if os.path.islink(p) or not (os.path.isfile(p) or os.path.isdir(p)):
                out[rel] = ["other", None]
            elif os.path.isfile(p):
                out[rel] = [os.path.getsize(p), sha256(p)]
            else:
                out[rel] = ["dir", None]
    return out


# ---------------------------------------------------------------- archives

ARCHIVES = ["tree.zip", "tree.7z", "tree.tar.zst", "tree-pzstd.tar.zst", "tree.tar.xz", "tree.tar.gz", "disk.img.xz"]


def sh(cmd, cwd=None):
    print("+", cmd, flush=True)
    subprocess.run(cmd, shell=True, check=True, cwd=cwd,
                   env=dict(os.environ, COPYFILE_DISABLE="1"))


def pack(work, only=None):
    data, arc = os.path.join(work, "data"), os.path.join(work, "archives")
    os.makedirs(arc, exist_ok=True)
    tar = "bsdtar --no-mac-metadata -cf - tree"
    jobs = {
        "tree.zip": f"zip -r -q -X {arc}/tree.zip tree",
        "tree.7z": f"7zz a -bd -t7z -m0=lzma2 -mx5 -mmt=on {arc}/tree.7z tree >/dev/null",
        "tree.tar.zst": f"{tar} | zstd -q -T0 -3 -o {arc}/tree.tar.zst",
        # pzstd writes independent frames, which an in-place extraction can free one by one.
        "tree-pzstd.tar.zst": f"{tar} | pzstd -q -p 12 -3 -o {arc}/tree-pzstd.tar.zst",
        "tree.tar.xz": f"{tar} | xz -T0 -6 > {arc}/tree.tar.xz",
        "tree.tar.gz": f"{tar} | gzip -6 > {arc}/tree.tar.gz",
        "disk.img.xz": f"xz -T0 -6 -k -c disk.img > {arc}/disk.img.xz",
    }
    for name in ARCHIVES:
        if only and name not in only:
            continue
        if not os.path.exists(os.path.join(arc, name)):
            t = time.monotonic()
            sh(jobs[name], cwd=data)
            print(f"  {name}: {os.path.getsize(os.path.join(arc, name)) / MIB:.0f} MiB "
                  f"in {time.monotonic() - t:.0f} s")


# ---------------------------------------------------------------- runs

def tools(hz, name):
    """(label, keeps the archive, shell command run in the volume, output path)."""
    hz_in = ("hatchzip", False, f"{hz} extract -y -q {name} -o out", "out")
    # A full disk, simulated: --keep-free is set so that only what `check` says the run
    # needs is usable. HatchZip sizes each batch to the free space, so with room to
    # spare it uses more than this (see "The space check" in docs/how-it-works.md).
    tight = "hatchzip (tight disk)" if TIGHT_SLACK == 16_000_000 else \
        f"hatchzip (tight disk, {TIGHT_SLACK // 1_000_000} MB slack)"
    hz_tight = (tight, False, f"{hz} extract -y -q {name} -o out --keep-free {{KEEP}}", "out")
    hz_keep = ("hatchzip --keep-archive", True, f"{hz} extract --keep-archive -q {name} -o out", "out")
    if name == "disk.img.xz":
        return [hz_in, hz_tight, hz_keep,
                ("xz -d -T0", False, f"xz -d -T0 {name}", "disk.img"),
                ("xz -dk -T0", True, f"xz -dk -T0 {name}", "disk.img")]
    bsdtar = ("bsdtar", True, f"mkdir out && bsdtar -xf {name} -C out", "out")
    if name == "tree.zip":
        return [hz_in, hz_tight, hz_keep, ("unzip", True, f"unzip -q {name} -d out", "out"), bsdtar,
                ("7zz", True, f"7zz x -bd -y -oout {name} >/dev/null", "out")]
    if name == "tree.7z":
        return [hz_in, hz_tight, hz_keep, ("7zz", True, f"7zz x -bd -y -oout {name} >/dev/null", "out"), bsdtar]
    if name.endswith(".tar.zst"):
        return [hz_in, hz_tight, hz_keep, bsdtar,
                ("zstd -dc | bsdtar", True, f"mkdir out && zstd -dc {name} | bsdtar -xf - -C out", "out")]
    if name == "tree.tar.xz":
        return [hz_in, hz_tight, hz_keep, bsdtar,
                ("xz -T0 -dc | bsdtar", True, f"mkdir out && xz -T0 -dc {name} | bsdtar -xf - -C out", "out")]
    if name == "tree.tar.gz":
        return [hz_in, hz_tight, hz_keep, bsdtar]
    raise ValueError(name)


# Left in place on the volume; .metadata_never_index keeps Spotlight out of the runs.
SYSTEM = (".fseventsd", ".Spotlight-V100", ".Trashes", ".TemporaryItems",
          ".DocumentRevisions-V100", ".metadata_never_index")


class Volume:
    def __init__(self, work):
        self.image = os.path.join(work, "vol.sparseimage")
        self.mnt = os.path.join(work, "mnt")
        if not os.path.exists(self.image):
            subprocess.run(["hdiutil", "create", "-quiet", "-size", "10g", "-type", "SPARSE",
                            "-fs", "APFS", "-volname", "hzbench", self.image], check=True)
        os.makedirs(self.mnt, exist_ok=True)
        if not os.path.ismount(self.mnt):
            self.attach()
        open(os.path.join(self.mnt, ".metadata_never_index"), "a").close()

    def attach(self):
        subprocess.run(["hdiutil", "attach", "-quiet", "-nobrowse", "-mountpoint", self.mnt,
                        self.image], check=True)

    def detach(self):
        for i in range(10):
            if subprocess.run(["hdiutil", "detach", "-quiet", self.mnt]).returncode == 0:
                return
            time.sleep(1 + i)
        subprocess.run(["hdiutil", "detach", "-force", self.mnt], check=True)

    def clear(self):
        for e in os.listdir(self.mnt):
            p = os.path.join(self.mnt, e)
            if e in SYSTEM:
                continue
            shutil.rmtree(p) if os.path.isdir(p) and not os.path.islink(p) else os.remove(p)

    def free(self):
        st = os.statvfs(self.mnt)
        return st.f_bavail * st.f_frsize


# A run starts only while the 1-minute load average is at most this. The results of
# 2026-12-13 were taken with a limit of 24 on 12 cores, and started at loads up to 23.3;
# the default is now half the cores. CPU time is recorded beside wall time either way.
LOAD_LIMIT = float(os.environ.get("LOAD_LIMIT", (os.cpu_count() or 2) / 2))


def wait_for_load(limit=None):
    limit = LOAD_LIMIT if limit is None else limit
    while os.getloadavg()[0] > limit:
        print(f"  load {os.getloadavg()[0]:.1f} > {limit}, waiting", flush=True)
        time.sleep(30)


# Usable space left over the plan in the tight runs, in bytes. 16 MB covers rounding
# of the --keep-free figure; TIGHT_SLACK=100000000 was needed for the ZIP of
# docs/benchmarks.md, whose 14,154 small files take more disk than their sizes.
TIGHT_SLACK = int(os.environ.get("TIGHT_SLACK", 16_000_000))


def one_run(vol, hz, arcdir, name, tool, manifest):
    label, keeps, cmd, outp = tool
    vol.clear()
    shutil.copyfile(os.path.join(arcdir, name), os.path.join(vol.mnt, name))
    if "{KEEP}" in cmd:
        plan = subprocess.run([hz, "check", "--json", name], cwd=vol.mnt,
                              capture_output=True, text=True)
        needed = json.loads(plan.stdout)["archives"][0]["space_plan"]["needed_bytes"]
        keep = vol.free() - needed - TIGHT_SLACK
        cmd = cmd.replace("{KEEP}", f"{keep // 1000}KB")
    os.sync()
    vol.detach()   # drops the volume's pages from the cache: the run starts cold
    vol.attach()
    time.sleep(2)  # let the attach settle so it does not count against the run
    wait_for_load()
    load = os.getloadavg()[0]
    start = vol.free()
    lowest = [start]
    stop = threading.Event()

    def sample():
        while not stop.wait(0.1):
            lowest[0] = min(lowest[0], vol.free())

    th = threading.Thread(target=sample)
    th.start()
    ru0 = resource.getrusage(resource.RUSAGE_CHILDREN)
    t0 = time.monotonic()
    rc = subprocess.run(cmd, shell=True, cwd=vol.mnt).returncode
    wall = time.monotonic() - t0
    ru1 = resource.getrusage(resource.RUSAGE_CHILDREN)
    # User plus system time of the command and everything it started (a pipe's both ends).
    cpu = (ru1.ru_utime - ru0.ru_utime) + (ru1.ru_stime - ru0.ru_stime)
    t1 = time.monotonic()
    os.sync()
    sync = time.monotonic() - t1
    stop.set()
    th.join()
    lowest[0] = min(lowest[0], vol.free())
    end = vol.free()
    # Names, sizes and SHA-256 of every file must match the source, laid out the same way.
    if name == "disk.img.xz":
        base = os.path.join(vol.mnt, outp if outp != "disk.img" else "")
        got = listing(base, "disk.img") if os.path.exists(os.path.join(base, "disk.img")) else {}
        want = manifest["img"]
    else:
        out = os.path.join(vol.mnt, outp)
        got = listing(out, "tree") if os.path.isdir(os.path.join(out, "tree")) else {}
        want = manifest["tree"]
    ok = got == want
    files = sum(1 for v in got.values() if isinstance(v[0], int))
    total = sum(v[0] for v in got.values() if isinstance(v[0], int))
    archive_left = os.path.exists(os.path.join(vol.mnt, name))
    return {"archive": name, "tool": label, "rc": rc, "wall_s": round(wall, 3),
            "sync_s": round(sync, 3), "cpu_s": round(cpu, 3), "start_free": start, "min_free": lowest[0],
            "end_free": end, "peak_extra": start - lowest[0], "output_ok": ok,
            "out_files": files, "out_bytes": total, "archive_kept": archive_left,
            "expect_kept": keeps, "load1": round(load, 1)}


def run(work, hz, runs=3, only=None, only_tools=None):
    hz = os.path.abspath(hz)
    arcdir = os.path.join(work, "archives")
    manifest = json.load(open(os.path.join(work, "data", "manifest.json")))
    vol = Volume(work)
    res = open(os.path.join(work, "results.jsonl"), "a")
    try:
        for name in ARCHIVES:
            if only and name not in only:
                continue
            for i in range(runs):
                for tool in tools(hz, name):   # interleaved, so drift hits every tool alike
                    if only_tools and tool[0] not in only_tools:
                        continue
                    r = one_run(vol, hz, arcdir, name, tool, manifest)
                    r["run"] = i + 1
                    r["archive_bytes"] = os.path.getsize(os.path.join(arcdir, name))
                    print(json.dumps(r), flush=True)
                    res.write(json.dumps(r) + "\n")
                    res.flush()
    finally:
        vol.clear()
        vol.detach()


# ---------------------------------------------------------------- report

def report(work, path=None):
    rows = [json.loads(l) for l in open(path or os.path.join(work, "results.jsonl"))]
    order = []
    for r in rows:
        k = (r["archive"], r["tool"])
        if k not in order:
            order.append(k)
    order.sort(key=lambda k: ARCHIVES.index(k[0]) if k[0] in ARCHIVES else len(ARCHIVES))
    has_cpu = any("cpu_s" in r for r in rows)  # recorded since the 2026-12-13 results
    cur = None
    for k in order:
        rs = [r for r in rows if (r["archive"], r["tool"]) == k]
        if k[0] != cur:
            cur = k[0]
            print(f"\n### {cur} ({rs[0]['archive_bytes'] / 1e6:,.0f} MB)\n")
            print("| Tool | Archive | Wall time | " + ("CPU time | " if has_cpu else "") +
                  "Then `sync` | Peak extra disk | Peak disk with archive | Net after | Runs OK |")
            print("|---" * (9 if has_cpu else 8) + "|")
        w = [r["wall_s"] for r in rs]
        s = [r["sync_s"] for r in rs]
        p = [r["peak_extra"] / 1e6 for r in rs]
        n = [(r["start_free"] - r["end_free"]) / 1e6 for r in rs]
        a = rs[0]["archive_bytes"] / 1e6
        ok = sum(1 for r in rs if r["rc"] == 0 and r["output_ok"]
                 and r["archive_kept"] == r["expect_kept"])
        tool = k[1].replace("|", "\\|")
        print(f"| {tool} | {'kept' if rs[0]['expect_kept'] else 'removed'} "
              f"| {statistics.median(w):.1f} s ({min(w):.1f} to {max(w):.1f}) "
              + (f"| {statistics.median(c):.1f} s " if has_cpu and (c := [r["cpu_s"] for r in rs
                                                                          if "cpu_s" in r]) else
                 "| not recorded " if has_cpu else "") +
              f"| {statistics.median(s):.1f} s "
              f"| {statistics.median(p):,.0f} MB ({min(p):,.0f} to {max(p):,.0f}) "
              f"| {a + statistics.median(p):,.0f} MB "
              f"| {statistics.median(n):,.0f} MB | {ok}/{len(rs)} |")


if __name__ == "__main__":
    a = sys.argv[1:]
    if not a or a[0] not in ("gen", "pack", "run", "report"):
        sys.exit(__doc__)
    w = os.path.abspath(a[1])
    only = os.environ.get("ONLY", "").split(",") if os.environ.get("ONLY") else None
    {"gen": lambda: gen(w), "pack": lambda: pack(w, only), "report": lambda: report(w, a[2] if len(a) > 2 else None),
     "run": lambda: run(w, a[2], int(os.environ.get("RUNS", 3)), only,
                        os.environ.get("TOOLS", "").split(",") if os.environ.get("TOOLS") else None),
     }[a[0]]()
