$ErrorActionPreference = "Stop"

$Repo = if ($env:OIC_GITHUB_REPO) { $env:OIC_GITHUB_REPO } else { "OpenIC-Lab/oic" }
$InstallDir = if ($env:OIC_INSTALL_DIR) { $env:OIC_INSTALL_DIR } else { Join-Path $HOME ".oic\bin" }
$Version = if ($env:OIC_VERSION) { $env:OIC_VERSION } else { "latest" }

$Arch = switch ($env:PROCESSOR_ARCHITECTURE) {
    "ARM64" { "aarch64" }
    default { "x86_64" }
}

$Asset = "oic-windows-$Arch.exe"
$BaseUrl = if ($Version -eq "latest") {
    "https://github.com/$Repo/releases/latest/download"
} else {
    "https://github.com/$Repo/releases/download/$Version"
}
$Url = "$BaseUrl/$Asset"
$SumsUrl = "$BaseUrl/SHA256SUMS"

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$Dest = Join-Path $InstallDir "oic.exe"
$TmpBin = Join-Path $InstallDir ".oic.install.$PID.exe.tmp"

try {
    Write-Host "Downloading $Url ..."
    Invoke-WebRequest -Uri $Url -OutFile $TmpBin

    try {
        $SumsText = (Invoke-WebRequest -Uri $SumsUrl -UseBasicParsing).Content
        foreach ($line in ($SumsText -split "`n")) {
            $parts = ($line.Trim() -split "\s+")
            if ($parts.Length -ge 2) {
                $file = $parts[1].TrimStart('*')
                if ($file -eq $Asset -or $file.EndsWith("/$Asset")) {
                    $expected = $parts[0].ToLowerInvariant()
                    $actual = (Get-FileHash -Path $TmpBin -Algorithm SHA256).Hash.ToLowerInvariant()
                    if ($actual -ne $expected) {
                        throw "SHA-256 verification failed for $Asset (expected $expected, got $actual)"
                    }
                    break
                }
            }
        }
    } catch {
        if ($_.Exception.Message -like "SHA-256 verification failed*") { throw }
    }

    if (Test-Path $Dest) {
        $Backup = "$Dest.old"
        if (Test-Path $Backup) { Remove-Item -Force $Backup -ErrorAction SilentlyContinue }
        Move-Item -Force $Dest $Backup -ErrorAction SilentlyContinue
    }
    Move-Item -Force $TmpBin $Dest
} finally {
    if (Test-Path $TmpBin) { Remove-Item -Force $TmpBin -ErrorAction SilentlyContinue }
}

# Best-effort sync of user-global OpenIC Agent Skill so AI Agents in any folder know `oic schematic` and `oic design`.
try { & $Dest agent setup --global --quiet 2>$null | Out-Null } catch {}

Write-Host "Installed oic -> $Dest"
Write-Host "Add $InstallDir to your user PATH if not already present, then run: oic version"
