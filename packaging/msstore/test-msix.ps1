# Installs the test-signed package the way a Store install lays it out,
# runs the command line through its `hatchzip` and `hz` aliases, checks the
# right-click verbs were registered, and removes it again. Needs an
# administrator shell, to trust the throwaway certificate for the machine.
#
#   packaging\msstore\test-msix.ps1 dist\HatchZip-x64-test.msix dist\HatchZip-x64-test.cer 0.1.14

param(
    [Parameter(Mandatory)] [string] $Msix,
    [Parameter(Mandatory)] [string] $Certificate,
    [Parameter(Mandatory)] [string] $Version,
    [switch] $ClassicOnly,
    [switch] $TestMenuRemoval
)

$ErrorActionPreference = 'Stop'
$root = Resolve-Path (Join-Path $PSScriptRoot '..\..')
$aliases = Join-Path $env:LOCALAPPDATA 'Microsoft\WindowsApps'

$problems = [Collections.Generic.List[string]]::new()
function Check([bool] $ok, [string] $problem) {
    if (-not $ok) { $problems.Add($problem); Write-Host "FAIL: $problem" }
}

$name = ([xml](Get-Content -Raw (Join-Path $PSScriptRoot 'AppxManifest.xml'))).Package.Identity.Name
$trusted = Import-Certificate -FilePath $Certificate -CertStoreLocation Cert:\LocalMachine\TrustedPeople
try {
    # Exercise both identities separately. They share the same COM classes.
    $menu = Join-Path $root 'dist\HatchZip.Menu-test.msix'
    if (-not $ClassicOnly -and ($TestMenuRemoval -or (Test-Path $menu)) -and [Environment]::OSVersion.Version.Build -ge 22000) {
        if (Get-AppxPackage -Name Xevrion.HatchZip.Menu) { throw 'Explorer package already installed' }
        try {
            Add-AppxPackage -Path $menu -ExternalLocation (Join-Path $root 'dist\payload')
            Check ([bool](Get-AppxPackage -Name Xevrion.HatchZip.Menu)) 'sparse registration failed'
            # CI runs the actual uninstall command without a source MSIX
            # beside the GUI. Never change a local developer's menu settings.
            if ($TestMenuRemoval) {
                $gui = Join-Path $root 'dist\payload\hatchzip-gui.exe'
                if (Test-Path (Join-Path $root 'dist\payload\HatchZip.Menu.msix')) { throw 'expected missing MSIX' }
                $process = Start-Process $gui -ArgumentList '--unregister-shell' -Wait -PassThru
                Check ($process.ExitCode -eq 0) 'unregister-shell failed'
                Check (-not (Get-AppxPackage -Name Xevrion.HatchZip.Menu)) 'unregister-shell left the package installed'
            }
        } finally {
            Get-AppxPackage -Name Xevrion.HatchZip.Menu | Remove-AppxPackage
        }
        Check (-not (Get-AppxPackage -Name Xevrion.HatchZip.Menu)) 'sparse removal failed'
    }
    Add-AppxPackage -Path $Msix
    $package = Get-AppxPackage -Name $name
    if (-not $package) { throw "$name is not installed" }
    Write-Host "installed $($package.PackageFullName) in $($package.InstallLocation)"
    $apps = @((Get-AppxPackageManifest $package).Package.Applications.Application)
    Write-Host "applications: $($apps.Id -join ', ')"
    Check ($apps.Count -eq 1) "expected one application, found $($apps.Count)"

    foreach ($exe in 'hatchzip.exe', 'hz.exe') {
        $alias = Join-Path $aliases $exe
        Check (Test-Path $alias) "no $exe alias in $aliases"
        if (Test-Path $alias) {
            $out = (& $alias --version | Out-String).Trim()
            Write-Host "$exe --version: $out"
            Check ($out -match [regex]::Escape($Version)) "$exe --version printed '$out', expected $Version"
        }
    }

    # The release smoke test, through the alias: a ZIP and the RAR fixtures
    # extracted in place and compared byte for byte.
    $alias = Join-Path $aliases 'hatchzip.exe'
    & python (Join-Path $root '.github\scripts\smoke.py') $alias
    Check ($LASTEXITCODE -eq 0) "the smoke test through the alias exited with $LASTEXITCODE"

    Check (Test-Path (Join-Path $package.InstallLocation 'hatchzip-gui.exe')) 'hatchzip-gui.exe is not in the package'
    Check ((Test-Path (Join-Path $package.InstallLocation 'hatchzip_explorer.dll')) -eq (-not $ClassicOnly)) 'unexpected Explorer DLL presence'
    foreach ($category in 'windows.comServer', 'windows.fileExplorerContextMenus') {
        Check (($category -in $apps[0].Extensions.Extension.Category) -eq (-not $ClassicOnly)) "unexpected registration for $category"
    }
    Check (Test-Path (Join-Path $package.InstallLocation 'resources.pri')) 'resources.pri is not in the package'

    # Windows registers the association as a per-package ProgID, listed under
    # each type's OpenWithProgids, with the verbs under its Shell key.
    $progIds = (Get-Item 'Registry::HKEY_CURRENT_USER\Software\Classes\.zip\OpenWithProgids' -ErrorAction SilentlyContinue).Property |
        Where-Object { $_ -like 'AppX*' }
    $verbs = $progIds |
        ForEach-Object { Get-ChildItem "Registry::HKEY_CLASSES_ROOT\$_\Shell" -ErrorAction SilentlyContinue } |
        Where-Object { $_.PSChildName -in 'ExtractHere', 'ExtractFiles', 'ExtractTo', 'ExtractHereKeep', 'Test' } |
        ForEach-Object PSChildName | Sort-Object -Unique
    Write-Host "right-click verbs registered: $($verbs -join ', ')"
    Check ($verbs.Count -eq 5) "expected 5 right-click verbs, found $($verbs.Count)"
} finally {
    Get-AppxPackage -Name $name | Remove-AppxPackage
    Remove-Item -Force "Cert:\LocalMachine\TrustedPeople\$($trusted.Thumbprint)"
}

Check (-not (Test-Path (Join-Path $aliases 'hatchzip.exe'))) 'the hatchzip alias is still there after removing the package'
if ($problems.Count) { throw "test-msix: $($problems -join '; ')" }
Write-Host 'the package installs, runs through its aliases, and removes cleanly'
