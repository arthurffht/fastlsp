# Reproducible local and standard-corpus benchmark runner for fastlsp.
# Usage:
#   .\bench\reproduce.ps1             # Run fastlsp bench on the current workspace
#   .\bench\reproduce.ps1 --standard  # Clone pinned repos (fastapi, zod, ripgrep) and compare
[CmdletBinding()]
param(
    [switch]$Standard,
    [switch]$Help,
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$ExtraArgs
)

$ErrorActionPreference = 'Stop'

foreach ($a in $ExtraArgs) {
    switch ($a) {
        '--standard' { $Standard = $true }
        '-h'         { $Help = $true }
        '--help'     { $Help = $true }
        default      { throw "Unknown option: $a" }
    }
}

if ($Help) {
    @"
Usage: bench/reproduce.ps1 [--standard | -Standard]

Modes:
  (default)   Verify fastlsp is installed and run ``fastlsp bench`` on the current workspace.
  --standard  Clone fastapi, zod, and ripgrep at their exact pinned commits from
              bench/RESULTS.md into a temporary directory, run ``fastlsp bench`` on each
              available toolchain, and print a comparison table.
"@ | Write-Host
    exit 0
}

function Resolve-FastLspBin {
    if ($env:FASTLSP_BIN -and (Test-Path $env:FASTLSP_BIN)) {
        return (Resolve-Path $env:FASTLSP_BIN).Path
    }
    $cmd = Get-Command fastlsp -ErrorAction SilentlyContinue
    if ($cmd) {
        return $cmd.Source
    }
    $localRelease = Join-Path (Get-Location) 'target\release\fastlsp.exe'
    if (Test-Path $localRelease) {
        return $localRelease
    }
    throw "fastlsp binary not found in PATH (install fastlsp or set `$env:FASTLSP_BIN)"
}

function Test-ToolchainAvailable {
    param([string]$Language)

    switch ($Language) {
        'python' {
            return [bool]((Get-Command basedpyright-langserver -ErrorAction SilentlyContinue) -or
                          (Get-Command pyright-langserver -ErrorAction SilentlyContinue))
        }
        'typescript' {
            return [bool]((Get-Command vtsls -ErrorAction SilentlyContinue) -or
                          (Get-Command typescript-language-server -ErrorAction SilentlyContinue))
        }
        'rust' {
            $ra = Get-Command rust-analyzer -ErrorAction SilentlyContinue
            if (-not $ra) { return $false }
            try {
                $ver = & $ra.Source --version 2>&1
                return ($LASTEXITCODE -eq 0 -and -not [string]::IsNullOrWhiteSpace(($ver -join '')))
            } catch {
                return $false
            }
        }
        default { return $false }
    }
}

function Clone-PinnedRepo {
    param(
        [string]$Url,
        [string]$CommitSha,
        [string]$Dest
    )

    New-Item -ItemType Directory -Force -Path $Dest | Out-Null
    & git -C $Dest init -q | Out-Null
    & git -C $Dest remote add origin $Url | Out-Null
    & git -C $Dest fetch -q --depth 1 origin $CommitSha 2>$null
    if ($LASTEXITCODE -eq 0) {
        & git -C $Dest checkout -q --detach FETCH_HEAD | Out-Null
        return
    }

    Remove-Item -Path $Dest -Recurse -Force
    & git clone -q $Url $Dest | Out-Null
    & git -C $Dest checkout -q --detach $CommitSha | Out-Null
}

$fastlspBin = Resolve-FastLspBin
$verOut = (& $fastlspBin --version) -join ' '
Write-Host "Using $fastlspBin ($verOut)"

if (-not $Standard) {
    & $fastlspBin bench
    exit $LASTEXITCODE
}

if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
    throw 'git is required for --standard mode'
}

# Pinned commits matching bench/RESULTS.md
$targets = @(
    @{ Name = 'fastapi'; Language = 'python';     Url = 'https://github.com/fastapi/fastapi.git';    Sha = '7cc661ea2f63568045e62e654fb1f5dc7beabc71' },
    @{ Name = 'zod';     Language = 'typescript'; Url = 'https://github.com/colinhacks/zod.git';     Sha = '43ef1883df72bf73116cd49c5f9e5be057a6ced1' },
    @{ Name = 'ripgrep'; Language = 'rust';       Url = 'https://github.com/BurntSushi/ripgrep.git'; Sha = '496a9db8afade4e21334133af92fabff15f7cf4e' }
)

$tmpRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("fastlsp-bench-" + [Guid]::NewGuid().ToString('N'))
$rows = @()

try {
    New-Item -ItemType Directory -Force -Path $tmpRoot | Out-Null

    foreach ($t in $targets) {
        $shortSha = $t.Sha.Substring(0, 10)
        if (-not (Test-ToolchainAvailable -Language $t.Language)) {
            Write-Host "==> [SKIP] $($t.Name) ($($t.Language)): language server not installed"
            $rows += [PSCustomObject]@{
                Target        = $t.Name
                Language      = $t.Language
                Commit        = $shortSha
                LSP           = '-'
                'CLI Check'   = 'SKIPPED'
                'Warm fastlsp'= 'SKIPPED'
                Speedup       = 'SKIPPED'
            }
            continue
        }

        Write-Host "==> Cloning $($t.Name) @ $shortSha..."
        $repoDir = Join-Path $tmpRoot $t.Name
        Clone-PinnedRepo -Url $t.Url -CommitSha $t.Sha -Dest $repoDir

        Write-Host "==> Running fastlsp bench on $($t.Name)..."
        Push-Location $repoDir
        try {
            $rawJson = & $fastlspBin bench --json
            if ($LASTEXITCODE -eq 0) {
                $data = $rawJson | ConvertFrom-Json
                $cliStr  = if ($null -ne $data.cold_cli_ms)     { "{0:N1} ms" -f [double]$data.cold_cli_ms } else { 'N/A' }
                $warmStr = if ($null -ne $data.warm_fastlsp_ms) { "{0:N1} ms" -f [double]$data.warm_fastlsp_ms } else { 'N/A' }
                $spdStr  = if ($null -ne $data.speedup)         { "{0:N1}x"   -f [double]$data.speedup } else { 'N/A' }
                $rows += [PSCustomObject]@{
                    Target         = $t.Name
                    Language       = $t.Language
                    Commit         = $shortSha
                    LSP            = if ($data.lsp_preset) { $data.lsp_preset } else { 'N/A' }
                    'CLI Check'    = $cliStr
                    'Warm fastlsp' = $warmStr
                    Speedup        = $spdStr
                }
            } else {
                $rows += [PSCustomObject]@{
                    Target         = $t.Name
                    Language       = $t.Language
                    Commit         = $shortSha
                    LSP            = '-'
                    'CLI Check'    = 'FAILED'
                    'Warm fastlsp' = 'FAILED'
                    Speedup        = 'FAILED'
                }
            }
        } finally {
            Pop-Location
        }
    }

    Write-Host ""
    Write-Host "Standard Benchmark Comparison"
    $rows | Format-Table -AutoSize
} finally {
    if (Test-Path $tmpRoot) {
        Remove-Item -Path $tmpRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}
