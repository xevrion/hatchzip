$ErrorActionPreference = 'Stop'

# HatchZip-x64-setup.exe is an Inno Setup installer that always installs for
# the current user (PrivilegesRequired=lowest in packaging/windows/hatchzip.iss).
# It runs on ARM64 Windows through its x64 emulation, so there is no 32-bit
# or ARM64 download.
$packageArgs = @{
  packageName    = $env:ChocolateyPackageName
  fileType       = 'exe'
  url64bit       = 'https://github.com/xevrion/hatchzip/releases/download/v0.1.13/HatchZip-x64-setup.exe'
  checksum64     = '0d32e68c3989f7ccee8df1c1daab4591734d59f86148108dcfd247d078888c6e'
  checksumType64 = 'sha256'
  softwareName   = 'HatchZip'
  silentArgs     = '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP-'
  validExitCodes = @(0)
}

Install-ChocolateyPackage @packageArgs
