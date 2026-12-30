# Builds the Microsoft Store package from the same folder build-msi.ps1
# takes: the files of the CLI release zip plus hatchzip-gui.exe and the Explorer
# DLL (omit the DLL with -ClassicOnly for older releases).
#
#   packaging\msstore\build-msix.ps1 dist\payload 0.1.14 [-TestCertificate]
#
# Writes, in dist\:
#   HatchZip-x64.msix             unsigned; the Store signs it
#   HatchZip-x64.msixupload       the .msix zipped, the file Partner Center takes
# and with -TestCertificate, for installing on a test machine:
#   HatchZip-x64-test.msix        the same package signed with a throwaway,
#                                 self-signed certificate made for this run
#   HatchZip-x64-test.cer         that certificate, to trust before installing
#
# Needs the Windows SDK (MakeAppx, MakePri, SignTool), which GitHub's
# Windows runners have.

param(
    [Parameter(Mandatory)] [string] $Payload,
    [Parameter(Mandatory)] [string] $Version,
    [switch] $ClassicOnly,
    [switch] $TestCertificate
)

$ErrorActionPreference = 'Stop'

# The Store wants four numbers, the first one not 0, and keeps the fourth
# for itself. HatchZip's versions start at 0, so the first is shifted up by
# one: 0.1.14 is 1.1.14.0 and 1.0.0 will be 2.0.0.0, so every release is
# higher than the one before, as Store updates need.
$plain = ($Version -split '[-+]')[0]
if ($plain -notmatch '^(\d+)\.(\d+)\.(\d+)$') { throw "$Version is not a version like 0.1.0" }
$parts = @(([int]$Matches[1] + 1), [int]$Matches[2], [int]$Matches[3])
if ($parts | Where-Object { $_ -gt 65535 }) { throw "$Version doesn't fit the Store's version numbers" }
$storeVersion = ($parts + 0) -join '.'

# What goes in the package. The PowerShell completion script stays out: the
# package folder isn't a place anyone sources scripts from.
$files = 'hatchzip.exe', 'hatchzip-gui.exe', 'README.md',
    'LICENSE-MIT.txt', 'LICENSE-APACHE.txt', 'LICENSE-UNRAR.txt'
if (-not $ClassicOnly) { $files += 'hatchzip_explorer.dll' }
$missing = $files | Where-Object { -not (Test-Path (Join-Path $Payload $_)) }
if ($missing) { throw "missing from ${Payload}: $($missing -join ', ')" }

# The newest SDK on the machine that has all three tools.
function SdkTool($name) {
    $found = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\10.*\x64\$name" -ErrorAction SilentlyContinue |
        Sort-Object { [version]$_.Directory.Parent.Name } | Select-Object -Last 1
    if (-not $found) { throw "$name not found; install the Windows SDK" }
    $found.FullName
}
$makeappx = SdkTool makeappx.exe
$makepri = SdkTool makepri.exe

$root = Resolve-Path (Join-Path $PSScriptRoot '..\..')
$dist = Join-Path $root 'dist'
$work = Join-Path $dist 'msix'
$layout = Join-Path $work 'layout'
Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $work
New-Item -ItemType Directory -Force $layout | Out-Null

foreach ($f in $files) { Copy-Item (Join-Path $Payload $f) $layout }
Copy-Item -Recurse (Join-Path $PSScriptRoot 'Assets') $layout

$manifest = [xml](Get-Content -Raw -Encoding UTF8 (Join-Path $PSScriptRoot 'AppxManifest.xml'))
$manifest.Package.Identity.Version = $storeVersion
if ($ClassicOnly) {
    foreach ($category in 'windows.comServer', 'windows.fileExplorerContextMenus') {
        $node = $manifest.SelectSingleNode("//*[@Category='$category']")
        [void]$node.ParentNode.RemoveChild($node)
    }
}
$manifest.Save((Join-Path $layout 'AppxManifest.xml'))
$identity = $manifest.Package.Identity
# Partner Center refuses an application with no Start menu entry (a
# "headless app") unless Microsoft grants a waiver; see the README.
if ($manifest.OuterXml -match 'AppListEntry="none"') {
    throw 'AppxManifest.xml has an Application with AppListEntry="none", which Partner Center refuses as a headless app'
}
if ($manifest.OuterXml -like '*PARTNER-CENTER-*') {
    Write-Warning "AppxManifest.xml still has the PARTNER-CENTER-... placeholders. Partner Center will refuse this upload until Name, Publisher and PublisherDisplayName are the ones on its Product identity page."
}

