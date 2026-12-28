# Copies the release build to %LOCALAPPDATA%\Programs\fastrecord and sets it to start with Windows.
# Build first: cargo build --release
# Remove it again with: .\install.ps1 -Uninstall
param([switch]$Uninstall)

$ErrorActionPreference = 'Stop'
$dir = Join-Path $env:LOCALAPPDATA 'Programs\fastrecord'
$exe = Join-Path $dir 'fastrecord.exe'

function Stop-Fastrecord {
    Get-Process fastrecord -ErrorAction SilentlyContinue | Stop-Process -Force
    Start-Sleep -Milliseconds 500
}

if ($Uninstall) {
    Stop-Fastrecord
    if (Test-Path $exe) { & $exe --disable-startup }
    if (Test-Path $dir) { Remove-Item $dir -Recurse -Force }
    Write-Host 'Removed. Your config and clips were left alone.'
    return
}

$src = Join-Path $PSScriptRoot 'target\release\fastrecord.exe'
if (-not (Test-Path $src)) { throw "Not found: $src. Run cargo build --release first." }

Stop-Fastrecord
New-Item -ItemType Directory -Force $dir | Out-Null
Copy-Item $src $exe -Force
& $exe --enable-startup
Start-Process $exe
Write-Host "Installed to $dir. It will start with Windows."
