# PowerShell 7 on Windows. Pass trusted executable paths only.
param([Parameter(Mandatory)][string[]]$Programs)
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public class BenchIO {
    [DllImport("kernel32.dll", SetLastError=true)]
    public static extern bool GetProcessIoCounters(IntPtr h, [Out] ulong[] stats);
}'
$parent = (Resolve-Path -LiteralPath .).Path
$leaf = 'hz-io-' + [guid]::NewGuid().ToString()
$root = (New-Item -ItemType Directory -Path (Join-Path $parent $leaf)).FullName
$fixture = Join-Path $PSScriptRoot 'fixtures.cjs'
$inputZip = Join-Path $root 'input.zip'
node -e "const z=require(process.argv[1]).zip(93,8,4194304);require('fs').writeFileSync(process.argv[2],z.data,{flag:'wx'})" $fixture $inputZip
if ($LASTEXITCODE) { throw 'Could not generate fixture' }

foreach ($cmd in 'check','extract') {
    foreach ($program in $Programs) {
        $si = [Diagnostics.ProcessStartInfo]::new((Resolve-Path -LiteralPath $program).Path)
        $si.WorkingDirectory = $root
        $si.UseShellExecute = $false
        $si.CreateNoWindow = $true
        $si.Environment['LOCALAPPDATA'] = $root
        $si.Environment['APPDATA'] = $root
        $si.Environment['HATCHZIP_STATE_DIR'] = Join-Path $root 'state'
        $si.RedirectStandardOutput = $true
        $si.RedirectStandardError = $true
        $si.ArgumentList.Add($cmd)
        $si.ArgumentList.Add('trial.zip')
        if ($cmd -eq 'extract') {
            foreach ($arg in '--yes','--verify-first','--output',("out-" + [guid]::NewGuid())) {
                $si.ArgumentList.Add($arg)
            }
        }
        $trial = Join-Path $root 'trial.zip'
        [IO.File]::Copy($inputZip, $trial)
        $proc = [Diagnostics.Process]::Start($si)
        try {
            $handle = $proc.Handle
            $stderr = $proc.StandardError.ReadToEndAsync()
            $null = $proc.StandardOutput.ReadToEnd()
            $proc.WaitForExit()
            if ($proc.ExitCode) { throw $stderr.Result }
            $io = [uint64[]]::new(6)
            if (![BenchIO]::GetProcessIoCounters($handle, $io)) { throw 'I/O counters unavailable' }
            [PSCustomObject]@{
                Program = Split-Path $program -Leaf
                Command = $cmd
                ReadOps = $io[0]
                ReadBytes = $io[3]
                WriteOps = $io[1]
                WriteBytes = $io[4]
            }
        } finally {
            $proc.Dispose()
        }
        if ($cmd -eq 'check') { Remove-Item -LiteralPath $trial }
    }
}
$resolved = (Resolve-Path -LiteralPath $root).Path
if ($resolved -eq (Join-Path $parent $leaf) -and !(Get-Item -LiteralPath $root).LinkType) {
    Remove-Item -LiteralPath $resolved -Recurse -Force
}
