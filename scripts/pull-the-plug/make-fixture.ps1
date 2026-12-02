<#
.SYNOPSIS
Builds a test archive from generated data and writes its manifest first.

.DESCRIPTION
Creates Dir (it must not exist, or be empty) and writes into it:
  manifest.tsv     path, size and SHA-256 of every file, made before packing
  fixture.zip      the files packed as ZIP (big files stored, the rest deflated)
  fixture.7z       with -Formats 7z, if 7-Zip is installed
  fixture.tar      with -Formats tar (tar.exe ships with Windows 10 and later)
  fixture.tar.zst  with -Formats tar.zst, if zstd.exe is on PATH
  fixture.info     the settings, so anyone can make the same files again

The same -Seed and -SizeMB give the same files, byte for byte, as
make-fixture.sh on macOS or Linux. Nothing is downloaded.

.EXAMPLE
.\make-fixture.ps1 -SizeMB 4000 D:\plug-fixture
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true, Position = 0)][string]$Dir,
    # Total size of the files, in MB of 1,000,000 bytes.
    [int]$SizeMB = 2000,
    [string]$Seed = 'hatchzip',
    # Number of large files, which take what the small ones leave.
    [int]$Big = 3,
    [int]$MaxFiles = 20000,
    # zip, 7z, tar, tar.zst, or all.
    [string[]]$Formats = @('zip'),
    [switch]$KeepSource
)

Set-StrictMode -Version 2
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'lib.ps1')

if ($SizeMB -lt 10) { Fail-Setup '-SizeMB must be at least 10' }

$sevenZip = $null
foreach ($c in @('7z', '7za', '7zz')) {
    $cmd = Get-Command $c -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cmd) { $sevenZip = $cmd.Path; break }
}
if (-not $sevenZip -and $env:ProgramFiles -and (Test-Path (Join-Path $env:ProgramFiles '7-Zip\7z.exe'))) {
    $sevenZip = Join-Path $env:ProgramFiles '7-Zip\7z.exe'
}
$zstd = Get-Command zstd -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
$tar = Get-Command tar -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1

$list = @($Formats | ForEach-Object { $_ -split ',' } | Where-Object { $_ })
if ($list -contains 'all') {
    $list = @('zip')
    if ($tar) { $list += 'tar' }
    if ($sevenZip) { $list += '7z' }
    if ($tar -and $zstd) { $list += 'tar.zst' }
}
foreach ($f in $list) {
    switch ($f) {
        'zip' { }
        '7z' { if (-not $sevenZip) { Fail-Setup '7z needs 7-Zip (7z.exe)' } }
        'tar' { if (-not $tar) { Fail-Setup 'tar needs tar.exe' } }
        'tar.zst' { if (-not $tar -or -not $zstd) { Fail-Setup 'tar.zst needs tar.exe and zstd.exe' } }
        default { Fail-Setup "unknown format $f (zip, 7z, tar, tar.zst)" }
    }
}

if (Test-Path -LiteralPath $Dir) {
    if (-not (Test-Path -LiteralPath $Dir -PathType Container)) { Fail-Setup "$Dir exists and is not a folder" }
    if (@(Get-ChildItem -LiteralPath $Dir -Force).Count -gt 0) {
        Fail-Setup "$Dir is not empty. Pick a new folder; this script never writes into one it did not create"
    }
}
$null = New-Item -ItemType Directory -Force -Path $Dir
$Dir = (Resolve-Path -LiteralPath $Dir).ProviderPath
$null = New-Item -ItemType File -Path (Join-Path $Dir '.pull-the-plug-fixture')

$need = [long]$SizeMB * 1000000 * ($list.Count + 1) + 100MB
$free = Get-FreeBytes $Dir
if ($free -ge 0 -and $free -lt $need) {
    Fail-Setup ("{0} has {1} free; this needs about {2} (the files plus {3} archive(s))" -f $Dir, (Format-Bytes $free), (Format-Bytes $need), $list.Count)
}

