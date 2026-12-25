<#
.SYNOPSIS
    Commit uninstaller for Windows x86_64.
.DESCRIPTION
    Removes commit.exe installed by install.ps1 and optionally cleans the User PATH
    entry, configuration, and checkpoints. Never touches Ollama, models, or Git repos.
.PARAMETER InstallDir
    Directory where commit.exe was installed. Defaults to "$env:LOCALAPPDATA\Programs\Commit".
.PARAMETER Purge
    Also remove Commit configuration and checkpoint directory (%APPDATA%\commit).
.PARAMETER DryRun
    Show what would be removed without making changes.
.PARAMETER NoPathUpdate
    Skip removing InstallDir from the current user's PATH environment variable.
#>
[CmdletBinding()]
param(
    [string]$InstallDir = $(if ($env:COMMIT_INSTALL_DIR) { $env:COMMIT_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Programs\Commit" }),
    [switch]$Purge,
    [switch]$DryRun,
    [switch]$NoPathUpdate
)

$ErrorActionPreference = "Stop"

$exePath = Join-Path $InstallDir "commit.exe"
$configDir = Join-Path $env:APPDATA "commit"
$removedBinary = $false

if (Test-Path -LiteralPath $exePath) {
    if ($DryRun) {
        Write-Host "[dry-run] Would remove binary: $exePath"
    }
    else {
        Remove-Item -LiteralPath $exePath -Force
        Write-Host "Removed binary: $exePath"
        $removedBinary = $true
    }
}
else {
    Write-Host "No Commit binary found at $exePath."
}

# Remove InstallDir itself only when it is empty.
if ((Test-Path -LiteralPath $InstallDir) -and ((Get-ChildItem -LiteralPath $InstallDir -Force | Measure-Object).Count -eq 0)) {
    if ($DryRun) {
        Write-Host "[dry-run] Would remove empty install directory: $InstallDir"
    }
    else {
        Remove-Item -LiteralPath $InstallDir -Force
        Write-Host "Removed empty install directory: $InstallDir"
    }
}

if (-not $NoPathUpdate) {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if ($userPath) {
        $normalizedInstall = $InstallDir.TrimEnd("\")
        $entries = $userPath -split ";" | Where-Object { $_ -ne "" }
        $filtered = @($entries | Where-Object { -not $_.TrimEnd("\").Equals($normalizedInstall, [System.StringComparison]::OrdinalIgnoreCase) })
        if ($filtered.Count -ne $entries.Count) {
            if ($DryRun) {
                Write-Host "[dry-run] Would remove $InstallDir from User PATH"
            }
            else {
                [Environment]::SetEnvironmentVariable("Path", ($filtered -join ";"), "User")
                Write-Host "Removed $InstallDir from User PATH. Restart PowerShell to refresh PATH."
            }
        }
    }
}

$cargoRoot = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }
$cargoBin = Join-Path $cargoRoot "bin\commit.exe"
if ((Test-Path -LiteralPath $cargoBin) -and (-not $cargoBin.Equals($exePath, [System.StringComparison]::OrdinalIgnoreCase))) {
    Write-Host "Note: a Cargo-installed binary exists at $cargoBin."
    Write-Host "      To remove it, run: cargo uninstall commit"
}

if ($Purge) {
    if (Test-Path -LiteralPath $configDir) {
        if ($DryRun) {
            Write-Host "[dry-run] Would remove config/checkpoint directory: $configDir"
        }
        else {
            Remove-Item -LiteralPath $configDir -Recurse -Force
            Write-Host "Removed config/checkpoint directory: $configDir"
        }
    }
}
else {
    Write-Host "Preserved configuration and checkpoints ($configDir). Pass -Purge to remove them."
}

if ((-not $DryRun) -and $removedBinary) {
    Write-Host "Commit uninstalled. Ollama and downloaded models were not modified."
}
