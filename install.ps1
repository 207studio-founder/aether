param(
    [string]$Tag = $(if ($env:AETHER_TAG) { $env:AETHER_TAG } else { "nightly" }),
    [string]$Repo = $(if ($env:AETHER_REPO) { $env:AETHER_REPO } else { "207studio-oss/aether" }),
    [string]$InstallDir = $(if ($env:AETHER_INSTALL_DIR) { $env:AETHER_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "aether\bin" }),
    [switch]$Stable
)

$ErrorActionPreference = "Stop"

if ($Stable) {
    try {
        $latest = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers @{ Accept = "application/vnd.github+json" }
    } catch {
        $statusCode = $null
        if ($_.Exception.Response) {
            $statusCode = [int]$_.Exception.Response.StatusCode
        }
        if ($statusCode -eq 404) {
            throw "No stable (v*) release has been published yet for $Repo; omit -Stable or use the default nightly channel for rolling main builds."
        }
        throw "Failed to resolve latest stable release tag for $Repo (HTTP $statusCode): $($_.Exception.Message)"
    }
    if (-not $latest.tag_name) {
        throw "Latest stable release response for $Repo is missing tag_name"
    }
    $Tag = [string]$latest.tag_name
}

$arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
$target = switch ($arch) {
    "X64" { "x86_64-pc-windows-msvc" }
    "Arm64" { "x86_64-pc-windows-msvc" }
    default { throw "Unsupported Windows architecture: $arch" }
}

$assetName = "aether-$target.exe"
$baseUrl = "https://github.com/$Repo/releases/download/$Tag"

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$targetExe = Join-Path $InstallDir "aether.exe"
$backupOld = Join-Path $InstallDir "aether.exe.old"
$stagedExe = Join-Path $InstallDir (".aether-install-$PID.exe")

Write-Host "Installing Aether ($target, tag=$Tag) into $InstallDir..."

$manifestUrl = "$baseUrl/manifest.json"
$manifest = Invoke-RestMethod -Uri $manifestUrl
$assetMeta = $manifest.assets.$target
if (-not $assetMeta -or -not $assetMeta.sha256) {
    throw "Release tag '$Tag' does not publish $target in manifest.json"
}

$expectedSha = ([string]$assetMeta.sha256).Trim().ToLowerInvariant()
$downloadUrl = "$baseUrl/$($assetMeta.name)"

try {
    Invoke-WebRequest -Uri $downloadUrl -OutFile $stagedExe -UseBasicParsing
    $actualSha = (Get-FileHash -Path $stagedExe -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actualSha -ne $expectedSha) {
        throw "SHA-256 mismatch for $($assetMeta.name): expected $expectedSha, got $actualSha"
    }

    $verOut = & $stagedExe --version
    if ($LASTEXITCODE -ne 0 -or -not ($verOut -like "aether *")) {
        throw "Staged binary failed --version smoke check: $verOut"
    }

    if (Test-Path $backupOld) {
        Remove-Item -Path $backupOld -Force -ErrorAction SilentlyContinue
    }
    $movedOld = $false
    if (Test-Path $targetExe) {
        Move-Item -Path $targetExe -Destination $backupOld -Force
        $movedOld = $true
    }
    try {
        Move-Item -Path $stagedExe -Destination $targetExe -Force
    } catch {
        if ($movedOld -and (Test-Path $backupOld)) {
            Move-Item -Path $backupOld -Destination $targetExe -Force -ErrorAction SilentlyContinue
        }
        throw
    }
    Remove-Item -Path $backupOld -Force -ErrorAction SilentlyContinue
    Write-Host "Verified SHA-256 ($($actualSha.Substring(0, 12))..) and installed $verOut -> $targetExe"
} finally {
    if (Test-Path $stagedExe) {
        Remove-Item -Path $stagedExe -Force -ErrorAction SilentlyContinue
    }
}

$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
$segments = @()
if ($userPath) {
    $segments = $userPath.Split(";") | Where-Object { $_ -ne "" }
}
$alreadyInPath = $false
foreach ($seg in $segments) {
    if ($seg.TrimEnd("\").Equals($InstallDir.TrimEnd("\"), [System.StringComparison]::OrdinalIgnoreCase)) {
        $alreadyInPath = $true
        break
    }
}
if (-not $alreadyInPath) {
    $newUserPath = if ($userPath) { "$InstallDir;$userPath" } else { $InstallDir }
    [Environment]::SetEnvironmentVariable("Path", $newUserPath, "User")
    if (-not ($env:Path -like "*$InstallDir*")) {
        $env:Path = "$InstallDir;$env:Path"
    }
    Write-Host "Added $InstallDir to User PATH (restart open shells if needed)."
}

Write-Host ""
Write-Host "Next steps:"
Write-Host "  1. aether doctor    # Verify Job Object isolation, PATH hygiene, and POSIX sh.exe"
Write-Host "  2. aether setup     # Connect OpenAI OAuth, OpenRouter, or API key"
Write-Host "  3. aether update    # Latest stable release by default, use --nightly for rolling builds"
