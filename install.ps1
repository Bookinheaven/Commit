<#
.SYNOPSIS
    Commit release installer for Windows x86_64.
.DESCRIPTION
    Downloads the matching GitHub Release archive, verifies its SHA-256 checksum,
    and installs commit.exe into %LOCALAPPDATA%\Programs\Commit.
.PARAMETER Version
    Release tag to install (e.g. v0.2.0 or 0.2.0). Defaults to the latest GitHub release.
.PARAMETER InstallDir
    Destination directory. Defaults to "$env:LOCALAPPDATA\Programs\Commit".
.PARAMETER Archive
    Optional path to a local .zip release archive for offline installation.
.PARAMETER Checksum
    Optional path to the SHA-256 checksum file for -Archive (defaults to "<Archive>.sha256").
.PARAMETER NoPathUpdate
    Skip modifying the current user's PATH environment variable.
#>
[CmdletBinding()]
param(
    [string]$Version = $env:COMMIT_VERSION,
    [string]$InstallDir = $(if ($env:COMMIT_INSTALL_DIR) { $env:COMMIT_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Programs\Commit" }),
    [string]$Archive = "",
    [string]$Checksum = "",
    [switch]$NoPathUpdate
)

$ErrorActionPreference = "Stop"
$Repo = "Bookinheaven/Commit"
$Target = "x86_64-pc-windows-msvc"

# Enforce Windows x86_64.
if ($env:OS -ne "Windows_NT") {
    throw "This installer supports Windows x86_64 only. On Linux, use install.sh."
}
$arch = $env:PROCESSOR_ARCHITECTURE
if ($env:PROCESSOR_ARCHITEW6432) {
    $arch = $env:PROCESSOR_ARCHITEW6432
}
if ($arch -ne "AMD64") {
    throw "This installer supports Windows x86_64 (AMD64) only (detected: $arch). Build from source with: cargo install --path . --locked"
}

$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("commit-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null

try {
    if ($Archive) {
        if (-not (Test-Path -LiteralPath $Archive)) {
            throw "Archive not found: $Archive"
        }
        if (-not $Checksum) {
            $Checksum = "$Archive.sha256"
        }
        if (-not (Test-Path -LiteralPath $Checksum)) {
            throw "Checksum file not found: $Checksum"
        }
        $archivePath = Join-Path $tmpDir ([System.IO.Path]::GetFileName($Archive))
        $checksumPath = "$archivePath.sha256"
        Copy-Item -LiteralPath $Archive -Destination $archivePath -Force
        Copy-Item -LiteralPath $Checksum -Destination $checksumPath -Force
    }
    else {
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        if (-not $Version) {
            Write-Host "Resolving latest release for $Repo..."
            $latest = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -UseBasicParsing
            $Version = $latest.tag_name
            if (-not $Version) {
                throw "Could not determine latest release tag. Pass -Version <tag> explicitly."
            }
        }
        $tag = if ($Version.StartsWith("v")) { $Version } else { "v$Version" }
        $archiveName = "commit-$tag-$Target.zip"
        $baseUrl = "https://github.com/$Repo/releases/download/$tag"
        $archivePath = Join-Path $tmpDir $archiveName
        $checksumPath = "$archivePath.sha256"

        Write-Host "Downloading $archiveName..."
        Invoke-WebRequest -Uri "$baseUrl/$archiveName" -OutFile $archivePath -UseBasicParsing
        Invoke-WebRequest -Uri "$baseUrl/$archiveName.sha256" -OutFile $checksumPath -UseBasicParsing
    }

    Write-Host "Verifying SHA-256 checksum..."
    $checksumText = (Get-Content -LiteralPath $checksumPath -Raw).Trim()
    if (-not $checksumText) {
        throw "Checksum file is empty or malformed."
    }
    $expectedHash = ($checksumText -split "\s+")[0].ToLowerInvariant()
    $actualHash = (Get-FileHash -LiteralPath $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actualHash -ne $expectedHash) {
        throw "SHA-256 mismatch! expected=$expectedHash actual=$actualHash"
    }
    Write-Host "Checksum verified ($actualHash)."

    $extractDir = Join-Path $tmpDir "extract"
    Expand-Archive -LiteralPath $archivePath -DestinationPath $extractDir -Force

    $bin = Get-ChildItem -Path $extractDir -Recurse -Filter "commit.exe" -File | Select-Object -First 1
    if (-not $bin) {
        throw "Archive did not contain commit.exe."
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $destExe = Join-Path $InstallDir "commit.exe"
    Copy-Item -LiteralPath $bin.FullName -Destination $destExe -Force
    Write-Host "Installed Commit to $destExe"

    & $destExe --version

    if (-not $NoPathUpdate) {
        $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
        $entries = @()
        if ($userPath) {
            $entries = $userPath -split ";" | Where-Object { $_ -ne "" }
        }
        $normalizedInstall = $InstallDir.TrimEnd("\")
        $alreadyPresent = $entries | Where-Object { $_.TrimEnd("\").Equals($normalizedInstall, [System.StringComparison]::OrdinalIgnoreCase) }
        if (-not $alreadyPresent) {
            $newPath = (($entries + $InstallDir) -join ";")
            [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
            Write-Host "Added $InstallDir to your User PATH. Restart PowerShell to use 'commit'."
        }
    }
}
finally {
    if (Test-Path -LiteralPath $tmpDir) {
        Remove-Item -LiteralPath $tmpDir -Recurse -Force
    }
}
