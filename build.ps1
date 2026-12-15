# RowCraft (Tauri 2.0 + Pure Rust Engine) — One-Click Build Script (zero Visual Studio required)
param(
    [switch]$DebugBuild,
    [switch]$Run
)

$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
$TauriDir = Join-Path $Root "src-tauri"
$ToolDir = Join-Path $TauriDir ".tools"
$Tc = Join-Path $env:USERPROFILE ".rustup\toolchains\stable-x86_64-pc-windows-gnu"
$Bin = Join-Path $Tc "lib\rustlib\x86_64-pc-windows-gnu\bin"
if (-not (Test-Path (Join-Path $ToolDir "dlltool.exe"))) {
    New-Item -ItemType Directory -Force -Path $ToolDir | Out-Null
    Copy-Item (Join-Path $Bin "llvm-ar.exe") (Join-Path $ToolDir "dlltool.exe") -Force
}
$env:PATH = "$ToolDir;$Tc\bin;$Bin;" + $env:PATH

Write-Host "[1/3] Building frontend (Vite + TypeScript + Monaco SQL)..." -ForegroundColor Cyan
Push-Location $Root
npm run build
Pop-Location

$WindresRs = Join-Path $ToolDir "windres.rs"
$WindresExe = Join-Path $ToolDir "windres.exe"
if ((-not (Test-Path $WindresExe)) -or ((Get-Item $WindresRs).LastWriteTime -gt (Get-Item $WindresExe).LastWriteTime)) {
    Write-Host "[2/3] Compiling embedded icon + manifest windres tool..." -ForegroundColor Cyan
    rustc -O -C linker=rust-lld.exe -C linker-flavor=ld.lld $WindresRs -o $WindresExe
}

Write-Host "[3/3] Building RowCraft Tauri 2.0 Rust binary..." -ForegroundColor Cyan
# Force tauri-build to re-embed .rsrc (icon + manifest) whenever windres changed
(Get-Item (Join-Path $TauriDir "icons\icon.ico")).LastWriteTime = Get-Date
Push-Location $TauriDir
if ($DebugBuild) {
    cargo build
    $OutDir = Join-Path $TauriDir "target\debug"
} else {
    cargo build --release
    $OutDir = Join-Path $TauriDir "target\release"
}
Pop-Location

# Remove any stale external WebView2Loader.dll — rowcraft-studio.exe is a true zero-DLL single file!
$OldDll = Join-Path $OutDir "WebView2Loader.dll"
if (Test-Path $OldDll) {
    Remove-Item $OldDll -Force -ErrorAction SilentlyContinue
}

$Exe = Join-Path $OutDir "rowcraft-studio.exe"
$SizeMB = [math]::Round((Get-Item $Exe).Length / 1MB, 2)
Write-Host "Build succeeded (true single-file, zero external DLL): $Exe ($SizeMB MB)" -ForegroundColor Green

if ($Run) {
    Start-Process explorer.exe -ArgumentList $Exe
}
