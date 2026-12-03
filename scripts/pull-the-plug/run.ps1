<#
.SYNOPSIS
Extracts a fixture in place with HatchZip, cutting it off again and again,
resumes it by running the same command, and checks every file it wrote
against the manifest made before the archive was packed.

.DESCRIPTION
  run.ps1 -Fixture DIR [options]                   kill HatchZip at random points
  run.ps1 -Manual -Fixture DIR -Work DIR           start a run for you to cut by hand
  run.ps1 -VerifyAfterCut -Work DIR                after the cut: resume, then verify

A kill here is what Task Manager's "End task" does: TerminateProcess, with no
chance to clean up.

Exit status: 0 PASS, 1 FAIL, 2 the test could not run.

.EXAMPLE
.\run.ps1 -Fixture D:\plug-fixture -Kills 20
#>
[CmdletBinding()]
param(
    [string]$Fixture,
    # zip, 7z, tar or tar.zst.
    [string]$Format = 'zip',
    # Folder for the copy and the output (default Fixture\run). It is only ever
    # deleted when it holds this script's marker file.
    [string]$Work,
    # The hatchzip command (default: hatchzip on PATH, then the installed one).
    [string]$HatchZip,
    [int]$Kills = 10,
    [double]$MinDelay = 0.5,
    # Default: from the archive size, so the kills spread over the extraction.
    [double]$MaxDelay = 0,
    # Passed to hatchzip extract --keep-free.
    [string]$KeepFree,
    # Leave HatchZip only this many MB of free space beyond what `hatchzip
    # check` says it requires, by passing the rest as --keep-free, so it
    # commits in many small batches. 50 to 200 is a good range.
    [int]$BatchMB = 0,
    [int]$Seed = 0,
    [switch]$KeepWork,
    [switch]$Manual,
    [switch]$VerifyAfterCut
)

Set-StrictMode -Version 2
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'lib.ps1')

if (@('zip', '7z', 'tar', 'tar.zst') -notcontains $Format) { Fail-Setup '-Format is zip, 7z, tar or tar.zst' }
if ($BatchMB -gt 0 -and $KeepFree) { Fail-Setup "-BatchMB and -KeepFree can't be used together" }

$marker = '.pull-the-plug-run'
$mode = 'auto'
if ($Manual) { $mode = 'manual' }
if ($VerifyAfterCut) { $mode = 'verify' }

$script:archive = $null
$script:out = $null
$script:bytes = 0
$script:runs = 0
$script:killed = 0
$script:freed = 0
$script:runSecs = 0.0
$script:results = New-Object Collections.Generic.List[string]
$script:lost = $false
$tStart = Get-Date

function Assert-Ours([string]$Dir) {
    if (-not (Test-Path -LiteralPath $Dir -PathType Container)) { Fail-Setup "$Dir does not exist" }
    if (-not (Test-Path -LiteralPath (Join-Path $Dir $marker))) {
        Fail-Setup "$Dir has no $marker file, so it is not a folder this script made; nothing was touched"
    }
}

function Find-HatchZip {
    if (-not $script:HatchZip) {
        $c = Get-Command hatchzip -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($c) {
            $script:HatchZip = $c.Path
        } elseif ($env:LOCALAPPDATA -and (Test-Path (Join-Path $env:LOCALAPPDATA 'Programs\HatchZip\hatchzip.exe'))) {
            $script:HatchZip = Join-Path $env:LOCALAPPDATA 'Programs\HatchZip\hatchzip.exe'
        } else {
            Fail-Setup 'hatchzip not found; pass -HatchZip PATH'
        }
    }
    if (-not (Test-Path -LiteralPath $script:HatchZip -PathType Leaf)) { Fail-Setup "$($script:HatchZip) does not exist" }
    $script:HatchZip = (Resolve-Path -LiteralPath $script:HatchZip).ProviderPath
}

function Save-State {
    Write-Lines (Join-Path $script:Work 'state') @(
        "hatchzip=$($script:HatchZip)",
        "archive=$($script:archive)",
        "output=$($script:out)",
        "keep_free=$($script:KeepFree)",
        "format=$($script:Format)",
        "fixture=$($script:Fixture)"
    )
}

