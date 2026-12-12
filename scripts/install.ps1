$ErrorActionPreference = "Stop"

$Repo = if ($env:OIC_GITHUB_REPO) { $env:OIC_GITHUB_REPO } else { "OpenIC-Lab/oic" }
$InstallDir = if ($env:OIC_INSTALL_DIR) { $env:OIC_INSTALL_DIR } else { Join-Path $HOME ".oic\bin" }
$Version = if ($env:OIC_VERSION) { $env:OIC_VERSION } else { "latest" }

$Arch = switch ($env:PROCESSOR_ARCHITECTURE) {
    "ARM64" { "aarch64" }
    default { "x86_64" }
}

$Asset = "oic-windows-$Arch.exe"
$Url = if ($Version -eq "latest") {
    "https://github.com/$Repo/releases/latest/download/$Asset"
} else {
    "https://github.com/$Repo/releases/download/$Version/$Asset"
}

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$Dest = Join-Path $InstallDir "oic.exe"

Write-Host "Downloading $Url ..."
Invoke-WebRequest -Uri $Url -OutFile $Dest

Write-Host "Installed oic -> $Dest"
Write-Host "Add $InstallDir to your user PATH if not already present, then run: oic version"
