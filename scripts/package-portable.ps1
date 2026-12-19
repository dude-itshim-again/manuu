$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
$TauriDir = Join-Path $RepoRoot "src-tauri"
$DistDir = Join-Path $RepoRoot "dist-portable"
$ReleaseDir = Join-Path $TauriDir "target\release"

Write-Host "[1/4] Running cargo check --bins..." -ForegroundColor Cyan
Push-Location $TauriDir
try {
    cargo check --bins
    if ($LASTEXITCODE -ne 0) { throw "cargo check --bins failed with exit code $LASTEXITCODE" }
} finally {
    Pop-Location
}

Write-Host "[2/4] Building Tauri release binary (manuu.exe)..." -ForegroundColor Cyan
Push-Location $RepoRoot
try {
    npm run tauri build -- --no-bundle
    if ($LASTEXITCODE -ne 0) { throw "tauri build failed with exit code $LASTEXITCODE" }
} finally {
    Pop-Location
}

Write-Host "[3/4] Ensuring release embed-worker.exe is up to date..." -ForegroundColor Cyan
Push-Location $TauriDir
try {
    cargo build --release --bin embed-worker
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release --bin embed-worker failed with exit code $LASTEXITCODE" }
} finally {
    Pop-Location
}

$MainExe = Join-Path $ReleaseDir "manuu.exe"
$WorkerExe = Join-Path $ReleaseDir "embed-worker.exe"
if (-not (Test-Path $MainExe)) { throw "Missing compiled main binary: $MainExe" }
if (-not (Test-Path $WorkerExe)) { throw "Missing compiled worker binary: $WorkerExe" }

Write-Host "[4/4] Assembling portable package in $DistDir..." -ForegroundColor Cyan
if (Test-Path $DistDir) {
    Remove-Item -Recurse -Force $DistDir
}
New-Item -ItemType Directory -Path $DistDir | Out-Null

$OutMain = Join-Path $DistDir "manuu.exe"
$OutWorker = Join-Path $DistDir "embed-worker.exe"
Copy-Item -Path $MainExe -Destination $OutMain -Force
Copy-Item -Path $WorkerExe -Destination $OutWorker -Force

$ReadmeContent = @"
Manuu — Local-First Launcher & Multimodal Memory Engine (Portable)
====================================================================

Quick Start
-----------
1. Run manuu.exe (starts silently in the Windows system tray).
2. Keep embed-worker.exe in the same folder for low-priority offline
   semantic indexing (MobileCLIP2-S0 ONNX).

Global Hotkeys
--------------
- Ctrl+Shift+Space  : Toggle / focus the Command Bar
- Ctrl+Shift+V      : Open Command Bar in push-to-talk Voice mode

Command Prefixes & Actions
--------------------------
- open <alias>      : Instant launch/focus (whatsapp, yt, gmail, chatgpt, ...)
- file: <query>     : Search only indexed local folders (PDF, notes, code, images)
- screen: <query>   : Search only captured screen history
- clip: <query>     : Browse / search clipboard history (Enter pastes back)
- dashboard         : Open Manuu Dashboard (Watched Folders, Workflows,
                      Privacy & Storage, Health & Backup)
- vol <0-100>, mute, unmute, snap left, snap right, lock, sleep (guarded)

Local Data Path
---------------
All SQLite data, captures, models, and logs are stored locally under:
  %LOCALAPPDATA%\com.manuu.app

Files inside %LOCALAPPDATA%\com.manuu.app:
  - memory.db   (SQLite WAL database + FTS5 + sqlite-vec)
  - captures\   (WebP screenshots)
  - models\     (MobileCLIP2-S0 ONNX models)
"@

Set-Content -Path (Join-Path $DistDir "README.txt") -Value $ReadmeContent -Encoding UTF8

$MainInfo = Get-Item $OutMain
$WorkerInfo = Get-Item $OutWorker
Write-Host ""
Write-Host "Portable package created at: $DistDir" -ForegroundColor Green
Write-Host ("  manuu.exe        : {0:N0} bytes ({1:N2} MB)" -f $MainInfo.Length, ($MainInfo.Length / 1MB))
Write-Host ("  embed-worker.exe : {0:N0} bytes ({1:N2} MB)" -f $WorkerInfo.Length, ($WorkerInfo.Length / 1MB))