# resources.pri maps Assets\StoreLogo.png and the rest to the scale and
# target-size variants make-assets.py wrote. Without it Windows finds none
# of them.
$priConfig = Join-Path $work 'priconfig.xml'
& $makepri createconfig /cf $priConfig /dq en-US /pv 10.0.0 /o | Out-Host
if ($LASTEXITCODE) { throw "makepri createconfig exited with $LASTEXITCODE" }
& $makepri new /pr $layout /cf $priConfig /mn (Join-Path $layout 'AppxManifest.xml') /of (Join-Path $layout 'resources.pri') /o | Out-Host
if ($LASTEXITCODE) { throw "makepri new exited with $LASTEXITCODE" }

# MakeAppx checks the manifest against the package schema and fails on
# anything it doesn't accept, so a package that builds has a valid manifest.
$msix = Join-Path $dist 'HatchZip-x64.msix'
& $makeappx pack /d $layout /p $msix /o | Out-Host
if ($LASTEXITCODE) { throw "makeappx pack exited with $LASTEXITCODE" }

# An .msixupload is a zip of the package (and, optionally, symbols for
# crash reports, which this leaves out).
$upload = Join-Path $dist 'HatchZip-x64.msixupload'
$zip = Join-Path $work 'upload.zip'
Compress-Archive -Path $msix -DestinationPath $zip -Force
Move-Item -Force $zip $upload
Write-Host "built $msix and $upload, version $storeVersion"

if ($TestCertificate) {
    # The package's Publisher must match the subject of the certificate it's
    # signed with, so the throwaway certificate takes whatever the manifest
    # says. It's removed from the store once the package is signed; only
    # the public half is kept, as the .cer.
    $signtool = SdkTool signtool.exe
    $cert = New-SelfSignedCertificate -Type Custom -Subject $identity.Publisher `
        -KeyUsage DigitalSignature -FriendlyName 'HatchZip MSIX test' `
        -CertStoreLocation Cert:\CurrentUser\My -NotAfter (Get-Date).AddDays(30) `
        -TextExtension @('2.5.29.37={text}1.3.6.1.5.5.7.3.3', '2.5.29.19={text}')
    try {
        $password = [guid]::NewGuid().ToString()
        $pfx = Join-Path $work 'test.pfx'
        Export-PfxCertificate -Cert $cert -FilePath $pfx -Password (ConvertTo-SecureString $password -AsPlainText -Force) | Out-Null
        Export-Certificate -Cert $cert -FilePath (Join-Path $dist 'HatchZip-x64-test.cer') | Out-Null
        $signed = Join-Path $dist 'HatchZip-x64-test.msix'
        Copy-Item -Force $msix $signed
        $packages = @($signed)
        if (-not $ClassicOnly) {
            $menu = Join-Path $dist 'HatchZip.Menu-test.msix'
            & "$PSScriptRoot\..\windows\build-menu.ps1" $Version $identity.Publisher $menu
            $packages += $menu
        }
        & $signtool sign /fd SHA256 /f $pfx /p $password @packages | Out-Host
        if ($LASTEXITCODE) { throw "signtool exited with $LASTEXITCODE" }
        Write-Host "signed $signed with a throwaway certificate"
    } finally {
        Remove-Item -Force -ErrorAction SilentlyContinue $pfx
        Remove-Item -Force "Cert:\CurrentUser\My\$($cert.Thumbprint)"
    }
}
