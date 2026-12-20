# MiConnectLite GPUI shell build script (Windows).
#
# Usage:
#   powershell -ExecutionPolicy Bypass -File build.ps1           # debug build
#   powershell -ExecutionPolicy Bypass -File build.ps1 -Release  # release build
#   powershell -ExecutionPolicy Bypass -File build.ps1 -Test     # build + unit tests
#
# Output: C:\mcl-target\<profile>\MiConnectLite.exe
#
# Why this script exists: with a non-ASCII repo path, aws-lc-sys NASM/CMake
# fails on source/artifact paths, so all C-toolchain artifacts go to the
# ASCII-only C:\mcl-target. Release needs NASM on PATH (debug uses C fallback).
param(
    [switch]$Release,
    [switch]$Test,
    [switch]$Clean
)

$ErrorActionPreference = "Stop"

# --- MSVC 环境初始化（INCLUDE/LIB/PATH）---
# Prefer vswhere so both local Visual Studio installs and GitHub's windows
# runners work; keep the 18 Enterprise path as a fallback.
$vcvars = $null
$vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
if (Test-Path $vswhere) {
    $vsRoot = & $vswhere -latest -prerelease -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath | Select-Object -First 1
    if ($vsRoot) {
        $candidate = Join-Path $vsRoot.Trim() "VC\Auxiliary\Build\vcvars64.bat"
        if (Test-Path $candidate) { $vcvars = $candidate }
    }
}
if (-not $vcvars) {
    $candidate = "C:\Program Files\Microsoft Visual Studio\18\Enterprise\VC\Auxiliary\Build\vcvars64.bat"
    if (Test-Path $candidate) { $vcvars = $candidate }
}
if (-not $vcvars) { throw "vcvars64.bat not found; install the Visual Studio C++ x64 build tools" }
Write-Host ("Using " + $vcvars)
$marker = [System.IO.Path]::GetTempFileName()
$q = [char]34
$cmdline = $q + $vcvars + $q + " && set > " + $q + $marker + $q
cmd /c $cmdline | Out-Null
Get-Content $marker | ForEach-Object {
    if ($_ -match "^([^=]+)=(.*)$") {
        $k = $Matches[1]; $v = $Matches[2]
        switch ($k) {
            "INCLUDE" { $env:INCLUDE = $v }
            "LIB" { $env:LIB = $v }
            "LIBPATH" { $env:LIBPATH = $v }
            "PATH" { $env:PATH = $v }
        }
    }
}
Remove-Item $marker -ErrorAction SilentlyContinue
Write-Host ("MSVC env initialized (INCLUDE={0})" -f ($null -ne $env:INCLUDE))

# --- Keep artifacts on an ASCII-only path ---
$env:CARGO_TARGET_DIR = "C:\mcl-target"
$env:RUSTC_WRAPPER = ""
$env:CC = "cl.exe"
if ($Clean) {
    cargo clean
    exit $LASTEXITCODE
}

# --- aws-lc-sys: debug uses C fallback (no NASM); release requires NASM ---
if ($Release) {
    $env:AWS_LC_SYS_NO_ASM = $null
    Remove-Item Env:AWS_LC_SYS_NO_ASM -ErrorAction SilentlyContinue
    if (-not (Get-Command nasm -ErrorAction SilentlyContinue)) {
        Write-Warning "release build needs NASM (not found on PATH); continuing anyway"
    }
} else {
    $env:AWS_LC_SYS_NO_ASM = "1"
}

Set-Location $PSScriptRoot

# --- Build ---
if ($env:GITHUB_ACTIONS -eq "true") {
    # Cloud release builds validate both workspaces before packaging.
    $gate = Join-Path $PSScriptRoot "..\..\gate.ps1"
    & powershell -NoProfile -ExecutionPolicy Bypass -File $gate
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    Set-Location (Join-Path $PSScriptRoot "..\..")
    cargo build --release --locked -p mc-daemon
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    Set-Location $PSScriptRoot
}

# A running instance locks the exe; stop it before relinking.
Get-Process MiConnectLite, mcl-desktop-gpui -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 300
$profileArg = if ($Release) { "--release" } else { "" }
if ($Test) {
    cmd /c "cargo test --locked --features headless-tests $profileArg 2>&1" | Select-Object -Last 20
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}
cmd /c "cargo build --locked $profileArg 2>&1" | Select-Object -Last 8
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$dir = if ($Release) { "release" } else { "debug" }
$projectArtifact = Join-Path $PSScriptRoot "target\$dir\MiConnectLite.exe"
$installedDir = "C:\mcl-target\$dir"
$installedExe = Join-Path $installedDir "MiConnectLite.exe"
if ((Test-Path $projectArtifact) -and ((Resolve-Path $projectArtifact).Path -ne $installedExe)) {
    $installedHash = if (Test-Path $installedExe) { (Get-FileHash $installedExe -Algorithm SHA256).Hash } else { "" }
    $projectHash = (Get-FileHash $projectArtifact -Algorithm SHA256).Hash
    if ($installedHash -ne $projectHash) {
        New-Item -ItemType Directory -Force -Path $installedDir | Out-Null
        Copy-Item $projectArtifact $installedExe -Force
        $projectPdb = Join-Path $PSScriptRoot "target\$dir\MiConnectLite.pdb"
        if (Test-Path $projectPdb) {
            Copy-Item $projectPdb (Join-Path $installedDir "MiConnectLite.pdb") -Force
        }
    }
}
Write-Host ("Done: C:\mcl-target\{0}\MiConnectLite.exe" -f $dir)
