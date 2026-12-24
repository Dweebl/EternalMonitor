# EternalMonitor release packaging script (zip, no installer)
# Usage: .\scripts\package.ps1
#
# FFmpeg runtime location: set the FFMPEG_DIR environment variable (the same
# one the build itself uses). If unset, falls back to .cargo\config.toml for
# developer machines that pin it there.

param(
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"
$repo = Split-Path -Parent $PSScriptRoot
Set-Location $repo

$version = [regex]::Match((Get-Content -Raw "host\Cargo.toml"), 'version\s*=\s*"([^"]+)"').Groups[1].Value
if (-not $version) { throw "Could not read the package version from host\Cargo.toml" }
$distDir = "dist"
$outDir = "build\out"
$zipName = Join-Path $outDir "EternalMonitor-v$version-windows-portable.zip"

function Resolve-FfmpegDir {
    if ($env:FFMPEG_DIR) { return $env:FFMPEG_DIR }
    if (Test-Path ".cargo\config.toml") {
        $cargoConfig = Get-Content -Raw ".cargo\config.toml"
        $m = [regex]::Match($cargoConfig, 'FFMPEG_DIR\s*=\s*\{\s*value\s*=\s*"([^"]+)"')
        if (-not $m.Success) { $m = [regex]::Match($cargoConfig, 'FFMPEG_DIR\s*=\s*"([^"]+)"') }
        if ($m.Success) { return $m.Groups[1].Value }
    }
    $localSdk = Join-Path $repo "build\sdk\ffmpeg-7.1.1"
    if (Test-Path (Join-Path $localSdk "bin\ffmpeg.exe")) { return $localSdk }
    throw "FFMPEG_DIR is not set. Point it at your FFmpeg 7.1 shared SDK (the folder containing bin\avcodec-*.dll)."
}

if (-not $SkipBuild) {
    Write-Host "[1/5] Building release binary..."
    cargo build --release --locked -p eternal-host -p eternal-updater
    if ($LASTEXITCODE -ne 0) { exit 1 }
} else {
    Write-Host "[1/5] Skipping cargo build (-SkipBuild)"
}

Write-Host "[2/5] Preparing dist/..."
if (Test-Path $distDir) { Remove-Item $distDir -Recurse -Force }
New-Item -ItemType Directory -Path $distDir | Out-Null

Write-Host "[3/5] Copying files..."
Copy-Item "target\release\eternal-host.exe" "$distDir\EternalMonitor-host.exe"
Copy-Item "target\release\eternal-updater.exe" "$distDir\EternalMonitor-updater.exe"
$ffmpegBin = Join-Path (Resolve-FfmpegDir) "bin"
Copy-Item "$ffmpegBin\*.dll" "$distDir\"
Copy-Item "$ffmpegBin\ffmpeg.exe" "$distDir\"
Copy-Item "README.md" "$distDir\"
Copy-Item "LICENSE" "$distDir\"
Copy-Item "scripts\QUICKSTART.txt" "$distDir\"
Copy-Item "host\assets\fonts\OFL.txt" "$distDir\Geist-OFL.txt"
Copy-Item "host\assets\fonts\Noto-OFL.txt" "$distDir\Noto-OFL.txt"
New-Item -ItemType Directory -Path "$distDir\scripts" -Force | Out-Null
foreach ($s in @("vdd-toggle.ps1", "vdd-tasks-setup.ps1", "vdd-tasks-remove.ps1")) {
    $src = Join-Path "installer\scripts" $s
    if (Test-Path $src) { Copy-Item $src "$distDir\scripts\" }
}
New-Item -ItemType Directory -Path "$distDir\data" -Force | Out-Null
@(
    "EternalMonitor Portable Mode"
    "All settings, logs, crash dumps, renderer cache, diagnostics, and updates stay inside .\data\."
    "Delete this folder to uninstall completely."
) | Set-Content -Path "$distDir\portable.txt" -Encoding UTF8

Write-Host "[4/5] Zipping..."
New-Item -ItemType Directory -Path $outDir -Force | Out-Null
Compress-Archive -Path "$distDir\*" -DestinationPath $zipName -Force

Write-Host "[5/5] SHA256..."
$hash = (Get-FileHash $zipName -Algorithm SHA256).Hash
Write-Host "SHA256: $hash"
Write-Host "Done: $zipName"
