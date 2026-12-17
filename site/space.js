// How much space an archive needs to extract. The page reads only the
// archive's headers, with File.slice, in the browser. It has no network code,
// and the page's Content-Security-Policy (connect-src 'none') would block any.
//
// HatchZip's figure replays the extraction the way Job::space_needed in
// crates/core/src/engine.rs does: units from the last to the first, each one
// costing its files (rounded up to 4 KiB) and giving back its bytes of the
// archive once it is done.
'use strict';

(() => {
  const zh = (document.documentElement.lang || '').startsWith('zh');

  const KiB = 1024;
  const MiB = 1024 * KiB;
  const GiB = 1024 * MiB;
  // The engine's constants: STREAM_STEP, BUF_SIZE, stream_threshold().
  const STEP = 256 * MiB;
  const BUF = MiB;
  const THRESHOLD = 2 * STEP;
  // The margin each filesystem keeps around a freed range, as
  // platform::punch_margin gives it. FAT32 and exFAT can't free part of a
  // file at all.
  const MARGINS = { ntfs: MiB, apfs: 64 * KiB, ext4: 64 * KiB, btrfs: 128 * MiB };
  // `--keep-free` default.
  const RESERVE = 2e9;
  // Largest file FAT32 holds is 4 GiB minus one byte.
  const FAT32_MAX = 4 * GiB;
  const WINDOW = 256 * KiB;
  const MAX_INDEX = 512 * MiB;
  const MAX_ENTRIES = 5e6;
  const ZST_MAGIC = 0xfd2fb528;

  const S = zh ? {
    reading: '正在读取文件头……',
    readingN: (n) => `正在读取文件头……已读取 ${n} 个条目`,
    notSet: '这些文件不属于同一组分卷。请选择一个压缩包，或同一组分卷的全部文件。',
    duplicate: (n) => `${n} 被选择了两次。`,
    missing: (list) => `缺少分卷：${list}。请把所有分卷一起选上；HatchZip 解压时也需要全部分卷。`,
    missingLater: '最后一个分卷表示后面还有分卷。请把所有分卷一起选上。',
    onlyOne: (n) => `只选择了 ${n}。如果还有其他分卷（.002 等），请一次全部选上。`,
    truncated: (want, have) => `压缩包的结尾记录表示它应有 ${want}，但所选文件只有 ${have}。可能缺少分卷，或下载不完整。`,
    unknown: '无法识别这个文件的格式。本页可读取 ZIP、RAR、7z 和 tar。',
    damaged: (why) => `无法读取压缩包的文件头（${why}）。文件可能已损坏或下载不完整。`,
    tooBig: '压缩包的文件列表太大，本页无法读取。请使用 hatchzip check。',
    tooMany: '条目太多，本页无法读完。请使用 hatchzip check。',
    readError: '浏览器无法读取这个文件。',
    encNames: '这个 RAR 的文件名已加密，没有密码就无法读取大小。请输入解压后的大小，或使用 hatchzip check（它会询问密码）。',
    sevenZ: '解压后的大小是 7z 文件头中所有文件大小之和。',
    sevenZEncoded: '这个 7z 的文件列表经过压缩（7-Zip 默认如此），不解压就无法读取解压后的大小。7-Zip 的“属性”中会显示它。',
    sevenZVerdict: '这些数字仅供估算。请运行 hatchzip check 确认空间是否足够。',
    compressedTar: '这是压缩的 tar（或其他压缩文件）。不解压就无法知道里面有多少数据。',
    ctarXz: '解压后的大小来自文件末尾的 xz 索引，它记录了每个块解压后的大小。这是整个 tar 的大小，包含 tar 的文件头。',
    ctarZst: '解压后的大小是 zstd 每一帧的帧头中记录的大小之和。这是整个 tar 的大小，包含 tar 的文件头。',
    ctarZstUnknown: '这个 zstd 文件至少有一帧的帧头没有记录解压后的大小（从管道压缩时 zstd 会这样做），所以不解压就无法知道里面有多少数据。',
    ctarGz: '解压后的大小来自 gzip 文件的最后 4 个字节，它只记录解压后大小除以 4 GiB 的余数。超过 4 GiB 时这个数字会回绕，不再正确；由多个 gzip 成员组成的文件只记录最后一个成员，所以这只是下限。这是整个 tar 的大小，包含 tar 的文件头。',
    ctarGzBig: '这个 gzip 文件有 4 GiB 或更大，最后 4 个字节中的解压后大小已经回绕，没有参考价值。不解压就无法知道里面有多少数据。',
    ctarBlocks: '没有文件列表，本页无法得知每个文件按块取整后实际占用多少磁盘空间，所以实际占用会略多一些。',
    ctarVerdict: '这些数字仅供估算。请运行 hatchzip check 确认空间是否足够。',
    fromMeta: '（根据压缩包的元数据估算）',
    fromInput: '（根据输入估算）',
    solidRar: '这是固实 RAR。HatchZip 只能在保留压缩包的情况下解压它，所以它需要的空间与普通解压相同。',
    linksRar: '这个 RAR 包含链接。HatchZip 会在改动任何内容之前拒绝它。',
    encrypted: '有加密的条目。HatchZip 会询问密码；这不影响所需空间。',
    fat32: (n) => `${n} 个文件为 4 GiB 或更大，FAT32 无法存放。请选择 exFAT 或 NTFS 的目标磁盘。`,
    format: { zip: 'ZIP', rar5: 'RAR 5', rar4: 'RAR 4', tar: 'tar', '7z': '7z', ctar: '压缩的 tar' },
    summary: (f, n, c, a, parts) => `${f}，${parts > 1 ? `${parts} 个分卷，` : ''}${n === null ? '' : `${n} 个条目，`}解压后 ${c}，压缩包 ${a}。`,
    summaryNoSize: (f, a, parts) => `${f}，${parts > 1 ? `${parts} 个分卷，` : ''}压缩包 ${a}。`,
    readBytes: (b) => `本页只读取了文件头：共 ${b}。没有上传任何内容。`,
    normal: '普通解压（保留压缩包）',
    temp: '先解压到临时文件夹的工具',
    hz: 'HatchZip 就地解压',
    needs: (x) => `需要 ${x} 可用空间`,
    about: (x) => `约需 ${x} 可用空间`,
    incompleteTar: '所选文件在 tar 条目尚未读完时就结束了。请选齐所有分卷，或重新下载压缩包。',
    sparseTar: '这个 tar 包含稀疏文件，HatchZip 不支持稀疏文件。请运行 hatchzip check 查看它的结果。',
    peakNormal: (a, c) => `磁盘峰值占用：压缩包 ${a} + 解压出的文件 ${c}。`,
    peakTemp: (a, c) => `磁盘峰值占用约为：压缩包 ${a} + 两倍的解压内容 ${c}。前提是临时文件夹在同一块磁盘上，并且文件是从那里复制出来的。临时文件夹在其他磁盘上时，那块磁盘也需要放得下解压内容。`,
    peakHz: '磁盘峰值占用约为解压内容加上 HatchZip 一次释放的最大部分，因为它从压缩包末尾开始解压，每完成一部分就把它从压缩包上截掉。',
    hz7z: '本页不计算文件在固实块中的分布，因此按整个压缩包为一个固实块估算。',
    hzCtar: '压缩的 tar 取决于压缩数据的分布，只有 hatchzip check 能算出来。',
    hzCtarFat: '在 FAT32 和 exFAT 上，压缩的 tar 需要同时放下压缩包和文件。',
    hzOther: '压缩包和解压目标不在同一块磁盘上时，就地解压无法节省目标磁盘的空间。',
    hzStream: (x) => `如果磁盘不能释放文件中间的部分（FAT32、exFAT），约需 ${x}。`,
    reserve: 'HatchZip 默认还会保留 2 GB 可用空间（--keep-free）。',
    fits: (x) => `放得下，还剩 ${x}。`,
    fitsHz: (x) => `放得下，保留 2 GB 后还剩 ${x}。`,
    tightHz: (x) => `只有把保留空间降到 ${x} 以下（--keep-free）才放得下。`,
    short: (x) => `还差 ${x}。`,
    noFree: '输入磁盘的可用空间，即可看到每种方式是否放得下。',
    typeSize: '请在下方输入解压后的大小。',
    exact: '想要确切数字，请运行 hatchzip check，它什么都不会改动。',
    units: ['字节', 'KB', 'MB', 'GB', 'TB', 'PB'],
  } : {
    reading: 'Reading the headers...',
    readingN: (n) => `Reading the headers... ${n} entries so far`,
    notSet: 'These files are not parts of one set. Pick one archive, or every part of one split archive.',
    duplicate: (n) => `${n} is picked twice.`,
    missing: (list) => `Missing parts: ${list}. Pick every part at once; HatchZip needs all of them to extract it too.`,
    missingLater: 'The last part says more parts follow. Pick every part at once.',
    onlyOne: (n) => `Only ${n} is picked. If there are more parts (.002 and so on), pick them all at once.`,
    truncated: (want, have) => `The archive's end record says it is ${want}, but the files picked add up to ${have}. A part may be missing, or the download is incomplete.`,
    unknown: 'The format of this file is not one the page recognizes. It reads ZIP, RAR, 7z and tar.',
    damaged: (why) => `The archive's headers could not be read (${why}). The file may be damaged or not fully downloaded.`,
    tooBig: 'The file list of this archive is too large for the page. Use hatchzip check.',
    tooMany: 'This archive has too many entries for the page to read. Use hatchzip check.',
    readError: 'The browser could not read this file.',
    encNames: 'This RAR has encrypted file names, so the sizes cannot be read without the password. Type the unpacked size below, or use hatchzip check, which asks for the password.',
    sevenZ: 'The unpacked size is the sum of the file sizes in the 7z header.',
    sevenZEncoded: 'This 7z keeps its file list compressed, which 7-Zip does by default, so the unpacked size cannot be read without decompressing it. 7-Zip shows it under Properties.',
    sevenZVerdict: 'These are estimates. Run hatchzip check to find out whether it fits.',
    compressedTar: 'This is a compressed tar (or another compressed file). How much it holds cannot be known without decompressing it.',
    ctarXz: 'The unpacked size comes from the xz index at the end of the file, which records how much each block unpacks to. It is the size of the whole tar, tar headers included.',
    ctarZst: 'The unpacked size is the sum of the sizes in the zstd frame headers. It is the size of the whole tar, tar headers included.',
    ctarZstUnknown: 'At least one frame of this zstd file leaves the unpacked size out of its header (zstd does this when it compresses from a pipe), so how much it holds cannot be known without decompressing it.',
    ctarGz: 'The unpacked size comes from the last 4 bytes of the gzip file, which hold it modulo 4 GiB. Above 4 GiB it wraps around and is wrong, and for a file made of several gzip members it counts only the last one, so it is a lower bound. It is the size of the whole tar, tar headers included.',
    ctarGzBig: 'This gzip file is 4 GiB or larger, so the unpacked size in its last 4 bytes has wrapped around and says nothing useful. How much it holds cannot be known without decompressing it.',
    ctarBlocks: 'Without the file list the page cannot round each file up to whole blocks, so the space the files take on disk is somewhat more than this.',
    ctarVerdict: 'These are estimates. Run hatchzip check to find out whether it fits.',
    fromMeta: ' (estimate from the archive\'s metadata)',
    fromInput: ' (estimate based on your input)',
    solidRar: 'This is a solid RAR. HatchZip extracts it only while keeping the archive, so it needs as much space as a normal extraction.',
    linksRar: 'This RAR holds links. HatchZip refuses it before changing anything.',
    encrypted: 'Some entries are encrypted. HatchZip asks for the password; the space needed is the same.',
    fat32: (n) => `${n} ${n === 1 ? 'file is' : 'files are'} 4 GiB or larger, which FAT32 cannot hold. Choose an exFAT or NTFS destination instead.`,
    format: { zip: 'ZIP', rar5: 'RAR 5', rar4: 'RAR 4', tar: 'tar', '7z': '7z', ctar: 'compressed tar' },
    summary: (f, n, c, a, parts) => `${f}${parts > 1 ? `, ${parts} parts` : ''}${n === null ? '' : `, ${n} ${n === 1 ? 'entry' : 'entries'}`}, contents ${c}, archive ${a}.`,
    summaryNoSize: (f, a, parts) => `${f}${parts > 1 ? `, ${parts} parts` : ''}, archive ${a}.`,
    readBytes: (b) => `The page read only the headers: ${b} in all. Nothing was uploaded.`,
    normal: 'Normal extraction (keep the archive)',
    temp: 'A tool that extracts to a temp folder first',
    hz: 'HatchZip in place',
    needs: (x) => `Needs ${x} free`,
    about: (x) => `Needs about ${x} free`,
    incompleteTar: 'The selected files end in the middle of a tar entry. Pick all parts or download the archive again.',
    sparseTar: 'This tar holds a sparse file, which HatchZip does not support. Run hatchzip check to see what it reports.',
    peakNormal: (a, c) => `At the peak the drive holds the archive (${a}) plus the contents (${c}).`,
    peakTemp: (a, c) => `At the peak the drive holds about the archive (${a}) plus twice the contents (${c}), when the temporary folder is on this drive and the files are copied out of it. When the temporary folder is on another drive, that drive needs room for the contents too.`,
    peakHz: 'At the peak the drive holds about the contents plus the largest part HatchZip frees at once, since it extracts from the end of the archive and cuts each finished part off the archive file.',
    hz7z: 'The page does not work out how the files are grouped into solid blocks, so it estimates using one block for the whole archive.',
    hzCtar: 'For a compressed tar this depends on how the compressed data is laid out, which only hatchzip check works out.',
    hzCtarFat: 'On FAT32 and exFAT a compressed tar needs room for the archive and the files at once.',
    hzOther: 'With the archive on another drive, extracting in place saves nothing on the destination drive.',
    hzStream: (x) => `On a drive that cannot free part of a file (FAT32, exFAT), about ${x}.`,
    reserve: 'HatchZip also keeps 2 GB free by default (--keep-free).',
    fits: (x) => `Fits, with ${x} to spare.`,
    fitsHz: (x) => `Fits, with ${x} to spare after the 2 GB it keeps free.`,
    tightHz: (x) => `Fits only with less than 2 GB kept free: --keep-free ${x} or lower.`,
    short: (x) => `Short by ${x}.`,
    noFree: 'Type the free space on the drive to see which of these fit.',
    typeSize: 'Type the unpacked size below.',
    exact: 'For the exact figure, run hatchzip check, which changes nothing.',
    units: ['bytes', 'KB', 'MB', 'GB', 'TB', 'PB'],
  };

  const $ = (id) => document.getElementById(id);
  const form = $('space-form');
  if (!form) return;
  const filesIn = $('space-files');
  const freeIn = $('space-free');
  const unitIn = $('space-unit');
  const fsIn = $('space-fs');
  const sameIn = $('space-same');
  const sizeRow = $('space-size-row');
  const sizeIn = $('space-size');
  const sizeUnitIn = $('space-size-unit');
  const out = $('space-result');
  const status = $('space-status');

  $('space-nojs').hidden = true;
  form.hidden = false;

  // Windows counts a GB as 1024^3 bytes; macOS and HatchZip as 10^9. Linux
  // tools differ (df -h uses 1024^3), so Linux keeps the decimal default.
  const ua = navigator.userAgent;
  if (/Windows/.test(ua)) {
    unitIn.value = 'win-gb';
    sizeUnitIn.value = 'win-gb';
    fsIn.value = 'ntfs';
  } else if (/Mac OS X|Macintosh/.test(ua)) {
    fsIn.value = 'apfs';
  } else if (/Linux|CrOS/.test(ua)) {
    fsIn.value = 'ext4';
  }

  const unitScale = (v) => ({
    'win-gb': GiB, 'win-tb': GiB * 1024, gb: 1e9, tb: 1e12,
  })[v];
  const binary = () => unitIn.value.startsWith('win');

  const num = new Intl.NumberFormat(zh ? 'zh-CN' : 'en', { maximumFractionDigits: 1 });
  const count = new Intl.NumberFormat(zh ? 'zh-CN' : 'en');
  function size(n) {
    const k = binary() ? 1024 : 1000;
    let i = 0;
    let v = Math.max(0, n);
    while (v >= k && i < S.units.length - 1) {
      v /= k;
      i++;
    }
    return i === 0 ? `${count.format(v)} ${S.units[0]}` : `${num.format(v)} ${S.units[i]}`;
  }

  // ---- Reading ------------------------------------------------------------

  class Fail extends Error {}

  // The parts of a set read as one run of bytes, the way storage.rs joins
  // them, through a small window so walking many small headers stays fast.
  class Source {
    constructor(parts) {
      this.parts = parts;
      let at = 0;
      for (const p of parts) {
        p.start = at;
        at += p.file.size;
      }
      this.size = at;
      this.win = null;
      this.winAt = 0;
      this.bytes = 0;
    }

    async raw(off, len) {
      len = Math.max(0, Math.min(len, this.size - off));
      const bytes = new Uint8Array(len);
      for (const p of this.parts) {
        const a = Math.max(off, p.start);
        const b = Math.min(off + len, p.start + p.file.size);
        if (a >= b) continue;
        let buf;
        try {
          buf = await p.file.slice(a - p.start, b - p.start).arrayBuffer();
        } catch {
          throw new Fail(S.readError);
        }
        bytes.set(new Uint8Array(buf), a - off);
      }
      this.bytes += len;
      return bytes;
    }

    async read(off, len) {
      const w = this.win;
      if (w && off >= this.winAt && off + len <= this.winAt + w.length) {
        return w.subarray(off - this.winAt, off - this.winAt + len);
      }
      if (len > WINDOW) return this.raw(off, len);
      this.win = await this.raw(off, WINDOW);
      this.winAt = off;
      return this.win.subarray(0, Math.min(len, this.win.length));
    }
  }

  const u16 = (b, o) => b[o] | (b[o + 1] << 8);
  const u32 = (b, o) => (b[o] | (b[o + 1] << 8) | (b[o + 2] << 16)) + b[o + 3] * 0x1000000;
  const u64 = (b, o) => u32(b, o) + u32(b, o + 4) * 0x100000000;
  const starts = (b, sig, at = 0) => sig.every((x, i) => b[at + i] === x);
  const zstSkippable = (magic) => magic >>> 4 === 0x184d2a5;

  // RAR 5's variable-length integers: 7 bits a byte, low bits first.
  function vint(b, o) {
    let v = 0;
    let mul = 1;
    for (let i = 0; i < 10; i++) {
      if (o + i >= b.length) throw new Fail(S.damaged('RAR header'));
      const x = b[o + i];
      v += (x & 0x7f) * mul;
      mul *= 128;
      if (!(x & 0x80)) return [v, o + i + 1];
    }
    throw new Fail(S.damaged('RAR header'));
  }

  // ---- Split sets -----------------------------------------------------------

  // Volume numbers as storage.rs names them: `.001`, `.part1.rar`, `.rar`
  // then `.r00` to `.r99` and `.s00` on, and a native split ZIP's `.z01`, ...,
  // `.zip`.
  function partOf(name) {
    let m;
    if ((m = /^(.*)\.(\d{3,})$/.exec(name))) return { set: 'num', stem: m[1], n: +m[2], width: m[2].length };
    if ((m = /^(.*)\.part(\d+)\.rar$/i.exec(name))) return { set: 'part', stem: m[1], n: +m[2], width: m[2].length };
    if ((m = /^(.*)\.z(\d{2,})$/i.exec(name))) return { set: 'zip', stem: m[1], n: +m[2] };
    if ((m = /^(.*)\.zip$/i.exec(name))) return { set: 'zip', stem: m[1], n: Infinity };
    if ((m = /^(.*)\.([r-y])(\d{2})$/i.exec(name))) {
      const letter = m[2].toLowerCase().charCodeAt(0) - 114;
      return { set: 'rar', stem: m[1], n: letter * 100 + +m[3] + 2 };
    }
    if ((m = /^(.*)\.rar$/i.exec(name))) return { set: 'rar', stem: m[1], n: 1 };
    return { set: 'single', stem: name, n: 1 };
  }

  // `width` is the zero padding the picked names use (.part01.rar, .0001).
  function partName(set, stem, n, width = 1) {
    switch (set) {
      case 'num': return `${stem}.${String(n).padStart(Math.max(3, width), '0')}`;
      case 'part': return `${stem}.part${String(n).padStart(width, '0')}.rar`;
      case 'zip': return n === Infinity ? `${stem}.zip` : `${stem}.z${String(n).padStart(2, '0')}`;
      case 'rar': {
        if (n === 1) return `${stem}.rar`;
        const k = n - 2;
        return `${stem}.${String.fromCharCode(114 + Math.floor(k / 100))}${String(k % 100).padStart(2, '0')}`;
      }
      default: return stem;
    }
  }

  // Orders the picked files into one set and lists the parts missing from
  // it. Returns { parts, kind, notes }; throws when they aren't one set.
  function buildSet(files) {
    const info = files.map((f) => ({ file: f, ...partOf(f.name) }));
    const notes = [];
    if (info.length === 1) {
      const p = info[0];
      // A lone name like clip.1080 is a file, not part 1080 of a set.
      if (p.set === 'num' && p.width > 3) Object.assign(p, { set: 'single', stem: p.file.name, n: 1 });
      if (p.set === 'zip' && p.n !== Infinity) {
        throw new Fail(S.missing(partName('zip', p.stem, Infinity)));
      }
      if (p.set === 'num') notes.push(S.onlyOne(p.file.name));
      if ((p.set === 'part' || p.set === 'num' || p.set === 'rar') && p.n > 1) {
        const want = [];
        for (let n = 1; n < p.n && want.length < 10; n++) want.push(partName(p.set, p.stem, n, p.width));
        throw new Fail(S.missing(want.join(', ')));
      }
      return { parts: [p], kind: p.set === 'zip' ? 'single' : p.set, notes };
    }
    const first = info[0];
    const key = (p) => `${p.set}\u0000${p.stem.toLowerCase()}`;
    if (first.set === 'single' || info.some((p) => key(p) !== key(first))) throw new Fail(S.notSet);
    info.sort((a, b) => a.n - b.n);
    for (let i = 1; i < info.length; i++) {
      if (info[i].n === info[i - 1].n) throw new Fail(S.duplicate(info[i].file.name));
    }
    const have = new Set(info.map((p) => p.n));
    const missing = [];
    const finite = info.filter((p) => p.n !== Infinity);
    const top = finite.length ? finite[finite.length - 1].n : 0;
    for (let n = 1; n <= top; n++) {
      if (!have.has(n)) missing.push(partName(first.set, first.stem, n, info[0].width));
    }
    if (first.set === 'zip' && !have.has(Infinity)) missing.push(partName('zip', first.stem, Infinity));
    if (missing.length) {
      const shown = missing.slice(0, 10).join(', ') + (missing.length > 10 ? ', ...' : '');
      throw new Fail(S.missing(shown));
    }
    return { parts: info, kind: first.set, notes };
  }

  // ---- Formats --------------------------------------------------------------

  async function sniff(src) {
    const h = await src.raw(0, 512);
    if (starts(h, [0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c])) return '7z';
    if (starts(h, [0x52, 0x61, 0x72, 0x21, 0x1a, 0x07, 0x01, 0x00])) return 'rar5';
    if (starts(h, [0x52, 0x61, 0x72, 0x21, 0x1a, 0x07, 0x00])) return 'rar4';
    if (starts(h, [0x1f, 0x8b])) return 'gz';
    if (starts(h, [0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00])) return 'xz';
    // pzstd writes a skippable frame before each compressed frame.
    const magic = u32(h, 0);
    if (magic === ZST_MAGIC || zstSkippable(magic)) return 'zst';
    if (starts(h, [0x42, 0x5a, 0x68])) return 'bz2';
    if (h.length === 512 && tarHeaderOk(h)) return 'tar';
    // ZIP, including self-extracting files, is found by its end record.
    return 'zip';
  }

  // Each unit: { start, size, file, stream, codec, packed, dataStart }.
  // `file` is false for folders and links; `stream` whether the engine may
  // free its bytes while it is extracted.

  async function readZip(src, set) {
    const last = set.parts[set.parts.length - 1];
    // A byte split (.zip.001) can cut the end record or its comment in
    // two. A native split (.z01) keeps the end record on the last disk.
    const start = Math.max(set.kind === 'num' ? 0 : last.start, src.size - (22 + 65535 + 20));
    const tailBytes = await src.raw(start, src.size - start);
    let e = -1;
    for (let i = tailBytes.length - 22; i >= 0; i--) {
      if (u32(tailBytes, i) !== 0x06054b50) continue;
      const end = i + 22 + u16(tailBytes, i + 20);
      // Don't accept a record that ended before the last part even began.
      if (end <= tailBytes.length && start + end > last.start) {
        e = i;
        break;
      }
    }
    if (e < 0) return null;
    const eocdAt = start + e;
    let disk = u16(tailBytes, e + 4);
    let cdDisk = u16(tailBytes, e + 6);
    let total = u16(tailBytes, e + 10);
    let cdSize = u32(tailBytes, e + 12);
    let cdOff = u32(tailBytes, e + 16);
    let recordAt = eocdAt;
    const split = set.kind === 'zip';
    const diskStart = (d) => (split ? (set.parts[d] ? set.parts[d].start : NaN) : 0);

    // A lone .zip may itself be the last disk. buildSet already checked
    // that any .z01, .z02, ... supplied form a consecutive prefix.
    const locator = e >= 20 && u32(tailBytes, e - 20) === 0x07064b50;
    const disks = disk === 0xffff && locator ? u32(tailBytes, e - 4) : disk + 1;
    if (last.set === 'zip' && disks !== set.parts.length) {
      const want = [];
      for (let n = set.parts.length; n < disks && want.length < 10; n++) {
        want.push(partName('zip', last.stem, n));
      }
      if (disks - set.parts.length > want.length) want.push('...');
      throw new Fail(want.length ? S.missing(want.join(', ')) : S.notSet);
    }

    if (total === 0xffff || cdSize === 0xffffffff || cdOff === 0xffffffff || disk === 0xffff) {
      if (locator) {
        const z64Disk = u32(tailBytes, e - 16);
        const z64Off = u64(tailBytes, e - 12);
        let at = diskStart(z64Disk) + z64Off;
        let r = await src.raw(at, 56);
        if (u32(r, 0) !== 0x06064b50 && !split) {
          // Data in front of the archive (a self-extracting stub) shifts
          // every offset by the same amount.
          at = eocdAt - 20 - 56;
          r = await src.raw(at, 56);
        }
        if (u32(r, 0) !== 0x06064b50) throw new Fail(S.damaged('ZIP64 end record'));
        recordAt = at;
        disk = u32(r, 16);
        cdDisk = u32(r, 20);
        total = u64(r, 32);
        cdSize = u64(r, 40);
        cdOff = u64(r, 48);
      }
    }
    if (cdSize > MAX_INDEX) throw new Fail(S.tooBig);

    let shift = 0;
    let cdAt = diskStart(cdDisk) + cdOff;
    let sig = await src.raw(cdAt, 4);
    if (total > 0 && (sig.length < 4 || u32(sig, 0) !== 0x02014b50) && !split) {
      shift = recordAt - cdSize - cdOff;
      cdAt += shift;
      sig = await src.raw(cdAt, 4);
    }
    if (total > 0 && (sig.length < 4 || u32(sig, 0) !== 0x02014b50)) {
      throw new Fail(S.damaged('central directory'));
    }
    const cd = await src.raw(cdAt, cdSize);
    const units = [];
    const notes = [];
    let encrypted = false;
    let p = 0;
    while (p + 46 <= cd.length && units.length < total) {
      if (u32(cd, p) !== 0x02014b50) throw new Fail(S.damaged('central directory'));
      const flags = u16(cd, p + 8);
      const method = u16(cd, p + 10);
      let packed = u32(cd, p + 20);
      let unpacked = u32(cd, p + 24);
      const nameLen = u16(cd, p + 28);
      const extraLen = u16(cd, p + 30);
      const commentLen = u16(cd, p + 32);
      let entryDisk = u16(cd, p + 34);
      const external = u32(cd, p + 38);
      let local = u32(cd, p + 42);
      const name = cd.subarray(p + 46, p + 46 + nameLen);
      let x = p + 46 + nameLen;
      const xEnd = x + extraLen;
      while (x + 4 <= xEnd) {
        const id = u16(cd, x);
        const len = u16(cd, x + 2);
        if (id === 0x0001) {
          let f = x + 4;
          if (unpacked === 0xffffffff) { unpacked = u64(cd, f); f += 8; }
          if (packed === 0xffffffff) { packed = u64(cd, f); f += 8; }
          if (local === 0xffffffff) { local = u64(cd, f); f += 8; }
          if (entryDisk === 0xffff) { entryDisk = u32(cd, f); }
        }
        x += 4 + len;
      }
      const end = name[name.length - 1];
      const dir = end === 0x2f || end === 0x5c || (external & 0x10) !== 0;
      const link = ((external >>> 16) & 0o170000) === 0o120000;
      if (flags & 1) encrypted = true;
      const start = diskStart(entryDisk) + local + shift;
      units.push({
        start,
        size: dir ? 0 : unpacked,
        file: !dir && !link,
        stream: !dir && !link && !(flags & 1) && (method === 0 || method === 8),
        codec: method === 0 ? 'stored' : 'deflate',
        packed,
        // The local header usually repeats the central one's name and extra.
        dataStart: start + 30 + nameLen + extraLen,
      });
      p = xEnd + commentLen;
    }
    if (encrypted) notes.push(S.encrypted);
    units.sort((a, b) => a.start - b.start);
    return { format: 'zip', units, top: src.size, tailStart: cdAt, notes };
  }

  function tarHeaderOk(h) {
    const stored = octal(h, 148, 8);
    if (stored === null) return false;
    let sum = 0;
    for (let i = 0; i < 512; i++) sum += i >= 148 && i < 156 ? 32 : h[i];
    return sum === stored;
  }

  async function emptyTar(src, set) {
    // An empty tar has two zero records and no header to check. Its name
    // distinguishes it from an ordinary file that starts with zero bytes.
    if ((set.kind !== 'single' && set.kind !== 'num') || !/\.tar$/i.test(set.parts[0].stem) || src.size < 1024) return false;
    return (await src.raw(0, 1024)).every((byte) => byte === 0);
  }

  function octal(b, o, len) {
    let s = '';
    for (let i = o; i < o + len; i++) {
      const c = b[i];
      if (c === 0 || c === 32) {
        if (s) break;
        continue;
      }
      if (c < 48 || c > 55) return null;
      s += String.fromCharCode(c);
    }
    return s ? parseInt(s, 8) : 0;
  }

  // Sizes too large for octal are base-256: the high bit set, big endian.
  function tarNumber(b, o, len) {
    if (b[o] & 0x80) {
      let v = b[o] & 0x3f;
      for (let i = o + 1; i < o + len; i++) v = v * 256 + b[i];
      return v;
    }
    const v = octal(b, o, len);
    if (v === null) throw new Fail(S.damaged('tar header'));
    return v;
  }

  // A pax value can contain newlines. The length includes its own digits
  // and counts bytes, so find each record's end before decoding any text.
  function* paxRecords(data) {
    const bad = () => new Fail(S.damaged('tar header'));
    const decoder = new TextDecoder();
    let start = 0;
    while (start < data.length) {
      let space = start;
      let len = 0;
      while (data[space] >= 48 && data[space] <= 57) {
        len = len * 10 + data[space++] - 48;
      }
      const end = start + len;
      if (space === start || data[space] !== 32 || end <= space + 2 || end > data.length || data[end - 1] !== 10) throw bad();
      const field = decoder.decode(data.subarray(space + 1, end - 1));
      const eq = field.indexOf('=');
      if (eq < 1 || field.slice(0, eq).includes('\n')) throw bad();
      yield [field.slice(0, eq), field.slice(eq + 1)];
      start = end;
    }
  }

  async function readTar(src, progress) {
    const units = [];
    // As in tar.rs: a unit starts where the previous entry ended, so long
    // name and pax records belong to the entry they describe.
    let end = 0;
    let pos = 0;
    let paxSize = null;
    let paxReal = null;
    let paxSparse = false;
    let sparse = false;
    let needsEntry = false;
    while (pos < src.size) {
      const h = await src.read(pos, 512);
      // The end markers may be missing, but a nonzero header needs a full block.
      if (h.every((x) => x === 0)) break;
      if (h.length < 512) throw new Fail(S.incompleteTar);
      if (!tarHeaderOk(h)) throw new Fail(S.damaged('tar header'));
      const type = String.fromCharCode(h[156]);
      const stored = tarNumber(h, 124, 12);
      if (type === 'x' || type === 'g' || type === 'L' || type === 'K') {
        const next = pos + 512 + Math.ceil(stored / 512) * 512;
        if (next > src.size) throw new Fail(S.incompleteTar);
        if (type !== 'g') needsEntry = true;
        if (type === 'x') {
          if (stored > MiB) throw new Fail(S.tooBig);
          const data = await src.read(pos + 512, stored);
          if (data.length !== stored) throw new Fail(S.damaged('tar header'));
          for (const [key, value] of paxRecords(data)) {
            if (key.startsWith('GNU.sparse.')) paxSparse = true;
            if (!/^\d+$/.test(value)) continue;
            if (key === 'size' && paxSize === null) paxSize = +value;
            // A pax sparse file: size= is what is stored, the file is larger.
            if ((key === 'GNU.sparse.realsize' || key === 'GNU.sparse.size') && paxReal === null) paxReal = +value;
          }
        }
        pos = next;
        continue;
      }
      const dataLen = type === 'S' ? stored : paxSize ?? stored;
      let real = paxReal ?? dataLen;
      if (type === 'S') real = tarNumber(h, 483, 12);
      const file = type === '0' || type === '\0' || type === '7' || type === 'S';
      if (file && (type === 'S' || paxSparse)) sparse = true;
      const start = end;
      pos += 512;
      // An old GNU sparse header with more map entries than fit is followed
      // by extension blocks, each saying in byte 504 whether another follows.
      if (type === 'S' && h[482]) {
        let more = 1;
        while (more) {
          if (pos + 512 > src.size) throw new Fail(S.incompleteTar);
          more = (await src.read(pos, 512))[504];
          pos += 512;
        }
      }
      end = pos + Math.ceil(dataLen / 512) * 512;
      if (end > src.size) throw new Fail(S.incompleteTar);
      units.push({
        start,
        size: file ? real : 0,
        file,
        stream: file && type !== 'S',
        codec: 'stored',
        packed: dataLen,
        dataStart: pos,
      });
      pos = end;
      needsEntry = false;
      paxSize = null;
      paxReal = null;
      paxSparse = false;
      if (units.length > MAX_ENTRIES) throw new Fail(S.tooMany);
      if (units.length % 5000 === 0) progress(units.length);
    }
    if (needsEntry) throw new Fail(S.incompleteTar);
    return { format: 'tar', units, top: src.size, tailStart: end, refuse: sparse ? 'sparse' : null, notes: [] };
  }

  async function readRar5(src, set, progress) {
    const vols = set.kind === 'part' || set.kind === 'rar' ? set.parts : [{ start: 0, file: { size: src.size } }];
    const files = [];
    const st = { solid: false, links: false, encrypted: false, more: false, sizeUnknown: false };
    for (const v of vols) {
      const len = v.file.size;
      let pos = 8;
      st.more = false;
      while (pos < len) {
        const pre = await src.read(v.start + pos, 7);
        const [hsize, after] = vint(pre, 4);
        if (hsize < 2 || hsize > 2 * MiB) throw new Fail(S.damaged('RAR header'));
        const hAt = v.start + pos + after;
        const h = await src.read(hAt, hsize);
        if (h.length < hsize) throw new Fail(S.missingLater);
        let o = 0;
        let type; let flags; let extra = 0; let data = 0;
        [type, o] = vint(h, o);
        [flags, o] = vint(h, o);
        if (flags & 1) [extra, o] = vint(h, o);
        if (flags & 2) [data, o] = vint(h, o);
        if (type === 4) return { format: 'rar5', units: null, encNames: true, top: src.size, notes: [] };
        if (type === 1) {
          let arch;
          [arch, o] = vint(h, o);
          if (arch & 4) st.solid = true;
        } else if (type === 2) {
          let fflags; let unp; let comp;
          [fflags, o] = vint(h, o);
          [unp, o] = vint(h, o);
          [, o] = vint(h, o);
          if (fflags & 2) o += 4;
          if (fflags & 4) o += 4;
          [comp, o] = vint(h, o);
          let enc = false;
          let link = false;
          for (let r = hsize - extra; r < hsize;) {
            const [rsize, ro] = vint(h, r);
            const [rtype] = vint(h, ro);
            if (rtype === 1) enc = true;
            if (rtype === 5) link = true;
            r = ro + rsize;
          }
          const dir = (fflags & 1) !== 0;
          if (fflags & 8) st.sizeUnknown = true;
          if (link) st.links = true;
          if (enc) st.encrypted = true;
          if (comp & 0x40) st.solid = true;
          if (flags & 8 && files.length) {
            // The rest of a file that began in an earlier volume.
            files[files.length - 1].pieces++;
          } else {
            files.push({
              start: v.start + pos,
              size: dir ? 0 : unp,
              dir,
              link,
              enc,
              stored: ((comp >> 7) & 7) === 0,
              crc: (fflags & 4) !== 0,
              packed: data,
              dataStart: hAt + hsize,
              pieces: 1,
            });
          }
        } else if (type === 5) {
          let end;
          [end, o] = vint(h, o);
          st.more = (end & 1) !== 0;
          break;
        }
        pos += after + hsize + data;
        if (files.length % 5000 === 0) progress(files.length);
        if (files.length > MAX_ENTRIES) throw new Fail(S.tooMany);
      }
    }
    return rarResult('rar5', files, st, src);
  }

  async function readRar4(src, set, progress) {
    const vols = set.kind === 'part' || set.kind === 'rar' ? set.parts : [{ start: 0, file: { size: src.size } }];
    const files = [];
    const st = { solid: false, links: false, encrypted: false, more: false, sizeUnknown: false };
    for (const v of vols) {
      const len = v.file.size;
      let pos = 7;
      st.more = false;
      while (pos + 7 <= len) {
        const h0 = await src.read(v.start + pos, 7);
        const type = h0[2];
        const flags = u16(h0, 3);
        const hsize = u16(h0, 5);
        if (hsize < 7) throw new Fail(S.damaged('RAR header'));
        const h = await src.read(v.start + pos, hsize);
        let add = 0;
        if (type === 0x74 || type === 0x7a) {
          if (hsize < 32) throw new Fail(S.damaged('RAR header'));
          add = u32(h, 7) + (flags & 0x100 ? u32(h, 32) * 0x100000000 : 0);
        } else if (flags & 0x8000) {
          add = u32(h, 7);
        }
        if (type === 0x73) {
          if (flags & 0x80) return { format: 'rar4', units: null, encNames: true, top: src.size, notes: [] };
          if (flags & 0x08) st.solid = true;
        } else if (type === 0x74) {
          const unp = u32(h, 11) + (flags & 0x100 ? u32(h, 36) * 0x100000000 : 0);
          const dir = (flags & 0xe0) === 0xe0;
          const host = h[15];
          const attr = u32(h, 28);
          const link = host === 3 && (attr & 0o170000) === 0o120000;
          if (flags & 0x04) st.encrypted = true;
          if (flags & 0x10) st.solid = true;
          if (link) st.links = true;
          if (flags & 0x01 && files.length) {
            files[files.length - 1].pieces++;
          } else {
            files.push({
              start: v.start + pos,
              size: dir ? 0 : unp,
              dir,
              link,
              enc: (flags & 0x04) !== 0,
              stored: h[25] === 0x30,
              crc: true,
              packed: add,
              dataStart: v.start + pos + hsize,
              pieces: 1,
            });
          }
        } else if (type === 0x7b) {
          st.more = (flags & 1) !== 0;
          break;
        }
        pos += hsize + add;
        if (files.length % 5000 === 0) progress(files.length);
        if (files.length > MAX_ENTRIES) throw new Fail(S.tooMany);
      }
    }
    return rarResult('rar4', files, st, src);
  }

  function rarResult(format, files, st, src) {
    if (st.more) throw new Fail(S.missingLater);
    const notes = [];
    if (st.encrypted) notes.push(S.encrypted);
    const units = files.map((f) => ({
      start: f.start,
      size: f.size,
      file: !f.dir && !f.link,
      // As rar.rs streams: stored, unencrypted, in one piece, with a CRC.
      stream: !f.dir && !f.link && !f.enc && f.stored && f.pieces === 1 && f.crc && f.packed === f.size,
      codec: 'stored',
      packed: f.packed,
      dataStart: f.dataStart,
    }));
    return {
      format,
      units,
      top: src.size,
      // RAR has no central index; nothing is saved first.
      tailStart: src.size,
      refuse: st.solid ? 'solid' : st.links ? 'links' : null,
      notes,
    };
  }

  // The 7z header's own numbers: the leading one bits of the first byte say
  // how many more bytes follow (little endian), and the rest of its bits are
  // the top of the value.
  class Bytes7z {
    constructor(b) {
      this.b = b;
      this.o = 0;
    }

    byte() {
      if (this.o >= this.b.length) throw bad7z();
      return this.b[this.o++];
    }

    skip(n) {
      if (n > this.b.length - this.o) throw bad7z();
      this.o += n;
    }

    num() {
      const first = this.byte();
      let mask = 0x80;
      let v = 0;
      for (let i = 0; i < 8; i++) {
        if (!(first & mask)) return check7z(v + (first & (mask - 1)) * 2 ** (8 * i));
        v += this.byte() * 2 ** (8 * i);
        mask >>= 1;
      }
      return check7z(v);
    }

    // A count of things that each take at least `each` bytes further on, so
    // a damaged count can't make the loops below run long.
    count(each = 1) {
      const n = this.num();
      if (n > MAX_ENTRIES) throw new Fail(S.tooMany);
      if (n * each > this.b.length - this.o) throw bad7z();
      return n;
    }

    bits(n) {
      if (Math.ceil(n / 8) > this.b.length - this.o) throw bad7z();
      const out = new Array(n);
      let cur = 0;
      for (let i = 0; i < n; i++) {
        if (i % 8 === 0) cur = this.byte();
        out[i] = !!(cur & (0x80 >> (i % 8)));
      }
      return out;
    }

    // CRCs: an all-defined byte, or a bit per item, then 4 bytes per defined
    // one. Returns which are defined.
    digests(n) {
      const defined = this.byte() ? new Array(n).fill(true) : this.bits(n);
      this.skip(4 * defined.filter(Boolean).length);
      return defined;
    }
  }

  const bad7z = () => new Fail(S.damaged('7z header'));
  function check7z(v) {
    if (v > Number.MAX_SAFE_INTEGER) throw bad7z();
    return v;
  }

  let crcTable = null;
  function crc32(b) {
    if (!crcTable) {
      crcTable = new Uint32Array(256);
      for (let n = 0; n < 256; n++) {
        let c = n;
        for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
        crcTable[n] = c >>> 0;
      }
    }
    let c = 0xffffffff;
    for (let i = 0; i < b.length; i++) c = crcTable[(c ^ b[i]) & 0xff] ^ (c >>> 8);
    return (c ^ 0xffffffff) >>> 0;
  }

  // One folder (a solid block): its coders and how their streams are bound.
  // Returns how many unpack sizes it lists and which of them is its output,
  // the one stream no bind pair feeds into another coder.
  function folder7z(r) {
    const coders = r.num();
    if (coders < 1 || coders > 64) throw bad7z();
    let ins = 0;
    let outs = 0;
    for (let i = 0; i < coders; i++) {
      const flags = r.byte();
      if (flags & 0xc0) throw bad7z();
      r.skip(flags & 0x0f);
      if (flags & 0x10) {
        ins += r.num();
        outs += r.num();
      } else {
        ins++;
        outs++;
      }
      if (ins > 64 || outs > 64) throw bad7z();
      if (flags & 0x20) r.skip(r.num());
    }
    if (outs < 1) throw bad7z();
    const bound = new Set();
    for (let i = 0; i < outs - 1; i++) {
      r.num();
      bound.add(r.num());
    }
    const packed = ins - (outs - 1);
    if (packed < 1) throw bad7z();
    if (packed > 1) for (let i = 0; i < packed; i++) r.num();
    let main = 0;
    while (main < outs && bound.has(main)) main++;
    if (main === outs) throw bad7z();
    return { outs, main, unpack: 0, crc: false };
  }

  // MainStreamsInfo. Returns the size of every file that has data, in order.
  function streams7z(r) {
    let folders = [];
    let id = r.num();
    if (id === 0x06) {
      r.num();
      const n = r.count();
      for (;;) {
        id = r.num();
        if (id === 0x00) break;
        if (id === 0x09) for (let i = 0; i < n; i++) r.num();
        else if (id === 0x0a) r.digests(n);
        else throw bad7z();
      }
      id = r.num();
    }
    if (id === 0x07) {
      if (r.num() !== 0x0b) throw bad7z();
      const n = r.count(2);
      if (r.byte() !== 0) throw bad7z();
      for (let i = 0; i < n; i++) folders.push(folder7z(r));
      if (r.num() !== 0x0c) throw bad7z();
      for (const f of folders) {
        for (let j = 0; j < f.outs; j++) {
          const v = r.num();
          if (j === f.main) f.unpack = v;
        }
      }
      for (;;) {
        id = r.num();
        if (id === 0x00) break;
        if (id !== 0x0a) throw bad7z();
        r.digests(folders.length).forEach((d, i) => { folders[i].crc = d; });
      }
      id = r.num();
    }
    let per = folders.map(() => 1);
    const sizes = [];
    if (id === 0x08) {
      id = r.num();
      if (id === 0x0d) {
        per = folders.map(() => r.count());
        id = r.num();
      }
      const withSizes = id === 0x09;
      for (let i = 0; i < folders.length; i++) {
        if (per[i] === 0) continue;
        let left = folders[i].unpack;
        if (per[i] > 1 && !withSizes) throw bad7z();
        for (let j = 1; j < per[i]; j++) {
          const v = r.num();
          left -= v;
          sizes.push(v);
        }
        if (left < 0) throw bad7z();
        sizes.push(left);
      }
      if (withSizes) id = r.num();
      while (id !== 0x00) {
        if (id !== 0x0a) throw bad7z();
        let n = 0;
        for (let i = 0; i < folders.length; i++) if (per[i] !== 1 || !folders[i].crc) n += per[i];
        r.digests(n);
        id = r.num();
      }
      id = r.num();
    } else {
      for (const f of folders) sizes.push(f.unpack);
    }
    if (id !== 0x00) throw bad7z();
    return sizes;
  }

  // The end header, when 7-Zip wrote it as is (-mhc=off). Returns the size
  // of every file and how many entries there are, folders included.
  function header7z(h) {
    const r = new Bytes7z(h);
    if (r.num() !== 0x01) throw bad7z();
    let id = r.num();
    if (id === 0x02) {
      while (r.num() !== 0x00) r.skip(r.num());
      id = r.num();
    }
    // AdditionalStreamsInfo: 7-Zip never writes it.
    if (id === 0x03) throw bad7z();
    let sizes = [];
    if (id === 0x04) {
      sizes = streams7z(r);
      id = r.num();
    }
    let entries = sizes.length;
    if (id === 0x05) {
      entries = r.count();
      let empty = 0;
      for (;;) {
        const type = r.num();
        if (type === 0x00) break;
        const len = r.num();
        if (len > h.length - r.o) throw bad7z();
        if (type === 0x0e) {
          const sub = new Bytes7z(h.subarray(r.o, r.o + len));
          empty = sub.bits(entries).filter(Boolean).length;
        }
        r.skip(len);
      }
      if (entries - empty !== sizes.length) throw bad7z();
      id = r.num();
    }
    if (id !== 0x00) throw bad7z();
    return { sizes, entries };
  }

  // The start header gives where the end header is; 7-Zip compresses that
  // by default (kEncodedHeader), and decoding LZMA is beyond this page, so
  // then the size has to come from the person.
  async function read7z(src) {
    const h = await src.raw(0, 32);
    if (h.length < 32 || crc32(h.subarray(12, 32)) !== u32(h, 8)) throw bad7z();
    const next = u64(h, 12);
    const nextSize = u64(h, 20);
    const want = 32 + next + nextSize;
    if (want > src.size) throw new Fail(S.truncated(size(want), size(src.size)));
    const a = { format: '7z', units: null, top: src.size, tailStart: 32 + next, unpacked: null, notes: [] };
    if (nextSize === 0) {
      Object.assign(a, { unpacked: 0, disk: 0, entries: 0, exact: true });
      return a;
    }
    if (nextSize > MAX_INDEX) throw new Fail(S.tooBig);
    const end = await src.raw(32 + next, nextSize);
    if (crc32(end) !== u32(h, 28)) throw bad7z();
    if (end[0] === 0x17) {
      a.notes.push(S.sevenZEncoded);
      return a;
    }
    const { sizes, entries } = header7z(end);
    a.unpacked = sizes.reduce((s, n) => s + n, 0);
    a.disk = sizes.reduce((s, n) => s + onDisk(n), 0);
    a.entries = entries;
    a.exact = true;
    a.notes.push(S.sevenZ);
    return a;
  }

  // A compressed tar has no file list, but xz, zstd and gzip each record how
  // much they unpack to. `unpacked` is that total, or null when it isn't
  // known; it counts the whole tar stream, headers and padding included.
  async function readCompressed(src, kind, progress) {
    const a = { format: 'ctar', units: null, top: src.size, tailStart: src.size, unpacked: null, notes: [] };
    if (kind === 'xz') {
      a.unpacked = await xzSize(src);
      a.notes.push(S.ctarXz);
    } else if (kind === 'zst') {
      a.unpacked = await zstSize(src, progress);
      a.notes.push(a.unpacked === null ? S.ctarZstUnknown : S.ctarZst);
    } else if (kind === 'gz') {
      // ISIZE: the last member's size modulo 2^32. A file this large unpacks
      // to more than 4 GiB, so the field has wrapped.
      if (src.size >= 4 * GiB) {
        a.notes.push(S.ctarGzBig);
      } else {
        if (src.size < 18) throw new Fail(S.damaged('gzip'));
        a.unpacked = u32(await src.raw(src.size - 4, 4), 0);
        a.notes.push(S.ctarGz);
      }
    } else {
      a.notes.push(S.compressedTar);
    }
    if (a.unpacked !== null) a.notes.push(S.ctarBlocks);
    return a;
  }

  // xz's variable-length integers: 7 bits a byte, low bits first.
  function vli(b, o) {
    let v = 0;
    let mul = 1;
    for (let i = 0; i < 9 && o + i < b.length; i++) {
      const x = b[o + i];
      v += (x & 0x7f) * mul;
      mul *= 128;
      if (!(x & 0x80)) return [v, o + i + 1];
    }
    throw new Fail(S.damaged('xz index'));
  }

  // Walks the streams from the end: each one ends in a 12-byte footer giving
  // the size of its index, which lists every block's unpadded and unpacked
  // size. Streams may be followed by zero padding in steps of 4 bytes.
  async function xzSize(src) {
    const bad = () => new Fail(S.damaged('xz index'));
    let pos = src.size;
    let total = 0;
    while (pos > 0) {
      let pad = 0;
      while (pos >= 4 && u32(await src.raw(pos - 4, 4), 0) === 0) {
        pos -= 4;
        if ((pad += 4) > MiB) throw bad();
      }
      if (pos < 24) throw bad();
      const foot = await src.raw(pos - 12, 12);
      if (foot[10] !== 0x59 || foot[11] !== 0x5a) throw bad();
      const indexSize = (u32(foot, 4) + 1) * 4;
      if (indexSize > MAX_INDEX) throw new Fail(S.tooBig);
      const indexAt = pos - 12 - indexSize;
      if (indexAt < 12) throw bad();
      const idx = await src.raw(indexAt, indexSize);
      if (idx[0] !== 0) throw bad();
      let [n, o] = vli(idx, 1);
      if (n > MAX_ENTRIES) throw new Fail(S.tooMany);
      let blocks = 0;
      for (let i = 0; i < n; i++) {
        let unpadded;
        let unpacked;
        [unpadded, o] = vli(idx, o);
        [unpacked, o] = vli(idx, o);
        blocks += Math.ceil(unpadded / 4) * 4;
        total += unpacked;
      }
      const start = indexAt - blocks - 12;
      if (start < 0) throw bad();
      if (!starts(await src.raw(start, 6), [0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00])) throw bad();
      pos = start;
    }
    return total;
  }

  // Walks the frames from the start, adding up Frame_Content_Size. Reaching
  // the next frame means stepping over each block by its 3-byte header, so
  // only those few bytes are read. Returns null at the first frame without a
  // size.
  async function zstSize(src, progress) {
    const bad = () => new Fail(S.damaged('zstd frame'));
    let pos = 0;
    let total = 0;
    let steps = 0;
    while (pos < src.size) {
      if (pos + 8 > src.size) throw bad();
      const h = await src.raw(pos, 18);
      const magic = u32(h, 0);
      if (zstSkippable(magic)) {
        // A skippable frame: 4-byte size, then that many bytes.
        pos += 8 + u32(h, 4);
        continue;
      }
      if (magic !== ZST_MAGIC) throw bad();
      const fhd = h[4];
      const single = (fhd >> 5) & 1;
      const fcsFlag = fhd >> 6;
      const fcsLen = [single, 2, 4, 8][fcsFlag];
      if (fcsLen === 0) return null;
      let o = 5 + (single ? 0 : 1) + [0, 1, 2, 4][fhd & 3];
      if (o + fcsLen > h.length) throw bad();
      let fcs;
      if (fcsLen === 1) fcs = h[o];
      else if (fcsLen === 2) fcs = u16(h, o) + 256;
      else if (fcsLen === 4) fcs = u32(h, o);
      else fcs = u64(h, o);
      total += fcs;
      pos += o + fcsLen;
      for (;;) {
        if (pos + 3 > src.size) throw bad();
        const b = await src.raw(pos, 3);
        const bh = b[0] | (b[1] << 8) | (b[2] << 16);
        const type = (bh >> 1) & 3;
        if (type === 3) throw bad();
        pos += 3 + (type === 1 ? 1 : bh >>> 3);
        if (++steps % 5000 === 0) progress(steps);
        if (steps > MAX_ENTRIES) throw new Fail(S.tooMany);
        if (bh & 1) break;
      }
      if (fhd & 4) pos += 4;
    }
    if (pos !== src.size) throw bad();
    return total;
  }

  // ---- The three figures ------------------------------------------------------

  const onDisk = (n) => Math.ceil(n / 4096) * 4096;

  // Job::space_needed with the archive freed on the output's drive: the most
  // free space the run consumes beyond what is free when it starts.
  function inPlace(a, margin) {
    const units = a.units;
    const tail = a.top - a.tailStart;
    let extra = Math.max(0, tail);
    let peak = extra;
    for (let i = units.length - 1; i >= 0; i--) {
      const u = units[i];
      const end = i === units.length - 1 ? a.top : units[i + 1].start;
      const span = end - u.start;
      const out = onDisk(u.size);
      if (margin !== null && u.stream && u.size >= THRESHOLD) {
        const dataLeft = u.packed;
        const slack = u.codec === 'deflate' ? Math.floor(out / 1024) : 0;
        const step = STEP + BUF + 2 * margin;
        const rise = Math.min(out, Math.max(0, out - dataLeft) + slack + step);
        peak = Math.max(peak, extra + rise);
      } else {
        peak = Math.max(peak, extra + out);
      }
      extra += out - span;
    }
    return peak;
  }

  // ---- State and rendering ------------------------------------------------

  let analysis = null;
  let token = 0;

  function el(tag, cls, text) {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text !== undefined) e.textContent = text;
    return e;
  }

  // `say` is the short text for screen readers; the results themselves are
  // not a live region, so typing doesn't re-announce them.
  function show(nodes, say) {
    out.replaceChildren(...nodes);
    if (say !== undefined && status.textContent !== say) status.textContent = say;
  }

  function parseAmount(input, unit) {
    let t = String(input.value).trim().replace(/\s/g, '');
    // 1,500 or 1,500.5 is thousands; a lone comma is a decimal point (1,5).
    t = /^\d{1,3}(,\d{3})+(\.\d*)?$/.test(t) ? t.replace(/,/g, '') : t.replace(',', '.');
    if (!/^[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:e[+-]?\d+)?$/i.test(t)) return null;
    const bytes = Number(t) * unitScale(unit.value);
    return Number.isFinite(bytes) && bytes >= 0 ? bytes : null;
  }

  function render() {
    if (!analysis) return;
    const a = analysis;
    const typed = parseAmount(sizeIn, sizeUnitIn);
    const free = parseAmount(freeIn, unitIn);
    const margin = MARGINS[fsIn.value] ?? null;
    const punch = margin !== null;
    const same = sameIn.checked;
    const nodes = [];
    const notes = [...a.notes];

    const known = a.units !== null && a.units !== undefined;
    const is7z = a.format === '7z';
    // A 7z whose header the page read has an exact total; no box to type in.
    const exact = known || a.exact === true;
    sizeRow.hidden = exact;
    let contents;
    // A compressed tar's total from its own metadata: still an estimate.
    let fromMeta = false;
    const fromInput = !exact && typed !== null;
    if (known) {
      contents = a.units.reduce((s, u) => s + u.size, 0);
    } else if (fromInput) {
      contents = typed;
    } else if (a.unpacked !== null && a.unpacked !== undefined) {
      contents = a.unpacked;
      fromMeta = !a.exact;
    } else {
      contents = null;
    }

    const fname = S.format[a.format] || a.format;
    nodes.push(el('p', 'space-summary', contents === null
      ? S.summaryNoSize(fname, size(a.top), a.parts)
      : S.summary(fname, known ? a.units.length : a.entries ?? null, size(contents) + (fromMeta ? S.fromMeta : fromInput ? S.fromInput : ''), size(a.top), a.parts)));

    const fat32Blocked = known && fsIn.value === 'fat32'
      ? a.units.filter((u) => u.file && u.size >= FAT32_MAX).length : 0;
    if (fat32Blocked) notes.push(S.fat32(fat32Blocked));
    if (a.encNames) notes.push(S.encNames);
    if (notes.length) {
      const ul = el('ul', 'space-notes');
      for (const n of notes) ul.append(el('li', '', n));
      nodes.push(ul);
    }

    if (contents === null) {
      nodes.push(el('p', '', S.typeSize));
      nodes.push(el('p', 'space-read', S.readBytes(size(a.bytes))));
      show(nodes, `${nodes[0].textContent} ${S.typeSize}`);
      return;
    }

    const normal = known ? a.units.reduce((s, u) => s + onDisk(u.size), 0) : a.disk ?? contents;
    const temp = 2 * normal;
    let hz = null;
    const hzNotes = [];
    if (a.refuse === 'links') {
      hzNotes.push(S.linksRar);
    } else if (a.refuse === 'sparse') {
      hzNotes.push(S.sparseTar);
    } else if (!same) {
      hz = known ? normal + Math.max(0, a.top - a.tailStart) : normal;
      hzNotes.push(S.hzOther);
    } else if (a.format === 'ctar') {
      if (!punch) {
        hz = contents;
        hzNotes.push(S.hzCtarFat);
      } else {
        hzNotes.push(S.hzCtar);
      }
    } else if (is7z) {
      hz = normal + Math.max(0, a.top - a.tailStart);
      hzNotes.push(S.hz7z);
    } else if (!known) {
      hzNotes.push(S.exact);
    } else if (a.refuse === 'solid') {
      hz = normal;
      hzNotes.push(S.solidRar);
    } else {
      hz = inPlace(a, margin);
      hzNotes.push(S.peakHz);
      if (punch) {
        const whole = inPlace(a, null);
        if (whole > hz) hzNotes.push(S.hzStream(size(whole)));
      }
    }
    hzNotes.push(S.reserve);

    const scale = Math.max(normal, temp, hz || 0, free || 0, 1);
    // Even an exact 7z total leaves per-file allocation and solid blocks
    // unknown. Neither metadata for a compressed tar nor a typed total
    // gives us a file list to round to disk blocks.
    const rough = is7z || fromMeta || fromInput;
    // Space requirements still help when picking another drive, but free
    // space cannot make a file larger than the destination's limit fit.
    const showVerdict = !rough && !fat32Blocked;
    const normalBar = bar(S.normal, normal, rough ? S.about : S.needs, [S.peakNormal(size(a.top), size(normal))], free, scale, false, 'normal', showVerdict);
    const tempBar = bar(S.temp, temp, S.about, [S.peakTemp(size(a.top), size(normal))], free, scale, false, 'temp', showVerdict);
    const hzBar = bar(S.hz, hz, S.about, hzNotes, free, scale, true, 'hz', showVerdict);
    const bars = el('div', 'space-bars');
    bars.append(normalBar, tempBar, hzBar);
    nodes.push(bars);
    if (showVerdict && free === null) nodes.push(el('p', '', S.noFree));
    const verdict = is7z ? S.sevenZVerdict : rough ? S.ctarVerdict : null;
    nodes.push(el('p', '', verdict || S.exact));
    nodes.push(el('p', 'space-read', S.readBytes(size(a.bytes))));
    // The live region gets one short line: the summary and HatchZip's figure.
    const hzLine = hzBar.querySelector('.space-need');
    const summary = `${nodes[0].textContent} ${S.hz}${zh ? '：' : ': '}${hzLine ? hzLine.textContent : hzNotes[0]}`;
    const announcement = fat32Blocked ? S.fat32(fat32Blocked) : verdict;
    show(nodes, announcement ? `${summary}${zh ? '。' : '. '}${announcement}` : summary);
  }

  function bar(label, need, phrase, notes, free, scale, isHz, cls, showVerdict) {
    const box = el('div', `space-bar space-${cls}`);
    box.append(el('h3', '', label));
    if (need !== null) {
      const track = el('div', 'space-track');
      track.setAttribute('aria-hidden', 'true');
      const fill = el('span', 'space-fill');
      fill.style.width = `${(need / scale) * 100}%`;
      track.append(fill);
      if (free !== null) {
        const mark = el('span', 'space-mark');
        mark.style.left = `${Math.min(100, (free / scale) * 100)}%`;
        track.append(mark);
      }
      box.append(track);
      const line = el('p', 'space-need');
      line.append(el('strong', '', phrase(size(need))));
      if (free !== null && showVerdict) {
        let verdict;
        if (!isHz) {
          verdict = free >= need ? S.fits(size(free - need)) : S.short(size(need - free));
        } else if (free >= need + RESERVE) {
          verdict = S.fitsHz(size(free - need - RESERVE));
        } else if (free >= need) {
          verdict = S.tightHz(size(free - need));
        } else {
          verdict = S.short(size(need + RESERVE - free));
        }
        line.append(' ', el('span', free >= need ? 'space-ok' : 'space-no', verdict));
      }
      box.append(line);
    }
    for (const n of notes) box.append(el('p', 'note', n));
    return box;
  }

  async function analyze() {
    const files = Array.from(filesIn.files || []);
    const mine = ++token;
    analysis = null;
    if (!files.length) {
      show([], '');
      return;
    }
    show([el('p', '', S.reading)], S.reading);
    const progress = (n) => {
      if (mine === token) show([el('p', '', S.readingN(count.format(n)))]);
    };
    try {
      const set = buildSet(files);
      const src = new Source(set.parts);
      const kind = await sniff(src);
      let a;
      if (kind === 'zip') {
        a = await readZip(src, set);
        if (!a && await emptyTar(src, set)) a = await readTar(src, progress);
        if (!a) throw new Fail(set.parts.length > 1 || set.kind === 'num' ? S.missingLater : S.unknown);
      } else if (kind === 'tar') a = await readTar(src, progress);
      else if (kind === 'rar5') a = await readRar5(src, set, progress);
      else if (kind === 'rar4') a = await readRar4(src, set, progress);
      else if (kind === '7z') a = await read7z(src);
      else a = await readCompressed(src, kind, progress);
      if (mine !== token) return;
      a.notes = [...set.notes, ...a.notes];
      a.parts = set.parts.length;
      a.bytes = src.bytes;
      analysis = a;
      render();
    } catch (err) {
      if (mine !== token) return;
      const msg = err instanceof Fail ? err.message : S.damaged(String(err && err.message));
      show([el('p', 'space-no', msg)], msg);
    }
  }

  form.addEventListener('submit', (e) => e.preventDefault());
  filesIn.addEventListener('change', () => {
    sizeIn.value = '';
    sizeRow.hidden = true;
    analyze();
  });
  let typing = 0;
  const later = () => {
    clearTimeout(typing);
    typing = setTimeout(render, 300);
  };
  for (const input of [freeIn, sizeIn]) input.addEventListener('input', later);
  for (const input of [unitIn, fsIn, sameIn, sizeUnitIn]) input.addEventListener('change', render);
  if (filesIn.files && filesIn.files.length) analyze();
})();
