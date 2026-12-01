# Builds parley-hub.exe on this machine for testing before anything goes to main.
#   powershell -ExecutionPolicy Bypass -File scripts\build-local.ps1          # release .exe
#   powershell -ExecutionPolicy Bypass -File scripts\build-local.ps1 -Test    # tests first
# Needs: Rust (rustup), VS Build Tools with C++ (brings CMake), Strawberry Perl.
param([switch]$Test)
$ErrorActionPreference = "Stop"

$perl = "$env:USERPROFILE\tools\strawberry-perl\perl\bin"
$cmake = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\2022\BuildTools\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin"
foreach ($dir in @($perl, $cmake)) {
    if (-not (Test-Path $dir)) { throw "Missing $dir (see README: Compilar no Windows)" }
}
# Git's own perl cannot configure the vendored OpenSSL, so Strawberry's goes first.
$env:PATH = "$perl;$env:USERPROFILE\.cargo\bin;$cmake;$env:PATH"

Set-Location (Split-Path $PSScriptRoot -Parent)
if ($Test) {
    cargo test --locked
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}
cargo build --locked --release
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$exe = Resolve-Path "target\release\parley-hub.exe"
Write-Host "`nPronto: $exe"
