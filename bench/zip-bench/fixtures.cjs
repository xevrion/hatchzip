// Deterministic ZIPs with small entries and optional ZIP64 end records.
const z = require("node:zlib");
const crypto = require("node:crypto");
const hash = data => crypto.createHash("sha256").update(data).digest("hex");

function zip(method, count, bytes, wide = true, bad = false) {
  const blocks = [], index = [], hashes = {};
  let offset = 0;
  for (let j = 0; j < count; j++) {
    const name = Buffer.from("part-" + j + ".bin");
    const raw = Buffer.alloc(bytes);
    // Mix pseudo-random bytes and zero runs for modest compression.
    let seed = 0x9f3f23 + j;
    for (let i = 0; i < bytes - 3; i += 4) {
      seed ^= seed << 13;
      seed ^= seed >>> 17;
      seed ^= seed << 5;
      raw.writeUInt32LE(i % 1024 < 920 ? seed >>> 0 : 0, i);
    }
    hashes[name] = hash(raw);
    const payload = method === 93 ? z.zstdCompressSync(raw)
      : method === 8 ? z.deflateRawSync(raw) : raw;
    const local = Buffer.alloc(30);
    local.writeUInt32LE(0x04034b50);
    local.writeUInt16LE(method === 93 ? 63 : 20, 4);
    local.writeUInt16LE(method, 8);
    local.writeUInt16LE(0x5821, 12);
    const corrupt = bad && j === count - 1;
    local.writeUInt32LE((z.crc32(raw) ^ (corrupt ? 1 : 0)) >>> 0, 14);
    local.writeUInt32LE(payload.length, 18);
    local.writeUInt32LE(raw.length, 22);
    local.writeUInt16LE(name.length, 26);

    const entry = Buffer.alloc(46);
    entry.writeUInt32LE(0x02014b50);
    entry.writeUInt16LE(63, 4);
    local.copy(entry, 6, 4, 30);
    entry.writeUInt32LE(offset, 42);
    blocks.push(local, name, payload);
    index.push(entry, name);
    offset += local.length + name.length + payload.length;
  }
  const cd = Buffer.concat(index);
  const tail = Buffer.alloc(wide ? 98 : 22);
  const end = tail.length - 22;
  if (wide) {
    tail.writeUInt32LE(0x06064b50);
    tail.writeBigUInt64LE(44n, 4);
    tail.writeUInt16LE(63, 12);
    tail.writeUInt16LE(45, 14);
    [count, count, cd.length, offset].forEach((value, k) => {
      tail.writeBigUInt64LE(BigInt(value), 24 + k * 8);
    });
    tail.writeUInt32LE(0x07064b50, 56);
    tail.writeBigUInt64LE(BigInt(offset + cd.length), 64);
    tail.writeUInt32LE(1, 72);
  }
  tail.writeUInt32LE(0x06054b50, end);
  tail.writeUInt16LE(count, end + 8);
  tail.writeUInt16LE(count, end + 10);
  tail.writeUInt32LE(cd.length, end + 12);
  tail.writeUInt32LE(wide ? 0xffffffff : offset, end + 16);
  return { data: Buffer.concat([...blocks, cd, tail]), hashes };
}

module.exports = { zip, hash };
