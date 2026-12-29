<#
.SYNOPSIS
  Diff-gated nightly runner for the Priism Actions Windows jail break-in suite.

.DESCRIPTION
  Runs `cargo test --test windows_jail_nightly -- --ignored` only when the
  repository HEAD commit SHA has changed since the last passing nightly run,
  or when -Force is passed.

  Runs Cargo from inside `src-tauri` so `src-tauri/.cargo/config.toml` is
  loaded (ensuring `MXC_TELEMETRY_COMPONENT_PATH=""`).

  On success, records the tested commit SHA in the local state file, prints
  nothing, and exits 0.
  On failure, prints a clear summary with the test output and exits non-zero
  without updating the state file so the next run retries it.

.EXAMPLE
  # Register a 2:00 AM nightly run in Windows Task Scheduler (interactive
  # Session 1 via /IT is required so PowerShell and other USER32 tools can
  # run inside Windows' jail; see upstream microsoft/mxc#1465):
  #
  #   schtasks /Create /TN "Priism Actions Nightly Windows Jail" `
  #     /TR "powershell.exe -NoProfile -ExecutionPolicy Bypass -File C:\path\to\priism-actions\scripts\nightly-windows-jail.ps1" `
  #     /SC DAILY /ST 02:00 /IT /F
  #
  # Force an immediate run regardless of the last-tested commit SHA:
  #
  #   powershell.exe -NoProfile -ExecutionPolicy Bypass -File scripts\nightly-windows-jail.ps1 -Force
#>

[CmdletBinding()]
param(
  [switch]$Force,
  [string]$RepoRoot = (Split-Path -Parent $PSScriptRoot),
  [string]$StateFile = (Join-Path $env:LOCALAPPDATA "dev.strangesystems.priism-actions\nightly-windows-jail.sha")
)

$ErrorActionPreference = "Stop"

$tauriDir = Join-Path $RepoRoot "src-tauri"
if (-not (Test-Path -LiteralPath (Join-Path $tauriDir "Cargo.toml"))) {
  Write-Error "Priism Actions nightly Windows jail runner: src-tauri\Cargo.toml not found under '$RepoRoot'."
  exit 1
}

$headSha = (& git -C $RepoRoot rev-parse HEAD 2>&1)
if ($LASTEXITCODE -ne 0) {
  Write-Error "Priism Actions nightly Windows jail runner: failed to read git HEAD in '$RepoRoot': $headSha"
  exit 1
}
$headSha = "$headSha".Trim()

if (-not $Force -and (Test-Path -LiteralPath $StateFile)) {
  $lastSha = (Get-Content -LiteralPath $StateFile -Raw -ErrorAction SilentlyContinue)
  if ($null -ne $lastSha -and $lastSha.Trim() -eq $headSha) {
    exit 0
  }
}

$prevErrorAction = $ErrorActionPreference
Push-Location -LiteralPath $tauriDir
try {
  # Windows PowerShell 5.1 turns stderr lines from native commands merged via
  # 2>&1 into ErrorRecords that terminate when ErrorActionPreference is Stop.
  $ErrorActionPreference = "Continue"
  $output = (& cargo test --test windows_jail_nightly -- --ignored 2>&1 | Out-String)
  $exitCode = $LASTEXITCODE
} finally {
  $ErrorActionPreference = $prevErrorAction
  Pop-Location
}

if ($exitCode -eq 0) {
  $stateDir = Split-Path -Parent $StateFile
  if (-not [string]::IsNullOrWhiteSpace($stateDir) -and -not (Test-Path -LiteralPath $stateDir)) {
    New-Item -ItemType Directory -Path $stateDir -Force | Out-Null
  }
  Set-Content -LiteralPath $StateFile -Value $headSha -NoNewline
  exit 0
}

Write-Output "Priism Actions nightly Windows jail FAILED (commit $headSha, exit $exitCode)."
Write-Output ""
Write-Output $output
exit $(if ($exitCode -ne 0) { $exitCode } else { 1 })
