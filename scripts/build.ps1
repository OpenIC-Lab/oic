<#
.SYNOPSIS
    Cross-platform release build script for `oic` CLI on Windows PowerShell.
.EXAMPLE
    .\scripts\build.ps1                           # Build native host Windows release binary
    .\scripts\build.ps1 -WindowsAll               # Build Windows x86_64 + ARM64 static MSVC binaries
    .\scripts\build.ps1 -All                      # Build all 8 platform targets (uses cargo-zigbuild for Linux)
    .\scripts\build.ps1 -Target x86_64-unknown-linux-musl
#>
param(
    [switch]$All,
    [switch]$WindowsAll,
    [string]$Target = "",
    [switch]$SkipTests
)

$ErrorActionPreference = "Stop"
$RootDir = Split-Path -Parent $PSScriptRoot
Push-Location $RootDir

try {
    $DistDir = if ($env:OIC_DIST_DIR) { $env:OIC_DIST_DIR } else { Join-Path $RootDir "dist" }
    New-Item -ItemType Directory -Force -Path $DistDir | Out-Null

    if (-not $SkipTests) {
        Write-Host "==> Running cargo test ..." -ForegroundColor Cyan
        cargo test
        if ($LASTEXITCODE -ne 0) { throw "cargo test failed with exit code $LASTEXITCODE" }
    }

    $HasZigBuild = $null -ne (Get-Command "cargo-zigbuild" -ErrorAction SilentlyContinue)

    function Get-ArtifactName([string]$Triple) {
        switch -Wildcard ($Triple) {
            "x86_64-unknown-linux-gnu*"   { return "oic-linux-x86_64-gnu" }
            "aarch64-unknown-linux-gnu*"  { return "oic-linux-aarch64-gnu" }
            "x86_64-unknown-linux-musl"   { return "oic-linux-x86_64-musl" }
            "aarch64-unknown-linux-musl"  { return "oic-linux-aarch64-musl" }
            "x86_64-apple-darwin"         { return "oic-darwin-x86_64" }
            "aarch64-apple-darwin"        { return "oic-darwin-aarch64" }
            "x86_64-pc-windows-*"         { return "oic-windows-x86_64.exe" }
            "aarch64-pc-windows-*"        { return "oic-windows-aarch64.exe" }
            default                       { return "oic-$Triple" }
        }
    }

    function Invoke-TargetBuild([string]$RustTarget, [string]$ZigTarget) {
        $Artifact = Get-ArtifactName $RustTarget
        Write-Host "==> Building $Artifact ($RustTarget) ..." -ForegroundColor Cyan

        $PrevEA = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        & rustup target add $RustTarget *> $null
        $ErrorActionPreference = $PrevEA

        if ($HasZigBuild -and ($RustTarget -like "*-linux-*" -or $RustTarget -like "*-apple-darwin")) {
            cargo zigbuild --release --target $ZigTarget
        } else {
            cargo build --release --target $RustTarget
        }
        if ($LASTEXITCODE -ne 0) {
            throw "Failed building target $RustTarget (exit code $LASTEXITCODE)"
        }

        $BinName = if ($RustTarget -like "*-windows-*") { "oic.exe" } else { "oic" }
        $SrcBin = Join-Path $RootDir "target\$RustTarget\release\$BinName"
        $DstBin = Join-Path $DistDir $Artifact
        Copy-Item -Force $SrcBin $DstBin
        Write-Host "    Saved -> $DstBin" -ForegroundColor Green
    }

    if ($Target -ne "") {
        Invoke-TargetBuild $Target $Target
    } elseif ($WindowsAll) {
        Invoke-TargetBuild "x86_64-pc-windows-msvc"  "x86_64-pc-windows-msvc"
        Invoke-TargetBuild "aarch64-pc-windows-msvc" "aarch64-pc-windows-msvc"
    } elseif ($All) {
        Invoke-TargetBuild "x86_64-pc-windows-msvc"    "x86_64-pc-windows-msvc"
        Invoke-TargetBuild "aarch64-pc-windows-msvc"   "aarch64-pc-windows-msvc"
        Invoke-TargetBuild "x86_64-unknown-linux-gnu"  "x86_64-unknown-linux-gnu.2.17"
        Invoke-TargetBuild "aarch64-unknown-linux-gnu" "aarch64-unknown-linux-gnu.2.17"
        Invoke-TargetBuild "x86_64-unknown-linux-musl" "x86_64-unknown-linux-musl"
        Invoke-TargetBuild "aarch64-unknown-linux-musl" "aarch64-unknown-linux-musl"
        Invoke-TargetBuild "x86_64-apple-darwin"       "x86_64-apple-darwin"
        Invoke-TargetBuild "aarch64-apple-darwin"      "aarch64-apple-darwin"
    } else {
        $HostLine = (rustc -vV | Select-String "^host:\s+(.+)$")
        $HostTriple = $HostLine.Matches[0].Groups[1].Value.Trim()
        Invoke-TargetBuild $HostTriple $HostTriple
    }

    # Write SHA256SUMS
    $SumLines = @()
    Get-ChildItem -Path $DistDir -File | Where-Object { $_.Name -like "oic-*" } | Sort-Object Name | ForEach-Object {
        $Hash = (Get-FileHash -Algorithm SHA256 -Path $_.FullName).Hash.ToLowerInvariant()
        $SumLines += "$Hash  $($_.Name)"
    }
    $SumFile = Join-Path $DistDir "SHA256SUMS"
    [System.IO.File]::WriteAllLines($SumFile, $SumLines)
    Write-Host "==> Checksums written to $SumFile" -ForegroundColor Green
} finally {
    Pop-Location
}