$src = Join-Path $Dir 'src'
$null = New-Item -ItemType Directory -Path $src
$total = [long]$SizeMB * 1000000
$sep = [IO.Path]::DirectorySeparatorChar

function New-FixtureFile([string]$Rel, [string]$Key, [long]$Size, [bool]$Text) {
    $full = Join-Path $src ($Rel.Replace('/', $sep))
    $parent = Split-Path -Parent $full
    if (-not (Test-Path -LiteralPath $parent)) { $null = New-Item -ItemType Directory -Force -Path $parent }
    [PullThePlug]::Generate($full, $Key, $Size, $Text)
}

function Get-Num([string]$Hash, [int]$At, [int]$Len) {
    return [long][Convert]::ToUInt32($Hash.Substring($At, $Len), 16)
}

$start = Get-Date
Write-Host ("Generating {0} MB of files in {1} (seed {2})" -f $SizeMB, $src, $Seed)

# Small files: mostly under 16 KB, some up to 1 MB, a few up to 16 MB, until
# 40% of the total or -MaxFiles.
$smallBudget = [long][Math]::Floor($total * 2 / 5)
$smallTotal = [long]0
New-FixtureFile 'small/empty/zero.dat' ([PullThePlug]::Sha256Str("hatchzip-pull-the-plug|v1|$Seed|empty")) 0 $false
$count = 1
$i = 0
while ($count -lt $MaxFiles) {
    $h = [PullThePlug]::Sha256Str("hatchzip-pull-the-plug|v1|$Seed|small|$i")
    $r1 = Get-Num $h 0 8
    $r2 = Get-Num $h 8 8
    $r3 = Get-Num $h 16 4
    $r4 = Get-Num $h 20 4
    $cls = $r1 % 100
    if ($cls -lt 80) { $size = $r2 % 16385 }
    elseif ($cls -lt 98) { $size = 16384 + $r2 % 1032192 }
    else { $size = 1048576 + $r2 % 15728640 }
    if ($smallTotal + $size -gt $smallBudget) { break }
    if ($r3 % 3 -eq 0) { $ext = 'txt'; $text = $true } else { $ext = 'dat'; $text = $false }
    $sub = '{0:D3}' -f [long][Math]::Floor($i / 250)
    if ($r4 % 8 -eq 0) { $sub = "$sub/deep/er" }
    New-FixtureFile ("small/{0}/f{1:D5}.{2}" -f $sub, $i, $ext) $h $size $text
    $smallTotal += $size
    $count++
    $i++
    if ($i % 500 -eq 0) { Write-Host ("  {0} small files, {1}" -f $i, (Format-Bytes $smallTotal)) }
}
Write-Host ("  {0} small files, {1}" -f $count, (Format-Bytes $smallTotal))

# Large files share what is left, each a little short of an even split.
$bigTotal = [long]0
if ($Big -gt 0) {
    $share = [long][Math]::Floor(($total - $smallTotal) / $Big)
    for ($j = 0; $j -lt $Big; $j++) {
        $h = [PullThePlug]::Sha256Str("hatchzip-pull-the-plug|v1|$Seed|big|$j")
        $size = $share - (Get-Num $h 0 8) % 1048573
        if ($size -lt 0) { $size = 0 }
        Write-Host ("  big/blob-{0}.bin, {1}" -f $j, (Format-Bytes $size))
        New-FixtureFile "big/blob-$j.bin" $h $size $false
        $bigTotal += $size
        $count++
    }
}

Write-Host 'Writing the manifest'
$manifest = [PullThePlug]::HashTree($src)
if ($manifest.Count -ne $count) { Fail-Setup ("manifest has {0} files, expected {1}" -f $manifest.Count, $count) }
Write-Lines (Join-Path $Dir 'manifest.tsv') $manifest
$genDone = Get-Date

$tops = @('small')
if ($Big -gt 0) { $tops = @('big', 'small') }

