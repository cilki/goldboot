# Make WinGet available to the account running the build. Windows registers
# App Installer, which provides WinGet, for a user a while after their first
# logon, and some install media don't include it at all, in which case it
# can't be registered and has to be installed from WinGet's release.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

function Test-WinGet { [bool](Get-Command winget -ErrorAction SilentlyContinue) }

if (Test-WinGet) { exit 0 }

$family = 'Microsoft.DesktopAppInstaller_8wekyb3d8bbwe'
if (Get-AppxPackage -AllUsers -Name Microsoft.DesktopAppInstaller) {
    try {
        Add-AppxPackage -RegisterByFamilyName -MainPackage $family
    } catch {
        Write-Host "Registering the installed App Installer failed: $_"
    }
    if (Test-WinGet) { exit 0 }
}

Write-Host 'Installing App Installer from the WinGet release'
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor 3072
$release = 'https://github.com/microsoft/winget-cli/releases/latest/download'
$dir = Join-Path $env:TEMP 'goldboot-winget'
New-Item -ItemType Directory -Force -Path $dir | Out-Null
try {
    $bundle = Join-Path $dir "$family.msixbundle"
    $zip = Join-Path $dir 'DesktopAppInstaller_Dependencies.zip'
    Invoke-WebRequest -UseBasicParsing -Uri "$release/$family.msixbundle" -OutFile $bundle
    Invoke-WebRequest -UseBasicParsing -Uri "$release/DesktopAppInstaller_Dependencies.zip" -OutFile $zip
    Expand-Archive -Path $zip -DestinationPath $dir -Force
    $dependencies = Get-ChildItem -Path (Join-Path $dir 'x64') -Filter *.appx | ForEach-Object FullName
    Add-AppxPackage -Path $bundle -DependencyPath $dependencies
} finally {
    Remove-Item -Recurse -Force -Path $dir -ErrorAction SilentlyContinue
}

if (-not (Test-WinGet)) {
    Write-Host 'WinGet still is not available after installing App Installer'
    exit 1
}