function Read-State {
    $file = Join-Path $script:Work 'state'
    if (-not (Test-Path -LiteralPath $file)) { Fail-Setup "$file is missing; run -Manual first" }
    foreach ($line in Read-Lines $file) {
        $at = $line.IndexOf('=')
        if ($at -lt 0) { continue }
        $k = $line.Substring(0, $at)
        $v = $line.Substring($at + 1)
        switch ($k) {
            'hatchzip' { $script:HatchZip = $v }
            'archive' { $script:archive = $v }
            'output' { $script:out = $v }
            'keep_free' { $script:KeepFree = $v }
            'format' { $script:Format = $v }
            'fixture' { $script:Fixture = $v }
        }
    }
}

# Runs a program, its output into the files given; returns the process.
function Start-Quiet([string]$Exe, [string[]]$ToolArgs, [string]$OutFile, [string]$ErrFile) {
    $line = ($ToolArgs | ForEach-Object { '"' + $_ + '"' }) -join ' '
    $p = Start-Process -FilePath $Exe -ArgumentList $line -NoNewWindow -PassThru `
        -RedirectStandardOutput $OutFile -RedirectStandardError $ErrFile
    # Reading the handle now keeps ExitCode readable after the process ends.
    $null = $p.Handle
    return $p
}

function Add-Log([string]$Text) {
    [IO.File]::AppendAllText((Join-Path $script:Work 'log'), $Text + "`n")
}

function Add-RunOutput {
    foreach ($f in @('.stdout', '.stderr')) {
        $path = Join-Path $script:Work $f
        if (Test-Path -LiteralPath $path) {
            [IO.File]::AppendAllText((Join-Path $script:Work 'log'), [IO.File]::ReadAllText($path))
            Remove-Item -LiteralPath $path
        }
    }
}

function Get-OnDisk { return [PullThePlug]::OnDisk($script:archive, $script:OnWindows) }

function Get-ExtractArgs {
    $a = @('extract', $script:archive, '-o', $script:out, '--yes')
    if ($script:KeepFree) { $a += @('--keep-free', $script:KeepFree) }
    return $a
}

