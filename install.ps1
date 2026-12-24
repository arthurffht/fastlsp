# fastlsp installer for Windows (x64 & ARM64)
# Usage: irm https://raw.githubusercontent.com/arthurffht/fastlsp/main/install.ps1 | iex
$ErrorActionPreference = 'Stop'

$Repo = 'arthurffht/fastlsp'
$InstallDir = if ($env:FASTLSP_INSTALL_DIR) {
    $env:FASTLSP_INSTALL_DIR
} else {
    Join-Path $env:LOCALAPPDATA 'fastlsp'
}

function Get-FastLspTarget {
    $arch = $null
    try {
        $arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    } catch {
        $arch = $env:PROCESSOR_ARCHITECTURE
    }

    switch -Regex ($arch) {
        '^(Arm64|ARM64)$' { return 'aarch64-pc-windows-msvc' }
        '^(X64|AMD64)$'   { return 'x86_64-pc-windows-msvc' }
        default           { throw "Unsupported Windows architecture: $arch" }
    }
}

function Get-FastLspVersion {
    if ($env:FASTLSP_VERSION) {
        $v = $env:FASTLSP_VERSION.Trim()
        if ($v.StartsWith('v')) { return $v }
        return "v$v"
    }

    $apiUrl = "https://api.github.com/repos/$Repo/releases/latest"
    $headers = @{ 'User-Agent' = 'fastlsp-installer' }
    $release = Invoke-RestMethod -Uri $apiUrl -Headers $headers
    if (-not $release.tag_name) {
        throw "Failed to determine latest fastlsp release tag from $apiUrl"
    }
    return [string]$release.tag_name
}

function Add-ToUserPath {
    param([string]$Dir)

    $normalizedTarget = $Dir.TrimEnd('\')
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $entries = @()
    if (-not [string]::IsNullOrWhiteSpace($userPath)) {
        $entries = $userPath.Split(';') | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    }

    $alreadyPresent = $false
    foreach ($entry in $entries) {
        if ($entry.TrimEnd('\').Equals($normalizedTarget, [System.StringComparison]::OrdinalIgnoreCase)) {
            $alreadyPresent = $true
            break
        }
    }

    if (-not $alreadyPresent) {
        $newUserPath = if ($entries.Count -gt 0) {
            ($entries + $Dir) -join ';'
        } else {
            $Dir
        }
        [Environment]::SetEnvironmentVariable('Path', $newUserPath, 'User')
        Write-Host "Added $Dir to User PATH."
    }

    # Update current session PATH as well so fastlsp works immediately.
    $sessionEntries = ($env:Path -split ';') | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    $inSession = $false
    foreach ($entry in $sessionEntries) {
        if ($entry.TrimEnd('\').Equals($normalizedTarget, [System.StringComparison]::OrdinalIgnoreCase)) {
            $inSession = $true
            break
        }
    }
    if (-not $inSession) {
        $env:Path = "$Dir;$env:Path"
    }
}

$target = Get-FastLspTarget
$version = Get-FastLspVersion
$archive = "fastlsp-$version-$target.zip"
$baseUrl = "https://github.com/$Repo/releases/download/$version"
$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("fastlsp-install-" + [Guid]::NewGuid().ToString('N'))

try {
    New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null

    $archivePath = Join-Path $tmpDir $archive
    $sumsPath = Join-Path $tmpDir 'SHA256SUMS.txt'
    $headers = @{ 'User-Agent' = 'fastlsp-installer' }

    Write-Host "Downloading fastlsp $version ($target)..."
    Invoke-WebRequest -Uri "$baseUrl/$archive" -Headers $headers -OutFile $archivePath -UseBasicParsing
    Invoke-WebRequest -Uri "$baseUrl/SHA256SUMS.txt" -Headers $headers -OutFile $sumsPath -UseBasicParsing

    $expectedHash = $null
    foreach ($line in Get-Content -Path $sumsPath) {
        if ($line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$') {
            if ($Matches[2].Trim() -eq $archive) {
                $expectedHash = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }
    if (-not $expectedHash) {
        throw "Checksum entry for $archive not found in SHA256SUMS.txt"
    }

    $actualHash = (Get-FileHash -Path $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actualHash -ne $expectedHash) {
        throw "SHA256 mismatch for ${archive}: expected $expectedHash, got $actualHash"
    }
    Write-Host "Verified SHA256 checksum ($actualHash)."

    $extractDir = Join-Path $tmpDir 'extract'
    Expand-Archive -Path $archivePath -DestinationPath $extractDir -Force

    $binFile = Get-ChildItem -Path $extractDir -Filter 'fastlsp.exe' -File -Recurse | Select-Object -First 1
    if (-not $binFile) {
        throw "Extracted archive $archive did not contain fastlsp.exe"
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $destPath = Join-Path $InstallDir 'fastlsp.exe'
    Copy-Item -Path $binFile.FullName -Destination $destPath -Force

    Add-ToUserPath -Dir $InstallDir

    Write-Host ""
    Write-Host "Installed fastlsp $version to $destPath"
    Write-Host ""
    Write-Host "Next steps:"
    Write-Host "  fastlsp doctor"
    Write-Host "  fastlsp install --dry-run"
} finally {
    if (Test-Path $tmpDir) {
        Remove-Item -Path $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
