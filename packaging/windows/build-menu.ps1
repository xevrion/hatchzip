# Only the identity, logos and Explorer registrations live in the MSIX.
# Add-AppxPackage supplies the directory containing the EXE and DLL.
param(
    [Parameter(Mandatory)] [string] $Version,
    [Parameter(Mandatory)] [string] $Publisher,
    [Parameter(Mandatory)] [string] $Output
)
$ErrorActionPreference = 'Stop'
$makeappx = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\10.*\x64\makeappx.exe" |
    Sort-Object { [version]$_.Directory.Parent.Name } | Select-Object -Last 1
if (-not $makeappx) { throw 'Install the Windows SDK to build the Explorer package.' }
$store = Join-Path $PSScriptRoot '..\msstore'
$layout = Join-Path $PSScriptRoot '..\..\dist\menu-layout'
New-Item -ItemType Directory -Force $layout | Out-Null
foreach ($logo in 'StoreLogo', 'Square44x44Logo', 'Square150x150Logo') {
    Copy-Item "$store\Assets\$logo.scale-100.png" "$layout\$logo.png" -Force
}

# Share the COM classes and verbs with the Store package. Do not register
# another Start entry, file associations or execution aliases.
$manifest = [xml](Get-Content -Raw -Encoding UTF8 "$PSScriptRoot\MenuManifest.xml")
$manifest.Package.Identity.Publisher = $Publisher
$plain = ($Version -split '[-+]')[0]
if ($plain -notmatch '^(\d+)\.(\d+)\.(\d+)$') { throw "Unexpected version $Version" }
# Use the same monotonically increasing version as the Store build.
$manifest.Package.Identity.Version = @(([int]$Matches[1] + 1), $Matches[2], $Matches[3], 0) -join '.'
$source = [xml](Get-Content -Raw -Encoding UTF8 "$store\AppxManifest.xml")
$extensions = $manifest.SelectSingleNode("//*[local-name()='Extensions']")
foreach ($category in 'windows.comServer', 'windows.fileExplorerContextMenus') {
    $node = $source.SelectSingleNode("//*[@Category='$category']")
    [void]$extensions.AppendChild($manifest.ImportNode($node, $true))
}
$manifest.Save((Join-Path $layout 'AppxManifest.xml'))
# The external executable and DLL are deliberately absent from the layout.
& $makeappx.FullName pack /d $layout /p $Output /nv /o
if ($LASTEXITCODE) { throw "makeappx exited with $LASTEXITCODE" }
