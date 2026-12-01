# Build the Windows desktop app: dist\iOS App Refresher\ios-app-refresher.exe
# (with refresher.exe beside it, which the daily schedule runs).
#
#   .\scripts\build-app.ps1          build into dist\
#   .\scripts\build-app.ps1 -Zip     also make dist\iOS-App-Refresher-windows.zip
#
# Needs Rust 1.89+ (rustup) with the MSVC toolchain, and — to talk to the
# iPhone — Apple Devices / iTunes installed (Apple Mobile Device Service).
param([switch]$Zip)
$ErrorActionPreference = 'Stop'

$Root = Split-Path -Parent $PSScriptRoot
cargo build --release --manifest-path (Join-Path $Root 'Cargo.toml') -p refresher -p refresher-app
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$Out = Join-Path $Root 'dist\iOS App Refresher'
New-Item -ItemType Directory -Force -Path $Out | Out-Null
Copy-Item (Join-Path $Root 'target\release\ios-app-refresher.exe') $Out -Force
Copy-Item (Join-Path $Root 'target\release\refresher.exe') $Out -Force
Write-Host "✓ $Out\ios-app-refresher.exe"

if ($Zip) {
    $ZipPath = Join-Path $Root 'dist\iOS-App-Refresher-windows.zip'
    Compress-Archive -Path "$Out\*" -DestinationPath $ZipPath -Force
    Write-Host "✓ $ZipPath"
}
