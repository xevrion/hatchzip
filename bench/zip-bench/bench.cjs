// Node 22.15+. Usage: node bench.cjs 9 ./before ./after
// Each command gets a disposable ZIP. Only pass paths to trusted CLI builds.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { spawn } = require("node:child_process");
const { zip, hash } = require("./fixtures.cjs");

const [count, ...args] = process.argv.slice(2);
const runs = Number(count);
if (!Number.isSafeInteger(runs) || runs < 1 || runs % 2 === 0 || !args.length) {
  throw new Error("Pass an odd trial count and paths to one or more HatchZip binaries.");
}
const binaries = args.map(arg => fs.realpathSync(arg));
const root = fs.mkdtempSync(path.join(process.cwd(), "hz-trial-"));
let sequence = 0;
const MiB = 1024 * 1024;

// Name, ZIP method, entries, bytes per entry, ZIP64 end record.
const cases = [
  ["zstd64", 93, 8, 4 * MiB, true],
  ["store64", 0, 4, 8 * MiB, true],
  ["deflate", 8, 8, 4 * MiB, false],
  ["tiny", 93, 128, 8192, false],
  ["zstdSet", 93, 12, 8 * MiB, true],
  ["storedSet", 0, 12, 8 * MiB, true],
];

async function trial(binary, command, sample, corrupted = false) {
  const name = path.join(root, "trial-" + sequence++);
  const file = name + ".zip";
  const output = name + "-out";
  fs.writeFileSync(file, sample.data, { flag: "wx" });
  const argv = [command, file];
  if (command === "extract") {
    argv.push("--yes", "--verify-first", "--output", output);
  }
  const options = {
    cwd: root,
    windowsHide: true,
    stdio: ["ignore", "pipe", "pipe"],
    env: {
      ...process.env,
      HOME: root,
      XDG_STATE_HOME: root,
      APPDATA: root,
      LOCALAPPDATA: root,
      HATCHZIP_STATE_DIR: path.join(root, "state"),
    },
  };

  let log = "";
  const start = performance.now();
  const child = spawn(binary, argv, options);
  for (const stream of [child.stdout, child.stderr]) {
    stream.on("data", chunk => { log += chunk; });
  }
  const status = await new Promise((resolve, reject) => {
    child.once("error", reject);
    child.once("close", resolve);
  });
  const elapsed = performance.now() - start;

  if (corrupted) {
    assert.notEqual(status, null, "Child terminated by a signal");
    assert.notEqual(status, 0, "Accepted a bad checksum");
    assert.match(log, /crc|checksum|corrupt|damaged|invalid data/i);
    if (fs.existsSync(output)) assert.deepEqual(fs.readdirSync(output), []);
  } else {
    assert.equal(status, 0, log);
  }
  if (corrupted || command === "check") {
    assert.equal(hash(fs.readFileSync(file)), hash(sample.data));
    fs.unlinkSync(file);
  } else {
    assert(!fs.existsSync(file), "The synthetic archive was not removed");
    assert.deepEqual(fs.readdirSync(output).sort(), Object.keys(sample.hashes).sort());
    for (const [entry, digest] of Object.entries(sample.hashes)) {
      assert.equal(hash(fs.readFileSync(path.join(output, entry))), digest);
    }
  }
  fs.rmSync(output, { recursive: true, force: true, maxRetries: 3 });
  return elapsed;
}

const median = values => [...values].sort((a,b) => a - b)[Math.floor(runs / 2)];

async function main() {
  for (const binary of binaries) await trial(binary, "check", zip(93, 1, 65536));
  for (const [label, method, entries, size, wide] of cases) {
    const sample = zip(method, entries, size, wide);
    const times = binaries.map(() => ({ check: [], extract: [] }));
    // Rotate which build goes first on each pass.
    for (let i = 0; i < runs; i++) {
      for (let j = 0; j < binaries.length; j++) {
        const k = (i + j) % binaries.length;
        for (const command of ["check", "extract"]) {
          times[k][command].push(await trial(binaries[k], command, sample));
        }
      }
    }
    const summary = times.map(t => ({ check: median(t.check), extract: median(t.extract) }));
    console.log(JSON.stringify({ label, bytes: sample.data.length,
      bins: args.map(arg => path.basename(arg)), summary, times }));
  }
  for (const binary of binaries) {
    for (const size of [8192, 1200003]) {
      await trial(binary, "extract", zip(93, 3, size, true, true), true);
    }
  }
  fs.rmSync(root, { recursive: true, maxRetries: 3 });
  console.log(JSON.stringify({ crcRejected: true, originalPreserved: true, failedOutputsEmpty: true }));
}

main().catch(error => {
  console.error(error, "Failed trial kept at", root);
  process.exitCode = 1;
});