function Initialize-Work {
    if (-not $script:Fixture) { Fail-Setup '-Fixture is required' }
    if (-not (Test-Path -LiteralPath (Join-Path $script:Fixture '.pull-the-plug-fixture'))) {
        Fail-Setup "$($script:Fixture) was not made by make-fixture.ps1 or make-fixture.sh"
    }
    $script:Fixture = (Resolve-Path -LiteralPath $script:Fixture).ProviderPath
    $src = Join-Path $script:Fixture "fixture.$($script:Format)"
    if (-not (Test-Path -LiteralPath $src)) { Fail-Setup "$src does not exist; make it with make-fixture.ps1 -Formats $($script:Format)" }
    if (-not $script:Work) { $script:Work = Join-Path $script:Fixture 'run' }
    if (Test-Path -LiteralPath $script:Work) {
        Assert-Ours $script:Work
        Write-Host "Removing the earlier run in $($script:Work)"
        Remove-Item -LiteralPath $script:Work -Recurse -Force
    }
    $null = New-Item -ItemType Directory -Force -Path $script:Work
    $script:Work = (Resolve-Path -LiteralPath $script:Work).ProviderPath
    $null = New-Item -ItemType File -Path (Join-Path $script:Work $marker)
    $script:archive = Join-Path $script:Work "archive.$($script:Format)"
    $script:out = Join-Path $script:Work 'out'
    $script:bytes = (Get-Item -LiteralPath $src).Length
    $free = Get-FreeBytes $script:Work
    if ($free -ge 0 -and $free -lt ($script:bytes * 2 + 100MB)) {
        Fail-Setup ("{0} has {1} free; the copy and its extraction need about {2}" -f $script:Work, (Format-Bytes $free), (Format-Bytes ($script:bytes * 2 + 100MB)))
    }
    Write-Host ("Copying fixture.{0} ({1}) to {2}" -f $script:Format, (Format-Bytes $script:bytes), $script:Work)
    Copy-Item -LiteralPath $src -Destination $script:archive
    Copy-Item -LiteralPath (Join-Path $script:Fixture 'manifest.tsv') -Destination (Join-Path $script:Work 'manifest.tsv')
    if ($script:BatchMB -gt 0) {
        # check prints "required  121.9 MB (+2.0 GB reserved)".
        $o = Join-Path $script:Work '.stdout'
        $e = Join-Path $script:Work '.stderr'
        $p = Start-Quiet $script:HatchZip @('check', $script:archive) $o $e
        $p.WaitForExit()
        $req = $null
        foreach ($line in [IO.File]::ReadAllLines($o)) {
            if ($line -match '^\s*required\s+([0-9.]+)\s*([A-Za-z]+)') {
                $m = @{ 'B' = 1; 'BYTES' = 1; 'KB' = 1e3; 'MB' = 1e6; 'GB' = 1e9; 'TB' = 1e12 }[$Matches[2].ToUpper()]
                if (-not $m) { $m = 1 }
                $req = [long]([double]::Parse($Matches[1], [Globalization.CultureInfo]::InvariantCulture) * $m)
                break
            }
        }
        Remove-Item -LiteralPath $o, $e
        if ($null -eq $req) { Fail-Setup "could not read the required space from: $($script:HatchZip) check $($script:archive)" }
        $keep = (Get-FreeBytes $script:Work) - $req - [long]$script:BatchMB * 1000000
        if ($keep -le 0) { Fail-Setup ("{0} does not have {1} plus {2} MB free" -f $script:Work, (Format-Bytes $req), $script:BatchMB) }
        $script:KeepFree = [string]$keep
        Write-Host ("HatchZip requires {0}; reserving all but {1} MB more (--keep-free {2})" -f (Format-Bytes $req), $script:BatchMB, $keep)
    }
    Save-State
}

