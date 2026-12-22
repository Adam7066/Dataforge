# Build target\package\Dataforge-<version>-windows-<arch>.zip:
#
#   Dataforge-<version>\
#     Dataforge.exe     # icon embedded by crates/dataforge-app/build.rs
#     LICENSE           # when the repository has one
#
# Run on Windows from the repository root:
#
#   powershell -ExecutionPolicy Bypass -File scripts\package-windows.ps1
#
# Needs Rust and Visual Studio Build Tools ("Desktop development with C++").
# The exe is unsigned, so SmartScreen asks on first launch.
$ErrorActionPreference = "Stop"

Set-Location (Join-Path $PSScriptRoot "..")

$metadata = cargo metadata --no-deps --format-version 1 | ConvertFrom-Json
$version = ($metadata.packages | Where-Object { $_.name -eq "dataforge-app" }).version
$arch = $env:PROCESSOR_ARCHITECTURE.ToLower()

# Link the MSVC runtime into the exe, so it starts on machines without the
# Visual C++ Redistributable (VCRUNTIME140.dll).
$env:RUSTFLAGS = "-C target-feature=+crt-static"
cargo build --release -p dataforge-app --locked
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$out = "target\package"
$name = "Dataforge-$version"
$stage = Join-Path $out $name
if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
New-Item -ItemType Directory -Path $stage | Out-Null

Copy-Item "target\release\dataforge.exe" (Join-Path $stage "Dataforge.exe")
if (Test-Path "LICENSE") { Copy-Item "LICENSE" $stage }

$zip = Join-Path $out "$name-windows-$arch.zip"
if (Test-Path $zip) { Remove-Item $zip -Force }
Compress-Archive -Path $stage -DestinationPath $zip
Write-Output $zip
