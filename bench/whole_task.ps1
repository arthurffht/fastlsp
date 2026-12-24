<#
.SYNOPSIS
  Reproducible Whole-Task Agent Loop Benchmark (10 cycles) for Windows PowerShell.
.EXAMPLE
  .\bench\whole_task.ps1 -Repo C:\path\to\repo -Lang rust -File src\lib.rs -ImpactFile src\error.rs -Symbol FastLspError -Cycles 10
#>
param(
  [Parameter(Mandatory=$true)][string]$Repo,
  [Parameter(Mandatory=$true)][ValidateSet("python","typescript","rust","go")][string]$Lang,
  [Parameter(Mandatory=$true)][string]$File,
  [string]$ImpactFile = "",
  [Parameter(Mandatory=$true)][string]$Symbol,
  [int]$Cycles = 10,
  [string]$FastlspBin = "fastlsp"
)
$ErrorActionPreference = "Stop"
if (-not $ImpactFile) { $ImpactFile = $File }

Push-Location $Repo
try {
  $sw = [System.Diagnostics.Stopwatch]::StartNew()
  $baseBytes = 0L
  for ($i = 1; $i -le $Cycles; $i++) {
    switch ($Lang) {
      "python"     { $o = (& pyright 2>&1 | Out-String) }
      "typescript" { $o = (& tsc --noEmit 2>&1 | Out-String) }
      "rust"       { $o = (& cargo check --quiet 2>&1 | Out-String) }
      "go"         { $o = (& go vet ./... 2>&1 | Out-String) }
    }
    $baseBytes += [System.Text.Encoding]::UTF8.GetByteCount($o)
    $baseBytes += (Get-Item $File).Length
    $g = (& git grep -n -w $Symbol 2>$null | Out-String)
    $baseBytes += [System.Text.Encoding]::UTF8.GetByteCount($g)
  }
  $baseMs = $sw.ElapsedMilliseconds

  & $FastlspBin daemon --stop 2>$null | Out-Null
  $swWarm = [System.Diagnostics.Stopwatch]::StartNew()
  & $FastlspBin check $File 2>&1 | Out-Null
  & $FastlspBin outline $File 2>&1 | Out-Null
  & $FastlspBin impact $ImpactFile $Symbol 2>&1 | Out-Null
  $warmupMs = $swWarm.ElapsedMilliseconds

  $swFast = [System.Diagnostics.Stopwatch]::StartNew()
  $fastBytes = 0L
  for ($i = 1; $i -le $Cycles; $i++) {
    $c = (& $FastlspBin check $File 2>&1 | Out-String)
    $ol = (& $FastlspBin outline $File 2>&1 | Out-String)
    $im = (& $FastlspBin impact $ImpactFile $Symbol 2>&1 | Out-String)
    $fastBytes += [System.Text.Encoding]::UTF8.GetByteCount($c)
    $fastBytes += [System.Text.Encoding]::UTF8.GetByteCount($ol)
    $fastBytes += [System.Text.Encoding]::UTF8.GetByteCount($im)
  }
  $fastMs = $swFast.ElapsedMilliseconds

  $baseTok = [math]::Ceiling($baseBytes / 4.0)
  $fastTok = [math]::Ceiling($fastBytes / 4.0)
  $speedWarm = [math]::Round($baseMs / [math]::Max($fastMs, 1), 1)
  $speedIncl = [math]::Round($baseMs / [math]::Max($fastMs + $warmupMs, 1), 1)
  $tokRed = [math]::Round((1.0 - ($fastTok / [math]::Max($baseTok, 1))) * 100.0, 1)

  Write-Host "Baseline ($Cycles cycles): $([math]::Round($baseMs/1000.0, 2))s | ~$baseTok tokens"
  Write-Host "fastlsp warm ($Cycles cycles): $([math]::Round($fastMs/1000.0, 2))s (+ $([math]::Round($warmupMs/1000.0, 2))s cold warmup) | ~$fastTok tokens"
  Write-Host "Speedup: ${speedWarm}x warm (${speedIncl}x incl. cold start) | Token reduction: ${tokRed}%"
} finally {
  Pop-Location
}