function Test-Output {
    Write-Host ''
    Write-Host "Verifying $($script:out) against the manifest"
    $expected = @{}
    $manifest = Read-Lines (Join-Path $script:Work 'manifest.tsv')
    $bytes = [double]0
    foreach ($line in $manifest) {
        $parts = $line.Split("`t")
        $expected[$parts[0]] = "$($parts[1]) bytes $($parts[2])"
        $bytes += [double]$parts[1]
    }
    $actual = [PullThePlug]::HashTree($script:out)
    Write-Lines (Join-Path $script:Work 'actual.tsv') $actual
    $seen = @{}
    $ok = 0
    $wrong = New-Object Collections.Generic.List[string]
    $extra = New-Object Collections.Generic.List[string]
    foreach ($line in $actual) {
        $parts = $line.Split("`t")
        $got = "$($parts[1]) bytes $($parts[2])"
        $seen[$parts[0]] = $true
        if (-not $expected.ContainsKey($parts[0])) { $extra.Add($parts[0]) }
        elseif ($expected[$parts[0]] -eq $got) { $ok++ }
        else { $wrong.Add("$($parts[0]): expected $($expected[$parts[0]]), got $got") }
    }
    $missing = @($expected.Keys | Where-Object { -not $seen.ContainsKey($_) } | Sort-Object)
    $problems = $false
    $r = $script:results
    if ($ok -eq $manifest.Count -and $actual.Count -eq $manifest.Count) {
        $r.Add(("  files           {0} of {1} match the manifest (path, size, SHA-256), {2}" -f $ok, $manifest.Count, (Format-Bytes $bytes)))
    } else {
        $problems = $true
        $r.Add(("  files           FAIL: {0} of {1} match; {2} files in the output" -f $ok, $manifest.Count, $actual.Count))
    }
    if ($missing.Count -gt 0) {
        $script:lost = $true
        $r.Add("  missing         FAIL: $($missing.Count) file(s):")
        $missing | Select-Object -First 20 | ForEach-Object { $r.Add("                    $_") }
    }
    if ($wrong.Count -gt 0) {
        $script:lost = $true
        $r.Add("  wrong content   FAIL: $($wrong.Count) file(s):")
        $wrong | Select-Object -First 20 | ForEach-Object { $r.Add("                    $_") }
    }
    if ($extra.Count -gt 0) {
        $problems = $true
        $r.Add("  extra files     FAIL: $($extra.Count) file(s) not in the manifest:")
        $extra | Select-Object -First 20 | ForEach-Object { $r.Add("                    $_") }
    }
    if (Test-Path -LiteralPath $script:archive) {
        $problems = $true
        $r.Add("  archive         FAIL: $($script:archive) is still there")
    } else {
        $r.Add('  archive         gone, as an in-place extraction leaves it')
    }
    $left = @(Get-ChildItem -LiteralPath $script:Work -Recurse -Force | Where-Object { $_.Name -like '*.hatchzip*' } | Select-Object -First 20)
    if ($left.Count -gt 0) {
        $problems = $true
        $r.Add('  progress files  FAIL: left behind:')
        $left | ForEach-Object { $r.Add("                    $($_.FullName)") }
    } else {
        $r.Add('  progress files  none left (no *.hatchzip* anywhere in the work folder)')
    }
    $records = @()
    if ($env:LOCALAPPDATA) { $records += Join-Path $env:LOCALAPPDATA 'HatchZip\outputs' }
    if ($env:HOME) {
        $records += Join-Path $env:HOME 'Library/Application Support/HatchZip/outputs'
        $records += Join-Path $env:HOME '.local/state/hatchzip/outputs'
    }
    # The record is JSON, which doubles every backslash.
    $needle = $script:archive.Replace('\', '\\')
    $rec = @()
    foreach ($d in $records) {
        if (Test-Path -LiteralPath $d) {
            $rec += @(Get-ChildItem -LiteralPath $d -File | Where-Object { [IO.File]::ReadAllText($_.FullName).Contains($needle) })
        }
    }
    if ($rec.Count -gt 0) {
        $problems = $true
        $r.Add("  resume record   FAIL: HatchZip still has a record for this archive: $($rec[0].FullName)")
    } else {
        $r.Add('  resume record   removed from the profile folder')
    }
    return -not ($problems -or $script:lost)
}

function Write-Summary([string]$Status) {
    Write-Host ''
    $color = 'Green'
    if ($Status -ne 'PASS') { $color = 'Red' }
    Write-Host "pull-the-plug result: $Status" -ForegroundColor $color
    $version = 'version unknown'
    try {
        $o = Join-Path $script:Work '.stdout'
        $e = Join-Path $script:Work '.stderr'
        $p = Start-Quiet $script:HatchZip @('--version') $o $e
        $p.WaitForExit()
        $version = ([IO.File]::ReadAllText($o)).Trim()
        Remove-Item -LiteralPath $o, $e
    } catch { }
    Write-Host "  hatchzip        $($script:HatchZip) ($version)"
    Write-Host "  archive         $($script:Format), from $($script:Fixture)"
    if ($mode -eq 'auto') {
        Write-Host ("  cuts            {0} kills (TerminateProcess), {1} runs, {2} resumes" -f $script:killed, $script:runs, ($script:runs - 1))
        Write-Host ("                  {0} of the kills came after that run had freed part of the archive" -f $script:freed)
    } else {
        Write-Host ("  cuts            by hand, then {0} run(s) to finish" -f $script:runs)
    }
    Write-Host ("  time            {0:N0} s in total, {1:N0} s of it extracting" -f ((Get-Date) - $tStart).TotalSeconds, $script:runSecs)
    $script:results | ForEach-Object { Write-Host $_ }
    Write-Host "  log             $(Join-Path $script:Work 'log')"
    if ($Status -eq 'FAIL') {
        Write-Host ''
        if ($script:lost) {
            Write-Host 'A file is missing or wrong. Report it privately, as a security advisory, at'
            Write-Host 'https://github.com/xevrion/hatchzip/security/advisories/new and not in a public issue.'
        } else {
            Write-Host 'No file is missing or wrong, but something else failed. Open an issue at'
            Write-Host 'https://github.com/xevrion/hatchzip/issues'
        }
        Write-Host "Attach the log, manifest.tsv and actual.tsv from $($script:Work) and this summary."
        Write-Host 'The work folder is kept as it is.'
    }
}

function Stop-Failed([int]$Code) {
    Write-Host ''
    Write-Host "HatchZip stopped by itself with exit status $Code. Last lines of the log:"
    $tail = @(Get-Content -LiteralPath (Join-Path $script:Work 'log') -Tail 15)
    $tail | ForEach-Object { Write-Host "  | $_" }
    $script:results.Add("  error           HatchZip exited with status $Code without being killed")
    if ($script:BatchMB -gt 0 -and (($tail | Select-Object -Last 3) -join ' ') -match 'Insufficient disk space') {
        Write-Host ''
        Write-Host "That is a space refusal made before anything was changed, so -BatchMB $($script:BatchMB) is too"
        Write-Host 'small for this archive: run again with a larger -BatchMB. It is not a failure of'
        Write-Host 'crash safety and needs no report.'
        exit 2
    }
    Write-Summary 'FAIL'
    exit 1
}

function Complete-Test {
    if (Test-Output) {
        Write-Summary 'PASS'
        if (-not $KeepWork) {
            Remove-Item -LiteralPath $script:Work -Recurse -Force
            Write-Host '  (work folder deleted; -KeepWork keeps it)'
        }
        exit 0
    }
    Write-Summary 'FAIL'
    exit 1
}

# Runs the extraction to its end. Returns its exit status.
function Invoke-ToEnd {
    $script:runs++
    Add-Log "`n=== run $($script:runs) (to the end) ==="
    $t0 = Get-Date
    $p = Start-Quiet $script:HatchZip (Get-ExtractArgs) (Join-Path $script:Work '.stdout') (Join-Path $script:Work '.stderr')
    $p.WaitForExit()
    Add-RunOutput
    $secs = ((Get-Date) - $t0).TotalSeconds
    $script:runSecs += $secs
    Write-Host ("  run {0}: ran to the end, exit {1}, {2:N0} s" -f $script:runs, $p.ExitCode, $secs)
    return $p.ExitCode
}

switch ($mode) {
    'auto' {
        Find-HatchZip
        Initialize-Work
        if ($Seed -ne 0) { $rng = New-Object Random($Seed) } else { $rng = New-Object Random }
        if ($MaxDelay -le 0) {
            # Guess about 150 MB/s, and spread the kills so that on average
            # they land evenly over the run, at least 1.5 s.
            $t = $script:bytes / 1MB / 150
            $MaxDelay = 1.5
            if ($Kills -gt 0) { $MaxDelay = [Math]::Max(1.5, 2 * $t / $Kills) }
            $MaxDelay = [Math]::Round([Math]::Max($MaxDelay, $MinDelay), 1)
        }
        Write-Host ("Extracting with up to {0} kills, each after {1} to {2} s" -f $Kills, $MinDelay, $MaxDelay)
        Write-Host "  $($script:HatchZip) $((Get-ExtractArgs) -join ' ')"
        $prev = Get-OnDisk
        while ($script:killed -lt $Kills) {
            $delay = [Math]::Round($MinDelay + ($MaxDelay - $MinDelay) * $rng.NextDouble(), 2)
            $script:runs++
            Add-Log "`n=== run $($script:runs) (kill after $delay s) ==="
            $t0 = Get-Date
            $p = Start-Quiet $script:HatchZip (Get-ExtractArgs) (Join-Path $script:Work '.stdout') (Join-Path $script:Work '.stderr')
            $exited = $p.WaitForExit([int]($delay * 1000))
            $hit = $false
            if (-not $exited) {
                try { $p.Kill(); $hit = $true } catch { }
            }
            if ($script:OnWindows) {
                # A launcher that does not exec would leave the real process.
                Get-CimInstance Win32_Process -Filter "Name = 'hatchzip.exe'" -ErrorAction SilentlyContinue |
                    Where-Object { $_.CommandLine -and $_.CommandLine.Contains($script:archive) } |
                    ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
            }
            $p.WaitForExit()
            Add-RunOutput
            $script:runSecs += ((Get-Date) - $t0).TotalSeconds
            $rc = $p.ExitCode
            if ($hit -and $rc -ne 0) {
                $script:killed++
                $cur = Get-OnDisk
                if ($cur -lt $prev) {
                    $script:freed++
                    $what = "archive down to $(Format-Bytes $cur) on disk"
                } else {
                    $what = 'nothing freed yet in this run'
                }
                $prev = $cur
                Write-Host "  run $($script:runs): killed after $delay s, $what"
                continue
            }
            Write-Host "  run $($script:runs): finished before its kill at $delay s, exit $rc"
            if ($rc -ne 0) { Stop-Failed $rc }
            if ($script:killed -lt $Kills) {
                Write-Host ("  Only {0} of {1} kills landed; a larger fixture or a lower -MaxDelay gives more." -f $script:killed, $Kills)
            }
            Complete-Test
        }
        $rc = Invoke-ToEnd
        if ($rc -ne 0) { Stop-Failed $rc }
        Complete-Test
    }
    'manual' {
        if (-not $Work) { Fail-Setup '-Manual needs -Work DIR, on the drive you will cut' }
        if ((Test-Path -LiteralPath $Work) -and (Test-Path -LiteralPath (Join-Path $Work 'state'))) {
            Assert-Ours $Work
            $script:Work = (Resolve-Path -LiteralPath $Work).ProviderPath
            Read-State
            Find-HatchZip
            Write-Host "Continuing the run in $($script:Work) for another cut"
        } else {
            Find-HatchZip
            Initialize-Work
        }
        $verify = Join-Path $PSScriptRoot 'run.ps1'
        Write-Host ''
        Write-Host "Manual cut. HatchZip now extracts $($script:archive)."
        Write-Host 'While it runs, cut it off one of these ways:'
        Write-Host '  power:   hold the power button, or pull the power cord, until the machine is off'
        Write-Host "  USB:     pull the cable of the drive that holds $($script:Work)"
        Write-Host '  process: end hatchzip.exe in Task Manager (Details tab, End task)'
        Write-Host ''
        Write-Host 'Then reconnect or restart, and run:'
        Write-Host "  & '$verify' -VerifyAfterCut -Work '$($script:Work)'"
        Write-Host ''
        Write-Host 'Starting in 5 seconds; Ctrl+C now to stop.'
        Start-Sleep -Seconds 5
        Add-Log "`n=== manual run (waiting for a cut) ==="
        $line = ((Get-ExtractArgs) | ForEach-Object { '"' + $_ + '"' }) -join ' '
        $p = Start-Process -FilePath $script:HatchZip -ArgumentList $line -NoNewWindow -PassThru
        $null = $p.Handle
        $p.WaitForExit()
        if ($p.ExitCode -eq 0) {
            Write-Host ''
            Write-Host 'The extraction finished before any cut. Verifying it anyway.'
            $script:runs = 1
            Complete-Test
        }
        Write-Host ''
        Write-Host "HatchZip stopped with exit status $($p.ExitCode), as expected after a cut."
        Write-Host 'Reconnect the drive if you pulled it (with the same drive letter), then run:'
        Write-Host "  & '$verify' -VerifyAfterCut -Work '$($script:Work)'"
        exit 0
    }
    'verify' {
        if (-not $Work) { Fail-Setup '-VerifyAfterCut needs -Work DIR' }
        Assert-Ours $Work
        $script:Work = (Resolve-Path -LiteralPath $Work).ProviderPath
        Read-State
        Find-HatchZip
        if ((Test-Path -LiteralPath $script:archive) -or (Test-Path -LiteralPath "$($script:archive).hatchzip")) {
            Write-Host "Resuming: $($script:HatchZip) $((Get-ExtractArgs) -join ' ')"
            $rc = Invoke-ToEnd
            if ($rc -ne 0) { Stop-Failed $rc }
        } else {
            Write-Host 'Nothing left to resume; verifying what is there.'
        }
        Complete-Test
    }
}
