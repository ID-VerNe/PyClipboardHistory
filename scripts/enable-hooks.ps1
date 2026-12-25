#Requires -Version 7.0

<#
.SYNOPSIS
    Idempotently enable or disable the repository's native .githooks pre-commit hook.
.DESCRIPTION
    Enable (default): sets core.hooksPath to .githooks. If already set to .githooks, skips
    cleanly. If set to another custom path, skips without overwriting so the contributor can
    review it manually.
    Disable (-Disable): unsets core.hooksPath, restoring Git's default .git/hooks directory.
.PARAMETER Repo
    Target repository directory. Defaults to the parent of this script directory.
.PARAMETER Disable
    Unset core.hooksPath to restore default Git hook behavior.
.EXAMPLE
    pwsh -File scripts/enable-hooks.ps1
    pwsh -File scripts/enable-hooks.ps1 -Disable
#>
param(
    [string]$Repo,
    [switch]$Disable
)

$ErrorActionPreference = 'Stop'

$repoRoot = if ($Repo) {
    (Resolve-Path -LiteralPath $Repo).Path
}
else {
    (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
}

Push-Location -LiteralPath $repoRoot
try {
    $currentRaw = & git config --local --get core.hooksPath 2>$null
    $current = if ($LASTEXITCODE -eq 0) { ($currentRaw | Out-String).Trim() } else { '' }

    if ($Disable) {
        if (-not $current) {
            Write-Output "Already disabled: local core.hooksPath is not set (using default .git/hooks)."
            exit 0
        }
        & git config --local --unset core.hooksPath
        if ($LASTEXITCODE -ne 0) {
            Write-Error "Failed to disable hooks: git config --local --unset core.hooksPath exited with $LASTEXITCODE"
            exit 1
        }
        $afterRaw = & git config --local --get core.hooksPath 2>$null
        $after = if ($LASTEXITCODE -eq 0) { ($afterRaw | Out-String).Trim() } else { '' }
        Write-Output "Disabled: local core.hooksPath restored to default (.git/hooks). Current value: '$after'"
        exit 0
    }

    if ($current -eq '.githooks') {
        Write-Output "Already enabled: core.hooksPath = .githooks (skipped, no changes)."
        exit 0
    }
    if ($current) {
        Write-Output "Skipped: local core.hooksPath is currently '$current' and was not overwritten. To switch, run: git config --local core.hooksPath .githooks"
        exit 0
    }

    & git config --local core.hooksPath .githooks
    if ($LASTEXITCODE -ne 0) {
        Write-Error "Failed to enable hooks: git config --local core.hooksPath .githooks exited with $LASTEXITCODE"
        exit 1
    }
    $after = (& git config --local --get core.hooksPath | Out-String).Trim()
    Write-Output "Enabled: core.hooksPath = $after"
}
finally {
    Pop-Location
}
