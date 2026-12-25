$ErrorActionPreference = "Stop"

$Repo = if ($env:OIC_GITHUB_REPO) { $env:OIC_GITHUB_REPO } else { "OpenIC-Lab/oic" }
$InstallDir = if ($env:OIC_INSTALL_DIR) { $env:OIC_INSTALL_DIR } else { Join-Path $HOME ".oic\bin" }
$VersionReq = if ($env:OIC_VERSION) { $env:OIC_VERSION } else { "latest" }
$DownloadSource = if ($env:OIC_DOWNLOAD_SOURCE) { $env:OIC_DOWNLOAD_SOURCE.ToLowerInvariant() } else { "auto" }
$NpmRegistry = (if ($env:OIC_NPM_REGISTRY) { $env:OIC_NPM_REGISTRY } else { "https://registry.npmmirror.com" }).TrimEnd('/')
$NpmCdnBase = (if ($env:OIC_NPM_CDN_BASE) { $env:OIC_NPM_CDN_BASE } else { "https://cdn.jsdelivr.net/npm" }).TrimEnd('/')
$ApiHost = (if ($env:OIC_API_HOST) { $env:OIC_API_HOST } else { "https://api.openic.tech" }).TrimEnd('/')

$Arch = switch ($env:PROCESSOR_ARCHITECTURE) {
    "ARM64" { "aarch64" }
    default { "x86_64" }
}
$NpmArch = if ($Arch -eq "aarch64") { "arm64" } else { "x64" }

$Asset = "oic-windows-$Arch.exe"
$NpmPkgShort = "oic-win32-$NpmArch"
$NpmPkg = "@openic/$NpmPkgShort"
$MainNpmPkg = "@openic/oic"

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$Dest = Join-Path $InstallDir "oic.exe"
$TmpDir = Join-Path $InstallDir ".oic.install.$PID"
New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null
$TmpBin = Join-Path $TmpDir "oic.exe"

function Compare-SemverGreater([string]$A, [string]$B) {
    if (-not $A -or -not $B) { return $false }
    $ca = ($A.TrimStart('v') -split '[-+]')[0]
    $cb = ($B.TrimStart('v') -split '[-+]')[0]
    try {
        return ([version]$ca -gt [version]$cb)
    } catch {
        return $false
    }
}

function Resolve-TargetVersion {
    if ($VersionReq -ne "latest") {
        return $VersionReq.TrimStart('v')
    }
    $apiVer = ""
    try {
        $apiResp = Invoke-RestMethod -Uri "$ApiHost/oic/version" -TimeoutSec 6 -UseBasicParsing
        if ($apiResp.latest) { $apiVer = "$($apiResp.latest)".TrimStart('v') }
    } catch {}

    $mirrorVer = ""
    try {
        $mResp = Invoke-RestMethod -Uri "$NpmRegistry/$NpmPkg/latest" -TimeoutSec 6 -UseBasicParsing
        if ($mResp.version) { $mirrorVer = "$($mResp.version)".TrimStart('v') }
    } catch {}

    if ($apiVer -and $mirrorVer) {
        if (Compare-SemverGreater $apiVer $mirrorVer) { return $apiVer }
        return $mirrorVer
    }
    if ($mirrorVer) { return $mirrorVer }
    if ($apiVer) { return $apiVer }
    return "latest"
}

function Test-CandidateBinary([string]$PathToBin) {
    if (-not (Test-Path $PathToBin)) { return $false }
    try {
        $prev = $env:OIC_AUTO_UPDATED
        $env:OIC_AUTO_UPDATED = "1"
        $out = (& $PathToBin --version 2>$null) -join ""
        $env:OIC_AUTO_UPDATED = $prev
        return ($LASTEXITCODE -eq 0 -and $out.Trim().StartsWith("oic "))
    } catch {
        return $false
    }
}

function Test-Sha256Sums([string]$BinPath, [string]$SumsUrl) {
    try {
        $sumsText = (Invoke-WebRequest -Uri $SumsUrl -TimeoutSec 10 -UseBasicParsing).Content
    } catch {
        return $true
    }
    foreach ($line in ($sumsText -split "`n")) {
        $parts = ($line.Trim() -split "\s+")
        if ($parts.Length -ge 2) {
            $file = $parts[1].TrimStart('*')
            if ($file -eq $Asset -or $file.EndsWith("/$Asset")) {
                $expected = $parts[0].ToLowerInvariant()
                $actual = (Get-FileHash -Path $BinPath -Algorithm SHA256).Hash.ToLowerInvariant()
                if ($actual -ne $expected) {
                    throw "SHA-256 verification failed for $Asset (expected $expected, got $actual)"
                }
                return $true
            }
        }
    }
    return $true
}

$InstalledSource = ""

