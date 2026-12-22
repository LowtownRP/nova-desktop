<#
.SYNOPSIS
  Compile Nova Desktop en installateur Windows .exe (NSIS) directement sur ton PC Windows.
  Prérequis : Rustup (MSVC), Visual Studio Build Tools (C++), WebView2 (pré-installé Windows 11).
  Aucun Node.js/npm requis.
#>
param(
    [string]$SigningKeyPath = "$env:USERPROFILE\.tauri\nova.key",
    [string]$GithubRepo = ""
)

$ErrorActionPreference = "Stop"

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "Rust/Cargo introuvable. Installe rustup : https://rustup.rs"
}
if (-not (Get-Command cargo-tauri -ErrorAction SilentlyContinue)) {
    cargo install tauri-cli --version "^2" --locked
}

cargo test -p nova-client
cargo clippy -p nova-client --all-targets -- -D warnings

$confPath = "apps\nova-desktop\src-tauri\tauri.conf.json"
$conf = Get-Content $confPath -Raw | ConvertFrom-Json
if ($GithubRepo) {
    $conf.plugins.updater.endpoints = @("https://github.com/$GithubRepo/releases/latest/download/latest.json")
    $conf | ConvertTo-Json -Depth 10 | Set-Content -Path $confPath -Encoding UTF8
}

$extraArgs = @()
if (Test-Path $SigningKeyPath) {
    $env:TAURI_SIGNING_PRIVATE_KEY = (Get-Content -Raw $SigningKeyPath)
    Write-Host "Clé de signature chargée : $SigningKeyPath" -ForegroundColor Green
} else {
    Write-Warning "Clé privée absente ($SigningKeyPath) : build du .exe sans artefacts d'auto-update."
    $extraArgs = @("--config", '{"bundle":{"createUpdaterArtifacts":false}}')
}

Push-Location "apps\nova-desktop\src-tauri"
try {
    cargo tauri build --bundles nsis @extraArgs
} finally {
    Pop-Location
}

$exe = Get-ChildItem "target\release\bundle\nsis" -Filter "*-setup.exe" | Select-Object -First 1
Write-Host "Installateur .exe prêt : $($exe.FullName)" -ForegroundColor Green
