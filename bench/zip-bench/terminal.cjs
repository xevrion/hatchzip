// Run in a terminal. Pipe only stdout if redirecting the JSON result.
const fs = require("node:fs");
const path = require("node:path");
const { spawnSync } = require("node:child_process");
const assert = require("node:assert/strict");
const { zip, hash } = require("./fixtures.cjs");

const binaries = process.argv.slice(2).map(arg => fs.realpathSync(arg));
assert.equal(binaries.length, 2, "Pass the before and after executables");
assert(process.stderr.isTTY, "Run from a terminal with stderr attached");
const root = fs.mkdtempSync(path.join(process.cwd(), "hz-terminal-"));
const sample = zip(0, 1, 65536, false);
const file = path.join(root, "trial.zip");
fs.writeFileSync(file, sample.data, { flag: "wx" });
const options = {
  cwd: root,
  stdio: ["ignore", "pipe", "inherit"],
  timeout: 30000,
  env: {
    ...process.env,
    HOME: root,
    XDG_STATE_HOME: root,
    APPDATA: root,
    LOCALAPPDATA: root,
    HATCHZIP_STATE_DIR: path.join(root, "state"),
  },
};
const times = [[], []];
for (let i = 0; i < 22; i++) {
  for (let j = 0; j < 2; j++) {
    const k = (i + j) % 2;
    const start = performance.now();
    const result = spawnSync(binaries[k], ["check", file], options);
    const elapsed = performance.now() - start;
    assert.ifError(result.error);
    assert.equal(result.status, 0);
    assert.match(result.stdout.toString(), /required/i);
    assert.equal(hash(fs.readFileSync(file)), hash(sample.data));
    if (i > 0) times[k].push(elapsed);
  }
}
const median = times.map(t => [...t].sort((a, b) => a - b)[10]);
console.log(JSON.stringify({ bins: binaries.map(b => path.basename(b)), median, times }));
fs.rmSync(root, { recursive: true, maxRetries: 3 });