function Try-NpmMirror([string]$Ver) {
    if (-not (Get-Command tar -ErrorAction SilentlyContinue)) { return $false }
    try {
        $meta = Invoke-RestMethod -Uri "$NpmRegistry/$NpmPkg/$Ver" -TimeoutSec 10 -UseBasicParsing
        if (-not $meta.version) { return $false }
        $resolvedVer = "$($meta.version)"
        $tarballUrl = if ($meta.dist.tarball) { "$($meta.dist.tarball)" } else { "$NpmRegistry/$NpmPkg/-/$NpmPkgShort-$resolvedVer.tgz" }
        $tgzPath = Join-Path $TmpDir "pkg.tgz"
        $extractDir = Join-Path $TmpDir "extract"
        if (Test-Path $extractDir) { Remove-Item -Recurse -Force $extractDir }
        New-Item -ItemType Directory -Force -Path $extractDir | Out-Null

        Write-Host "Downloading $NpmPkg@$resolvedVer via npmmirror CDN ($tarballUrl) ..."
        Invoke-WebRequest -Uri $tarballUrl -OutFile $tgzPath -TimeoutSec 60 -UseBasicParsing

        if ($meta.dist.shasum) {
            $expected = "$($meta.dist.shasum)".ToLowerInvariant()
            $actual = (Get-FileHash -Path $tgzPath -Algorithm SHA1).Hash.ToLowerInvariant()
            if ($actual -ne $expected) {
                Write-Warning "npmmirror tarball SHA-1 mismatch (expected $expected, got $actual)"
                return $false
            }
        }

        & tar -xzf $tgzPath -C $extractDir "package/bin/oic.exe" 2>$null
        $extracted = Join-Path $extractDir "package\bin\oic.exe"
        if (-not (Test-Path $extracted)) { return $false }
        Copy-Item -Force $extracted $TmpBin
        if (-not (Test-CandidateBinary $TmpBin)) { return $false }
        $script:InstalledSource = "npmmirror CDN ($NpmPkg@$resolvedVer)"
        return $true
    } catch {
        return $false
    }
}

function Try-JsDelivr([string]$Ver) {
    try {
        $tagVer = if ($Ver) { $Ver } else { "latest" }
        $binUrl = "$NpmCdnBase/$NpmPkg@$tagVer/bin/oic.exe"
        $sumsUrl = "$NpmCdnBase/$MainNpmPkg@$tagVer/SHA256SUMS"
        Write-Host "Downloading $NpmPkg@$tagVer via jsDelivr npm CDN ($binUrl) ..."
        Invoke-WebRequest -Uri $binUrl -OutFile $TmpBin -TimeoutSec 60 -UseBasicParsing
        $null = Test-Sha256Sums $TmpBin $sumsUrl
        if (-not (Test-CandidateBinary $TmpBin)) { return $false }
        $script:InstalledSource = "jsDelivr npm CDN ($NpmPkg@$tagVer)"
        return $true
    } catch {
        if ($_.Exception.Message -like "SHA-256 verification failed*") { throw }
        return $false
    }
}

function Try-GitHub([string]$Ver) {
    try {
        $baseUrl = if ($Ver -eq "latest") {
            "https://github.com/$Repo/releases/latest/download"
        } else {
            "https://github.com/$Repo/releases/download/v$($Ver.TrimStart('v'))"
        }
        $url = "$baseUrl/$Asset"
        $sumsUrl = "$baseUrl/SHA256SUMS"
        Write-Host "Downloading $url ..."
        Invoke-WebRequest -Uri $url -OutFile $TmpBin -TimeoutSec 60 -UseBasicParsing
        $null = Test-Sha256Sums $TmpBin $sumsUrl
        if (-not (Test-CandidateBinary $TmpBin)) { return $false }
        $script:InstalledSource = "GitHub Releases ($Asset)"
        return $true
    } catch {
        if ($_.Exception.Message -like "SHA-256 verification failed*") { throw }
        return $false
    }
}

try {
    $TargetVer = Resolve-TargetVersion
    $ok = $false
    switch ($DownloadSource) {
        "npmmirror" {
            $ok = Try-NpmMirror $TargetVer
            if (-not $ok -and $VersionReq -eq "latest" -and $TargetVer -ne "latest") {
                $ok = Try-NpmMirror "latest"
            }
        }
        "jsdelivr" { $ok = Try-JsDelivr $TargetVer }
        "github" { $ok = Try-GitHub $TargetVer }
        default {
            $ok = (Try-NpmMirror $TargetVer) -or (Try-JsDelivr $TargetVer) -or (Try-GitHub $TargetVer)
            if (-not $ok -and $VersionReq -eq "latest" -and $TargetVer -ne "latest") {
                $ok = (Try-NpmMirror "latest") -or (Try-JsDelivr "latest")
            }
        }
    }

    if (-not $ok) {
        throw "Failed to download oic from npmmirror CDN, jsDelivr CDN, and GitHub Releases. If npm is installed, run: npm i -g @openic/oic --registry=https://registry.npmmirror.com"
    }

    if (Test-Path $Dest) {
        $Backup = "$Dest.old"
        if (Test-Path $Backup) { Remove-Item -Force $Backup -ErrorAction SilentlyContinue }
        Move-Item -Force $Dest $Backup -ErrorAction SilentlyContinue
    }
    Move-Item -Force $TmpBin $Dest
} finally {
    if (Test-Path $TmpDir) { Remove-Item -Recurse -Force $TmpDir -ErrorAction SilentlyContinue }
}

# Best-effort sync of user-global OpenIC Agent Skill so AI Agents in any folder know `oic schematic` and `oic design`.
try { & $Dest agent setup --global --quiet 2>$null | Out-Null } catch {}

Write-Host "Installed oic -> $Dest (via $InstalledSource)"
Write-Host "Add $InstallDir to your user PATH if not already present, then run: oic version"
