# Reproducible sanitized release build & OpenWrt packaging script (Windows -> Linux x86_64 musl)
param(
    [string]$Version = "0.1.0",
    [string]$Target = "x86_64-unknown-linux-musl",
    [string]$Arch = "x86_64",
    [string]$OpkgArch = "x86_64"
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path $PSScriptRoot -Parent
$RealRoot = (Get-Item $RepoRoot).Target
Set-Location $RepoRoot

New-Item -ItemType Directory -Force -Path "dist" | Out-Null

$remap = "--remap-path-prefix=$env:USERPROFILE=/build --remap-path-prefix=$RepoRoot=/src"
if (-not [string]::IsNullOrWhiteSpace($RealRoot)) {
    $remap = "$remap --remap-path-prefix=$RealRoot=/src"
}
$env:RUSTFLAGS = "$remap -C target-feature=+crt-static -C linker=rust-lld -C link-self-contained=yes"
cargo build --release --target $Target

$BuiltBin = Join-Path $RepoRoot "target\$Target\release\quietfm"
$DistBin = Join-Path $RepoRoot "dist\quietfm"
Copy-Item $BuiltBin $DistBin -Force

powershell -ExecutionPolicy Bypass -File ".\scripts\sanitize-check.ps1" -BinaryPath $DistBin

if (Get-Command py -ErrorAction SilentlyContinue) {
    & py -3 ".\scripts\package-openwrt.py" --binary $DistBin --version $Version --arch $Arch --opkg-arch $OpkgArch --out-dir "dist"
} elseif (Get-Command python3 -ErrorAction SilentlyContinue) {
    & python3 ".\scripts\package-openwrt.py" --binary $DistBin --version $Version --arch $Arch --opkg-arch $OpkgArch --out-dir "dist"
} else {
    & python ".\scripts\package-openwrt.py" --binary $DistBin --version $Version --arch $Arch --opkg-arch $OpkgArch --out-dir "dist"
}
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Remove-Item $DistBin -Force

Write-Host "Release artifacts ready in dist/" -ForegroundColor Green
