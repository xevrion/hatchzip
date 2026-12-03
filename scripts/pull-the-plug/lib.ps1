# Shared by make-fixture.ps1 and run.ps1. Windows PowerShell 5.1 and
# PowerShell 7 compatible.

if (-not ('PullThePlug' -as [type])) {
    # C# 5, which Windows PowerShell 5.1 compiles. The generator writes the
    # same bytes as make-fixture.sh: AES-256-CTR keystream with the counter
    # starting at zero, as `openssl enc -aes-256-ctr -iv 0` produces it.
    Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.IO;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;

public static class PullThePlug {
    public static string Hex(byte[] b) {
        var sb = new StringBuilder(b.Length * 2);
        foreach (var x in b) sb.Append(x.ToString("x2"));
        return sb.ToString();
    }

    static byte[] FromHex(string h) {
        var b = new byte[h.Length / 2];
        for (int i = 0; i < b.Length; i++) b[i] = Convert.ToByte(h.Substring(2 * i, 2), 16);
        return b;
    }

    public static string Sha256Str(string s) {
        using (var h = SHA256.Create()) return Hex(h.ComputeHash(Encoding.UTF8.GetBytes(s)));
    }

    public static string Sha256File(string path) {
        using (var h = SHA256.Create())
        using (var f = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.Read, 1 << 20))
            return Hex(h.ComputeHash(f));
    }

    // With text, each byte b becomes letter b mod 16 of a-p.
    public static void Generate(string path, string keyHex, long size, bool text) {
        const string alpha = "abcdefghijklmnop";
        const int chunk = 1 << 20;
        using (var aes = Aes.Create()) {
            aes.Mode = CipherMode.ECB;
            aes.Padding = PaddingMode.None;
            aes.Key = FromHex(keyHex);
            using (var enc = aes.CreateEncryptor())
            using (var fs = new FileStream(path, FileMode.CreateNew, FileAccess.Write, FileShare.None, chunk)) {
                var ctr = new byte[chunk];
                var ks = new byte[chunk];
                ulong block = 0;
                long left = size;
                while (left > 0) {
                    int n = (int)Math.Min((long)chunk, left);
                    int blocks = (n + 15) / 16;
                    for (int i = 0; i < blocks; i++) {
                        ulong v = block + (ulong)i;
                        int o = i * 16;
                        for (int j = 0; j < 8; j++) ctr[o + j] = 0;
                        for (int j = 0; j < 8; j++) ctr[o + 15 - j] = (byte)(v >> (8 * j));
                    }
                    enc.TransformBlock(ctr, 0, blocks * 16, ks, 0);
                    if (text) for (int i = 0; i < n; i++) ks[i] = (byte)alpha[ks[i] & 15];
                    fs.Write(ks, 0, n);
                    block += (ulong)blocks;
                    left -= n;
                }
            }
        }
    }

    // One line per file under root, sorted ordinally, as hash_tree in lib.sh
    // prints them: relative path with forward slashes, TAB, size, TAB, SHA-256.
    public static string[] HashTree(string root) {
        var list = new List<string>();
        string full = Path.GetFullPath(root).TrimEnd('\\', '/');
        if (Directory.Exists(full)) {
            foreach (var f in Directory.GetFiles(full, "*", SearchOption.AllDirectories)) {
                string rel = f.Substring(full.Length + 1).Replace('\\', '/');
                list.Add(rel + "\t" + new FileInfo(f).Length + "\t" + Sha256File(f));
            }
        }
        var arr = list.ToArray();
        Array.Sort(arr, StringComparer.Ordinal);
        return arr;
    }

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern uint GetCompressedFileSizeW(string name, out uint high);

    // Bytes the file takes on disk on Windows, which counts the holes a
    // .tar.zst extraction punches; its length elsewhere.
    public static long OnDisk(string path, bool windows) {
        if (!File.Exists(path)) return 0;
        if (windows) {
            uint high;
            uint low = GetCompressedFileSizeW(path, out high);
            if (low != 0xFFFFFFFF || Marshal.GetLastWin32Error() == 0) return ((long)high << 32) | low;
        }
        return new FileInfo(path).Length;
    }

    public static void Append(string from, string to) {
        using (var src = new FileStream(from, FileMode.Open, FileAccess.Read))
        using (var dst = new FileStream(to, FileMode.Append, FileAccess.Write))
            src.CopyTo(dst, 1 << 20);
    }
}
'@
}

$script:OnWindows = ($env:OS -eq 'Windows_NT')

function Fail-Setup([string]$Message) {
    Write-Host "error: $Message" -ForegroundColor Red
    exit 2
}

function Format-Bytes([double]$b) {
    if ($b -ge 1e9) { return ('{0:N2} GB' -f ($b / 1e9)) }
    if ($b -ge 1e6) { return ('{0:N1} MB' -f ($b / 1e6)) }
    return ('{0} bytes' -f [long]$b)
}

# Free bytes on the volume holding $Path, or -1 when it can't be read.
function Get-FreeBytes([string]$Path) {
    try {
        $root = [IO.Path]::GetPathRoot([IO.Path]::GetFullPath($Path))
        return (New-Object IO.DriveInfo($root)).AvailableFreeSpace
    } catch {
        return -1
    }
}

function Write-Lines([string]$Path, [string[]]$Lines) {
    $text = ''
    if ($Lines.Count -gt 0) { $text = ($Lines -join "`n") + "`n" }
    [IO.File]::WriteAllText($Path, $text, (New-Object Text.UTF8Encoding($false)))
}

function Read-Lines([string]$Path) {
    return @([IO.File]::ReadAllLines($Path) | Where-Object { $_ -ne '' })
}