function Invoke-Tool([string]$Exe, [string[]]$ToolArgs) {
    $p = Start-Process -FilePath $Exe -ArgumentList (($ToolArgs | ForEach-Object { '"' + $_ + '"' }) -join ' ') `
        -WorkingDirectory $src -NoNewWindow -PassThru -Wait
    if ($p.ExitCode -ne 0) { Fail-Setup "$Exe exited with status $($p.ExitCode)" }
}

foreach ($f in $list) {
    Write-Host "Packing fixture.$f"
    $out = Join-Path $Dir "fixture.$f"
    switch ($f) {
        'zip' {
            Add-Type -AssemblyName System.IO.Compression
            Add-Type -AssemblyName System.IO.Compression.FileSystem
            $zip = [IO.Compression.ZipFile]::Open($out, [IO.Compression.ZipArchiveMode]::Create)
            try {
                foreach ($line in $manifest) {
                    $rel = $line.Split("`t")[0]
                    $level = [IO.Compression.CompressionLevel]::Optimal
                    if ($rel.EndsWith('.bin')) { $level = [IO.Compression.CompressionLevel]::NoCompression }
                    $full = Join-Path $src ($rel.Replace('/', $sep))
                    $null = [IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, $full, $rel, $level)
                }
            } finally {
                $zip.Dispose()
            }
        }
        '7z' {
            # Solid blocks of 64 MB, so space frees as it goes.
            Invoke-Tool $sevenZip (@('a', '-bd', '-bso0', '-mx=1', '-ms=64m', $out) + $tops)
        }
        'tar' {
            Invoke-Tool $tar.Path (@('-cf', $out) + $tops)
        }
        'tar.zst' {
            # HatchZip frees a .tar.zst in place only when it holds more than
            # one frame, and zstd writes one. Frames compressed on their own
            # and joined are one valid stream.
            $plain = Join-Path $Dir '.fixture.tar'
            Invoke-Tool $tar.Path (@('-cf', $plain) + $tops)
            $part = Join-Path $Dir '.part'
            $buf = New-Object byte[] (32MB)
            $in = [IO.File]::OpenRead($plain)
            try {
                while (($n = $in.Read($buf, 0, $buf.Length)) -gt 0) {
                    $w = [IO.File]::Create($part)
                    $w.Write($buf, 0, $n)
                    $w.Dispose()
                    Invoke-Tool $zstd.Path @('-q', '-3', '-f', $part, '-o', "$part.zst")
                    [PullThePlug]::Append("$part.zst", $out)
                    Remove-Item -LiteralPath $part, "$part.zst"
                }
            } finally {
                $in.Dispose()
            }
            Remove-Item -LiteralPath $plain
        }
    }
}

if (-not $KeepSource) { Remove-Item -LiteralPath $src -Recurse -Force }

$manifestSha = [PullThePlug]::Sha256File((Join-Path $Dir 'manifest.tsv'))
Write-Lines (Join-Path $Dir 'fixture.info') @(
    'generator=pull-the-plug v1',
    "seed=$Seed",
    "size_mb=$SizeMB",
    "big=$Big",
    "max_files=$MaxFiles",
    "files=$count",
    "bytes=$($smallTotal + $bigTotal)",
    "formats=$($list -join ',')",
    "manifest_sha256=$manifestSha"
)

$end = Get-Date
Write-Host ''
Write-Host ("Fixture ready in {0} ({1:N0} s generating, {2:N0} s packing)" -f $Dir, ($genDone - $start).TotalSeconds, ($end - $genDone).TotalSeconds)
Write-Host ("  {0} files, {1}" -f $count, (Format-Bytes ($smallTotal + $bigTotal)))
foreach ($f in $list) {
    Write-Host ("  fixture.{0}  {1}" -f $f, (Format-Bytes (Get-Item -LiteralPath (Join-Path $Dir "fixture.$f")).Length))
}
Write-Host "  manifest.tsv SHA-256 $manifestSha"
Write-Host ''
Write-Host "Next: $(Join-Path $PSScriptRoot 'run.ps1') -Fixture $Dir"
