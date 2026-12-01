# The one script (Windows): keep every registered iOS app installed and signed.
#
#   .\scripts\refresh.ps1                  refresh every enabled app that needs it
#   .\scripts\refresh.ps1 my-app      just that app
#   .\scripts\refresh.ps1 status           any other refresher command passes through
#
# Builds refresher.exe on first use (and whenever its source changes), then runs it.
# Note: building from source needs macOS. On Windows, refresher signs and installs
# the .ipa files a Mac exports, with your Apple ID (run `refresher login` once).
$ErrorActionPreference = 'Stop'

$Root = Split-Path -Parent $PSScriptRoot
$Bin = Join-Path $Root 'target\release\refresher.exe'

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Write-Error 'cargo not found - install Rust from https://rustup.rs'
}

$stale = -not (Test-Path $Bin)
if (-not $stale) {
    $binTime = (Get-Item $Bin).LastWriteTime
    $stale = [bool](Get-ChildItem -Recurse -File (Join-Path $Root 'crates'), (Join-Path $Root 'Cargo.toml'), (Join-Path $Root 'Cargo.lock') |
        Where-Object { $_.LastWriteTime -gt $binTime } | Select-Object -First 1)
}
if ($stale) {
    Write-Host '• building refresher (release)...'
    cargo build --release --quiet --manifest-path (Join-Path $Root 'Cargo.toml') -p refresher
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

$passthrough = 'add','remove','enable','disable','list','status','devices','doctor','schedule','config','refresh','login','logout','autostart','help','--help','-h','--version','-V'
if ($args.Count -gt 0 -and $passthrough -contains $args[0]) {
    & $Bin @args
} else {
    & $Bin refresh @args
}
exit $LASTEXITCODE
